use anyhow::{Context, Result, ensure};
use bytes::Bytes;

use crate::{
    h264::AvcDecoderConfigurationRecord,
    mp4::{
        atom::{
            atoms, find, find_full_atom, full_atom, parse_atom_header, read_i64, read_u32, read_u64,
        },
        track::{Media, annexb_access_unit, find_path, read_timescale, read_track},
    },
    sample::{AudioConfig, Timestamp, VideoConfig},
};

const MICROS_PER_SECOND: i128 = 1_000_000;
const EMPTY_EDIT_MEDIA_TIME: i64 = -1;
pub(super) const UNKNOWN_FILE_SAMPLE_LIMIT: usize = 1 << 22;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SampleKind {
    Video,
    Audio,
}

/// `offset` and `size` locate the sample's bytes in the file; a video sample
/// is stored as AVCC and becomes an Annex B access unit through
/// [`Mp4Index::annexb_video_sample`], an audio sample is one raw frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedSample {
    pub kind: SampleKind,
    pub offset: u64,
    pub size: u32,
    pub dts: Timestamp,
    pub pts: Timestamp,
    pub is_sync: bool,
}

/// ISO/IEC 14496-12 §8.6 and §8.7: a progressive file describes its samples
/// in the `stbl` tables of each track. The index lays the samples of the
/// first video and the first audio track out in decode order, with the edit
/// list applied and rebased so that the earliest sample starts at zero.
pub struct Mp4Index {
    pub video: Option<AvcDecoderConfigurationRecord>,
    pub audio: Option<AudioConfig>,
    samples: Vec<IndexedSample>,
    duration: Timestamp,
}

impl Mp4Index {
    /// Parses the `moov` atom of a file of `file_size` bytes. Fails when the
    /// sample table places a sample past the end of the file.
    pub fn parse(moov: &[u8], file_size: u64) -> Result<Self> {
        let header = parse_atom_header(moov, moov.len() as u64)?;
        ensure!(header.kind == *b"moov", "expected a moov atom");
        let payload = &moov[usize::from(header.header_length)..header.size as usize];
        let movie_timescale = read_movie_timescale(payload)?;

        let mut video = None;
        let mut audio = None;
        let mut samples = Vec::new();
        let mut sample_budget = UNKNOWN_FILE_SAMPLE_LIMIT;
        for trak in atoms(payload).filter(|atom| atom.kind == b"trak") {
            let Some((_, track)) = read_track(&trak)? else {
                continue;
            };
            let kind = match track.media {
                Media::Video(VideoConfig::Avc(config)) if video.is_none() => {
                    video = Some(config);
                    SampleKind::Video
                }
                Media::Audio(codec) if audio.is_none() => {
                    audio = Some(codec);
                    SampleKind::Audio
                }
                _ => continue,
            };
            let stbl = find_path(trak.payload, &[b"mdia", b"minf", b"stbl"])
                .context("trak has no stbl")?;
            let table = read_sample_table(stbl.payload, file_size, &mut sample_budget)?;
            let edit_shift = read_edit_shift(trak.payload, movie_timescale, track.timescale)?;
            samples.extend(table.expand(kind, track.timescale, edit_shift, file_size)?);
        }
        ensure!(
            video.is_some() || audio.is_some(),
            "moov declares no supported track"
        );
        ensure!(
            !samples.is_empty(),
            "the movie lists no samples; a fragmented MP4 is not supported"
        );
        let (samples, duration) = rebase(samples)?;
        Ok(Self {
            video,
            audio,
            samples,
            duration,
        })
    }

    pub fn samples(&self) -> &[IndexedSample] {
        &self.samples
    }

    /// From the earliest presentation time to the latest sample end: the span
    /// a player shows, which a loop appends the next pass after.
    pub fn duration(&self) -> Timestamp {
        self.duration
    }

    /// The most any sample's presentation time runs ahead of its decode time.
    /// A live encoder with B-frames emits each frame this long after its decode
    /// time, so a sender that does the same sends in decode order at a steady
    /// pace and never sends a sample before its presentation time.
    pub fn reorder_delay(&self) -> Timestamp {
        self.samples
            .iter()
            .map(|sample| sample.pts.saturating_sub(sample.dts))
            .max()
            .unwrap_or(Timestamp::ZERO)
    }

    pub fn annexb_video_sample(&self, avcc: &[u8], is_sync: bool) -> Result<Bytes> {
        let config = self.video.as_ref().context("the file has no video track")?;
        annexb_access_unit(config, avcc, is_sync)
    }
}

struct RawSample {
    kind: SampleKind,
    offset: u64,
    size: u32,
    dts_micros: i128,
    pts_micros: i128,
    end_micros: i128,
    is_sync: bool,
}

/// A sample of a progressive file with its presentation timeline applied.
pub(super) struct ProgressiveSample {
    pub(super) offset: u64,
    pub(super) size: u32,
    pub(super) dts: Timestamp,
    pub(super) pts: Timestamp,
    pub(super) is_sync: bool,
}

/// The first edit that maps media and the empty edits before it.
pub(super) struct EditTimeline {
    /// The total duration of the empty edits before the media edit, in movie
    /// ticks.
    pub(super) delay_movie: u64,
    /// The media time the media edit starts at, in media ticks.
    pub(super) media_time: i64,
}

struct ChunkRun {
    first_chunk: u32,
    samples_per_chunk: u32,
}

pub(super) struct SampleTable {
    durations: Vec<u32>,
    composition_offsets: Vec<i32>,
    sizes: Vec<u32>,
    sync_samples: Option<Vec<u32>>,
    chunk_offsets: Vec<u64>,
    chunk_runs: Vec<ChunkRun>,
}

struct TableSample {
    offset: u64,
    size: u32,
    decode_time: i64,
    duration: i64,
    composition: i64,
    is_sync: bool,
}

impl SampleTable {
    fn table_samples(&self, file_size: u64) -> Result<Vec<TableSample>> {
        let mut samples = Vec::with_capacity(self.sizes.len());
        let mut decode_time = 0_i64;
        let mut next_sample = 0_usize;
        for (run_index, run) in self.chunk_runs.iter().enumerate() {
            let last_chunk = self
                .chunk_runs
                .get(run_index + 1)
                .map_or(self.chunk_offsets.len() as u32, |next| next.first_chunk - 1);
            for chunk in run.first_chunk..=last_chunk {
                let mut offset = *self
                    .chunk_offsets
                    .get(chunk as usize - 1)
                    .with_context(|| format!("stsc refers to missing chunk {chunk}"))?;
                for _ in 0..run.samples_per_chunk {
                    let Some(&size) = self.sizes.get(next_sample) else {
                        break;
                    };
                    let duration = self.durations[next_sample] as i64;
                    let composition = self
                        .composition_offsets
                        .get(next_sample)
                        .copied()
                        .unwrap_or(0) as i64;
                    let end = offset
                        .checked_add(u64::from(size))
                        .context("sample offset overflow")?;
                    ensure!(
                        end <= file_size,
                        "sample at offset {offset} with size {size} passes the {file_size}-byte file"
                    );
                    samples.push(TableSample {
                        offset,
                        size,
                        decode_time,
                        duration,
                        composition,
                        is_sync: self.sync_samples.as_ref().is_none_or(|sync| {
                            sync.binary_search(&(next_sample as u32 + 1)).is_ok()
                        }),
                    });
                    offset = end;
                    decode_time = decode_time
                        .checked_add(duration)
                        .context("decode time overflow")?;
                    next_sample += 1;
                }
            }
        }
        ensure!(
            next_sample == self.sizes.len(),
            "stsc places {next_sample} of {} samples",
            self.sizes.len()
        );
        Ok(samples)
    }

    fn expand(
        &self,
        kind: SampleKind,
        timescale: u32,
        edit_shift: i64,
        file_size: u64,
    ) -> Result<Vec<RawSample>> {
        let edit_shift = i128::from(edit_shift);
        Ok(self
            .table_samples(file_size)?
            .into_iter()
            .map(|sample| {
                let dts = i128::from(sample.decode_time) - edit_shift;
                let pts = dts + i128::from(sample.composition);
                RawSample {
                    kind,
                    offset: sample.offset,
                    size: sample.size,
                    dts_micros: micros_i128(dts, timescale),
                    pts_micros: micros_i128(pts, timescale),
                    end_micros: micros_i128(pts + i128::from(sample.duration), timescale),
                    is_sync: sample.is_sync,
                }
            })
            .collect())
    }

    pub(super) fn expand_progressive(
        &self,
        timescale: u32,
        timeline: &EditTimeline,
        movie_timescale: u32,
        file_size: u64,
    ) -> Result<Vec<ProgressiveSample>> {
        ensure!(timescale != 0, "mdhd declares a zero timescale");
        ensure!(movie_timescale != 0, "mvhd declares a zero timescale");
        let origin = round_div(
            i128::from(timeline.delay_movie) * i128::from(timescale),
            i128::from(movie_timescale),
        );
        self.table_samples(file_size)?
            .into_iter()
            .map(|sample| {
                let dts_ticks =
                    origin + i128::from(sample.decode_time) - i128::from(timeline.media_time);
                let dts = micros_i64(dts_ticks, timescale);
                let delta = micros_i64(i128::from(sample.composition.unsigned_abs()), timescale);
                let pts = if sample.composition < 0 {
                    dts.saturating_sub(delta)
                } else {
                    dts.saturating_add(delta)
                };
                Ok(ProgressiveSample {
                    offset: sample.offset,
                    size: sample.size,
                    dts: Timestamp::from_micros(dts.max(0) as u64),
                    pts: Timestamp::from_micros(pts.max(0) as u64),
                    is_sync: sample.is_sync,
                })
            })
            .collect()
    }
}

fn round_div(numerator: i128, denominator: i128) -> i128 {
    debug_assert!(numerator >= 0 && denominator > 0);
    (numerator + denominator / 2) / denominator
}

fn micros_i64(ticks: i128, timescale: u32) -> i64 {
    micros_i128(ticks, timescale).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

fn micros_i128(ticks: i128, timescale: u32) -> i128 {
    ticks * MICROS_PER_SECOND / i128::from(timescale)
}

/// The earliest decode or presentation time becomes zero, so every sample
/// keeps a non-negative timeline. A version 1 `ctts` can put a presentation
/// time before its decode time (ISO/IEC 14496-12 §8.6.1.3).
fn rebase(mut samples: Vec<RawSample>) -> Result<(Vec<IndexedSample>, Timestamp)> {
    let first_presentation = samples
        .iter()
        .map(|sample| sample.pts_micros)
        .min()
        .unwrap_or(0);
    let base = samples
        .iter()
        .map(|sample| sample.dts_micros)
        .min()
        .map_or(first_presentation, |first_decode| {
            first_decode.min(first_presentation)
        });
    let end = samples
        .iter()
        .map(|sample| sample.end_micros)
        .max()
        .unwrap_or(first_presentation);
    samples.sort_by_key(|sample| (sample.dts_micros, sample.kind));
    let indexed = samples
        .into_iter()
        .map(|sample| {
            let dts =
                u64::try_from(sample.dts_micros - base).context("sample decode time overflow")?;
            let pts = u64::try_from(sample.pts_micros - base)
                .context("sample presentation time overflow")?;
            Ok(IndexedSample {
                kind: sample.kind,
                offset: sample.offset,
                size: sample.size,
                dts: Timestamp::from_micros(dts),
                pts: Timestamp::from_micros(pts),
                is_sync: sample.is_sync,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let duration = u64::try_from(end - first_presentation).context("duration overflow")?;
    Ok((indexed, Timestamp::from_micros(duration)))
}

pub(super) fn read_movie_timescale(moov: &[u8]) -> Result<u32> {
    let mvhd = find(moov, b"mvhd").context("moov has no mvhd")?;
    let timescale = read_timescale(&full_atom(mvhd.payload, "mvhd")?)?;
    ensure!(timescale != 0, "mvhd declares a zero timescale");
    Ok(timescale)
}

/// ISO/IEC 14496-12 §8.6.6: the first edit that maps media places the
/// track's timeline, and an empty edit before it delays the whole track.
pub(super) fn read_edit_timeline(trak: &[u8]) -> Result<EditTimeline> {
    let Some(elst) = find_path(trak, &[b"edts", b"elst"]) else {
        return Ok(EditTimeline {
            delay_movie: 0,
            media_time: 0,
        });
    };
    let header = full_atom(elst.payload, "elst")?;
    let entry_count = read_u32(header.body, 0)? as usize;
    let mut delay_movie = 0_i128;
    let mut offset = 4_usize;
    for _ in 0..entry_count {
        let (segment_duration, media_time) = if header.is_version_one() {
            let entry = (
                i128::from(read_u64(header.body, offset)?),
                read_i64(header.body, offset + 8)?,
            );
            offset = offset
                .checked_add(20)
                .context("edit list offset overflow")?;
            entry
        } else {
            let entry = (
                i128::from(read_u32(header.body, offset)?),
                i64::from(i32::from_be_bytes(
                    read_u32(header.body, offset + 4)?.to_be_bytes(),
                )),
            );
            offset = offset
                .checked_add(12)
                .context("edit list offset overflow")?;
            entry
        };
        if media_time == EMPTY_EDIT_MEDIA_TIME {
            delay_movie = delay_movie
                .checked_add(segment_duration)
                .context("edit list delay overflow")?;
            continue;
        }
        return Ok(EditTimeline {
            delay_movie: u64::try_from(delay_movie)
                .context("edit list delay does not fit in 64 bits")?,
            media_time,
        });
    }
    Ok(EditTimeline {
        delay_movie: u64::try_from(delay_movie)
            .context("edit list delay does not fit in 64 bits")?,
        media_time: 0,
    })
}

/// The edit list's shift in media ticks, subtracted from every sample time.
pub(super) fn read_edit_shift(
    trak: &[u8],
    movie_timescale: u32,
    media_timescale: u32,
) -> Result<i64> {
    ensure!(movie_timescale != 0, "mvhd declares a zero timescale");
    ensure!(media_timescale != 0, "mdhd declares a zero timescale");
    let timeline = read_edit_timeline(trak)?;
    let delay = round_div(
        i128::from(timeline.delay_movie) * i128::from(media_timescale),
        i128::from(movie_timescale),
    );
    let shift = i128::from(timeline.media_time)
        .checked_sub(delay)
        .context("edit shift overflow")?;
    i64::try_from(shift).context("edit shift does not fit in 64 bits")
}

pub(super) fn read_sample_table(
    stbl: &[u8],
    file_size: u64,
    sample_budget: &mut usize,
) -> Result<SampleTable> {
    let stsz = find_full_atom(stbl, "stsz")?.context("stbl has no stsz")?;
    let uniform_size = read_u32(stsz.body, 0)?;
    let sample_count = read_u32(stsz.body, 4)? as usize;
    let stts = find_full_atom(stbl, "stts")?.context("stbl has no stts")?;
    let stts = run_lengths(stts.body)?;
    ensure!(
        stts.iter().map(|&(count, _)| u64::from(count)).sum::<u64>() == sample_count as u64,
        "stts and stsz disagree on the sample count"
    );
    // Explicit sizes take four bytes of the file each, so only a uniform size
    // can declare far more samples than the table has bytes.
    if file_size == u64::MAX && uniform_size != 0 {
        ensure!(
            sample_count <= *sample_budget,
            "sample table exceeds the {UNKNOWN_FILE_SAMPLE_LIMIT} sample limit for an unknown file size"
        );
        *sample_budget -= sample_count;
    }

    let sizes = if uniform_size != 0 {
        let total = u64::from(uniform_size) * sample_count as u64;
        ensure!(
            total <= file_size,
            "stsz declares {total} sample bytes, past the {file_size}-byte file"
        );
        vec![uniform_size; sample_count]
    } else {
        let body = stsz.body.get(4..).context("stsz is truncated")?;
        entries(body, 4)?
            .map(|entry| read_u32(entry, 0))
            .collect::<Result<Vec<_>>>()?
    };
    ensure!(
        sizes.len() == sample_count,
        "stsz lists fewer sizes than samples"
    );
    let durations = expand_run_lengths(&stts, sample_count);

    let composition_offsets = match find_full_atom(stbl, "ctts")? {
        Some(ctts) => expand_run_lengths(&run_lengths(ctts.body)?, sample_count)
            .into_iter()
            .map(|offset| offset as i32)
            .collect(),
        None => Vec::new(),
    };

    let sync_samples = match find(stbl, b"stss") {
        Some(stss) => {
            let mut sync = entries(full_atom(stss.payload, "stss")?.body, 4)?
                .map(|entry| read_u32(entry, 0))
                .collect::<Result<Vec<_>>>()?;
            // A malformed stss may be unordered; the per-sample `binary_search` needs
            // ascending order.
            sync.sort_unstable();
            Some(sync)
        }
        None => None,
    };

    let stsc = find_full_atom(stbl, "stsc")?.context("stbl has no stsc")?;
    let chunk_runs = entries(stsc.body, 12)?
        .map(|entry| {
            Ok(ChunkRun {
                first_chunk: read_u32(entry, 0)?,
                samples_per_chunk: read_u32(entry, 4)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    if let Some(first) = chunk_runs.first() {
        ensure!(
            first.first_chunk == 1,
            "stsc does not start at the first chunk"
        );
        ensure!(
            chunk_runs
                .windows(2)
                .all(|pair| pair[0].first_chunk < pair[1].first_chunk),
            "stsc first chunks do not increase"
        );
    }

    let chunk_offsets = if let Some(stco) = find(stbl, b"stco") {
        entries(full_atom(stco.payload, "stco")?.body, 4)?
            .map(|entry| read_u32(entry, 0).map(u64::from))
            .collect::<Result<Vec<_>>>()?
    } else {
        let co64 = find(stbl, b"co64").context("stbl has neither stco nor co64")?;
        entries(full_atom(co64.payload, "co64")?.body, 8)?
            .map(|entry| read_u64(entry, 0))
            .collect::<Result<Vec<_>>>()?
    };

    Ok(SampleTable {
        durations,
        composition_offsets,
        sizes,
        sync_samples,
        chunk_offsets,
        chunk_runs,
    })
}

fn entries(body: &[u8], entry_size: usize) -> Result<impl Iterator<Item = &[u8]>> {
    let count = read_u32(body, 0)? as usize;
    let table = count
        .checked_mul(entry_size)
        .and_then(|length| body[4..].get(..length))
        .context("sample table is shorter than its entry count")?;
    Ok(table.chunks_exact(entry_size))
}

fn run_lengths(body: &[u8]) -> Result<Vec<(u32, u32)>> {
    entries(body, 8)?
        .map(|entry| Ok((read_u32(entry, 0)?, read_u32(entry, 4)?)))
        .collect()
}

fn expand_run_lengths(runs: &[(u32, u32)], sample_count: usize) -> Vec<u32> {
    let mut values = Vec::new();
    for &(count, value) in runs {
        let count = (count as usize).min(sample_count - values.len());
        values.extend(std::iter::repeat_n(value, count));
    }
    values
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        mp4::{
            Demuxer, ProgressiveMp4,
            atom::peek,
            isobmff::{full_box, plain_box},
        },
        parameter_sets::NalDecoderConfig,
        sample::MediaEvent,
        test_support::{FIXTURE_MP3_MP4, FIXTURE_MP4, FIXTURE_PROGRESSIVE_MP4, atom_offsets},
    };

    fn set_uniform_samples(moov: &mut [u8], track_index: usize, count: u32) {
        let stsz = atom_offsets(moov, b"stsz")[track_index];
        let stts = atom_offsets(moov, b"stts")[track_index];
        moov[stsz + 12..stsz + 16].copy_from_slice(&1u32.to_be_bytes());
        moov[stsz + 16..stsz + 20].copy_from_slice(&count.to_be_bytes());
        moov[stts + 12..stts + 16].copy_from_slice(&1u32.to_be_bytes());
        moov[stts + 16..stts + 20].copy_from_slice(&count.to_be_bytes());
        moov[stts + 20..stts + 24].copy_from_slice(&1u32.to_be_bytes());
    }

    #[test]
    fn reads_explicit_sample_sizes_beyond_the_uniform_limit() {
        // Arrange: a long recording lists the size of every sample
        let count = UNKNOWN_FILE_SAMPLE_LIMIT as u32 + 1;
        let words = |values: &[u32]| -> Vec<u8> {
            values
                .iter()
                .flat_map(|value| value.to_be_bytes())
                .collect()
        };
        let mut sizes = words(&[0, count]);
        sizes.resize(sizes.len() + count as usize * 4, 1);
        let stbl = [
            full_box(b"stts", 0, 0, &words(&[1, count, 960])),
            full_box(b"stsz", 0, 0, &sizes),
            full_box(b"stsc", 0, 0, &words(&[1, 1, count, 1])),
            full_box(b"co64", 0, 0, &words(&[1, 0, 0])),
        ]
        .concat();
        let mut budget = UNKNOWN_FILE_SAMPLE_LIMIT;

        // Act
        let table = read_sample_table(&stbl, u64::MAX, &mut budget).unwrap();

        // Assert
        assert_eq!(table.sizes.len(), count as usize);
    }

    #[test]
    fn rejects_unknown_file_sample_tables_beyond_the_limit_across_tracks() {
        // Arrange: each track is within the limit, but together they pass it
        let half = (UNKNOWN_FILE_SAMPLE_LIMIT / 2 + 1) as u32;
        let mut moov = moov(FIXTURE_PROGRESSIVE_MP4).to_vec();
        set_uniform_samples(&mut moov, 0, half);
        set_uniform_samples(&mut moov, 1, half);
        let header = parse_atom_header(&moov, moov.len() as u64).unwrap();
        let payload = &moov[header.header_length as usize..header.size as usize];
        let stbl = |track_index: usize| {
            let trak = atoms(payload)
                .filter(|atom| atom.kind == b"trak")
                .nth(track_index)
                .unwrap();
            find_path(trak.payload, &[b"mdia", b"minf", b"stbl"])
                .unwrap()
                .payload
        };
        let mut budget = UNKNOWN_FILE_SAMPLE_LIMIT;

        // Act
        read_sample_table(stbl(0), u64::MAX, &mut budget).unwrap();
        let error = read_sample_table(stbl(1), u64::MAX, &mut budget)
            .err()
            .expect("over-limit sample table is rejected")
            .to_string();

        // Assert
        assert!(error.contains("sample limit"), "{error}");
    }

    #[test]
    fn rejects_a_uniform_sample_table_beyond_the_limit_for_an_unknown_file() {
        // Arrange
        let mut moov = moov(FIXTURE_PROGRESSIVE_MP4).to_vec();
        set_uniform_samples(&mut moov, 0, (UNKNOWN_FILE_SAMPLE_LIMIT + 1) as u32);

        // Act
        let error = Mp4Index::parse(&moov, u64::MAX)
            .err()
            .expect("over-limit sample table is rejected")
            .to_string();

        // Assert
        assert!(error.contains("sample limit"), "{error}");
    }

    fn converted_moov() -> Vec<u8> {
        let mut builder = None;
        let mut offset = 0_usize;
        while offset < FIXTURE_MP4.len() {
            let header =
                parse_atom_header(&FIXTURE_MP4[offset..], (FIXTURE_MP4.len() - offset) as u64)
                    .unwrap();
            let size = header.size as usize;
            let atom = &FIXTURE_MP4[offset..offset + size];
            match &header.kind {
                b"moov" => builder = Some(ProgressiveMp4::new(atom).unwrap()),
                b"moof" => {
                    let mdat_offset = offset + size;
                    let mdat = parse_atom_header(
                        &FIXTURE_MP4[mdat_offset..],
                        (FIXTURE_MP4.len() - mdat_offset) as u64,
                    )
                    .unwrap();
                    assert_eq!(mdat.kind, *b"mdat");
                    builder
                        .as_mut()
                        .unwrap()
                        .push_fragment(atom, offset as u64, mdat.size)
                        .unwrap();
                    offset += size + mdat.size as usize;
                    continue;
                }
                _ => {}
            }
            offset += size;
        }
        let header = builder.unwrap().finish().unwrap().header;
        let ftyp = parse_atom_header(&header, header.len() as u64).unwrap();
        let moov_offset = ftyp.size as usize;
        let moov =
            parse_atom_header(&header[moov_offset..], (header.len() - moov_offset) as u64).unwrap();
        assert_eq!(moov.kind, *b"moov");
        header[moov_offset..moov_offset + moov.size as usize].to_vec()
    }

    #[test]
    fn rejects_a_hostile_media_edit_through_public_parse() {
        // Arrange: a version 1 edit list whose first entry starts at media time i64::MIN
        let mut moov = converted_moov();
        let elst = atom_offsets(&moov, b"elst")[0];
        assert_eq!(moov[elst + 8], 1, "version 1 elst");
        let entry = elst + 16;
        moov[entry..entry + 8].copy_from_slice(&0_u64.to_be_bytes());
        moov[entry + 8..entry + 16].copy_from_slice(&i64::MIN.to_be_bytes());

        // Act
        let result = Mp4Index::parse(&moov, u64::MAX);

        // Assert
        let error = result
            .err()
            .expect("an i64::MIN media time is rejected")
            .to_string();
        assert!(error.contains("overflow"), "{error}");
    }

    #[test]
    fn hostile_version_one_edits_return_an_error() {
        // Arrange: an empty edit that cannot convert to media ticks, and a media
        // edit at i64::MIN after an empty edit whose shift overflows i64
        let elst = |entries: &[(u64, i64)]| {
            let mut payload = Vec::new();
            payload.extend_from_slice(&(entries.len() as u32).to_be_bytes());
            for &(segment_duration, media_time) in entries {
                payload.extend_from_slice(&segment_duration.to_be_bytes());
                payload.extend_from_slice(&media_time.to_be_bytes());
                payload.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
            }
            plain_box(b"edts", &full_box(b"elst", 1, 0, &payload))
        };

        // Act / Assert
        assert!(read_edit_shift(&elst(&[(u64::MAX, -1)]), 1, 90_000).is_err());
        assert!(read_edit_shift(&elst(&[(1, -1), (100, i64::MIN)]), 1, 90_000).is_err());
    }

    fn moov(file: &[u8]) -> &[u8] {
        let mut offset = 0;
        while let Ok(Some((size, kind))) = peek(&file[offset..]) {
            if kind == b"moov" {
                return &file[offset..offset + size];
            }
            offset += size;
        }
        panic!("fixture has no moov atom");
    }

    fn parse_file(file: &[u8]) -> Result<Mp4Index> {
        Mp4Index::parse(moov(file), file.len() as u64)
    }

    fn of_kind(index: &Mp4Index, kind: SampleKind) -> Vec<&IndexedSample> {
        index
            .samples()
            .iter()
            .filter(|sample| sample.kind == kind)
            .collect()
    }

    fn bytes_of<'a>(file: &'a [u8], sample: &IndexedSample) -> &'a [u8] {
        &file[sample.offset as usize..sample.offset as usize + sample.size as usize]
    }

    #[test]
    fn rejects_a_fragmented_movie_that_lists_no_samples() {
        // Arrange / Act
        let error = parse_file(FIXTURE_MP4)
            .err()
            .expect("a moov without samples is rejected")
            .to_string();

        // Assert
        assert!(error.contains("lists no samples"), "{error}");
    }

    #[test]
    fn indexes_the_tracks_of_a_progressive_file_in_decode_order() {
        // Arrange / Act
        let index = parse_file(FIXTURE_PROGRESSIVE_MP4).unwrap();

        // Assert
        let video = of_kind(&index, SampleKind::Video);
        let audio = of_kind(&index, SampleKind::Audio);
        assert_eq!((video.len(), audio.len()), (10, 31));
        assert_eq!(
            video.iter().filter(|sample| sample.is_sync).count(),
            2,
            "one keyframe per 8-frame GOP"
        );
        assert!(video[0].is_sync && !video[1].is_sync);
        assert!(
            index
                .samples()
                .windows(2)
                .all(|pair| pair[0].dts <= pair[1].dts)
        );
        assert!(index.samples().iter().all(|sample| {
            (sample.offset + sample.size as u64) as usize <= FIXTURE_PROGRESSIVE_MP4.len()
        }));
        assert_eq!(video[0].size, 2185);
        assert!(index.duration().micros() > 600_000 && index.duration().micros() < 700_000);
    }

    #[test]
    fn applies_composition_offsets_and_edit_lists_to_b_frame_video() {
        // Arrange
        let index = parse_file(FIXTURE_PROGRESSIVE_MP4).unwrap();
        let video = of_kind(&index, SampleKind::Video);
        let audio = of_kind(&index, SampleKind::Audio);

        // Assert
        assert!(video[1].pts > video[2].pts);
        assert!(video.windows(2).all(|pair| pair[0].dts < pair[1].dts));
        // Assert: the edit lists line the tracks up, so the picture follows the
        // audio by its 1024 priming samples and the timeline starts at zero
        assert_eq!(index.samples()[0].dts.micros(), 0);
        assert_eq!(video[0].pts.micros() - audio[0].pts.micros(), 21_333);
    }

    #[test]
    fn reorder_delay_is_the_largest_lead_of_presentation_over_decode_time() {
        // Arrange
        let b_frames = parse_file(FIXTURE_PROGRESSIVE_MP4).unwrap();
        let no_b_frames = parse_file(FIXTURE_MP3_MP4).unwrap();

        // Act
        let delays = (b_frames.reorder_delay(), no_b_frames.reorder_delay());

        // Assert: a P-frame shown four 15 fps frames after it is decoded
        assert_eq!(delays.0.micros(), 266_667);
        assert_eq!(delays.1, Timestamp::ZERO);
        assert!(
            b_frames
                .samples()
                .iter()
                .all(|sample| sample.dts.saturating_add(delays.0) >= sample.pts)
        );
    }

    #[test]
    fn converts_video_samples_to_annex_b_with_parameter_sets_on_keyframes() {
        // Arrange
        let index = parse_file(FIXTURE_PROGRESSIVE_MP4).unwrap();
        let video = of_kind(&index, SampleKind::Video);
        let config = index.video.as_ref().unwrap();

        // Act
        let keyframe = index
            .annexb_video_sample(bytes_of(FIXTURE_PROGRESSIVE_MP4, video[0]), true)
            .unwrap();
        let delta = index
            .annexb_video_sample(bytes_of(FIXTURE_PROGRESSIVE_MP4, video[1]), false)
            .unwrap();

        // Assert
        assert!(keyframe.starts_with(&config.parameter_sets_annexb()));
        assert!(delta.starts_with(&[0, 0, 0, 1]));
        assert!(!delta.starts_with(&config.parameter_sets_annexb()));
        assert_eq!(config.codec_string(), "avc1.4D400A");
    }

    #[test]
    fn indexes_mp3_audio_as_raw_frames() {
        // Arrange / Act
        let index = parse_file(FIXTURE_MP3_MP4).unwrap();

        // Assert
        assert_eq!(
            index.audio,
            Some(AudioConfig::Mp3 {
                sample_rate: 48_000,
                channels: 1
            })
        );
        let audio = of_kind(&index, SampleKind::Audio);
        assert_eq!(audio.len(), 28);
        assert!(audio.iter().all(|sample| sample.is_sync));
        for (number, sample) in audio.iter().enumerate() {
            let frame = bytes_of(FIXTURE_MP3_MP4, sample);
            assert_eq!(
                (frame[0], frame[1] & 0xE0),
                (0xFF, 0xE0),
                "MPEG audio sync word of frame {number} at offset {}",
                sample.offset
            );
        }
    }

    #[test]
    fn run_lengths_listing_more_samples_than_the_track_stop_at_its_sample_count() {
        // Arrange
        let runs = [(3, 10), (3, 20)];

        // Act
        let values = expand_run_lengths(&runs, 4);

        // Assert
        assert_eq!(values, [10, 10, 10, 20]);
    }

    #[test]
    fn rejects_a_sample_that_passes_the_file_end() {
        // Arrange
        let index = parse_file(FIXTURE_PROGRESSIVE_MP4).unwrap();
        let last_end = index
            .samples()
            .iter()
            .map(|sample| sample.offset + u64::from(sample.size))
            .max()
            .unwrap();

        // Act / Assert
        assert!(
            Mp4Index::parse(moov(FIXTURE_PROGRESSIVE_MP4), last_end - 1).is_err(),
            "the last sample ends at {last_end}"
        );
        assert!(Mp4Index::parse(moov(FIXTURE_PROGRESSIVE_MP4), last_end).is_ok());
    }

    #[test]
    fn rejects_a_uniform_sample_table_that_outgrows_the_file() {
        // Arrange: stsz claims u32::MAX one-byte samples and stts agrees
        let mut moov = moov(FIXTURE_PROGRESSIVE_MP4).to_vec();
        let stsz = atom_offsets(&moov, b"stsz")[0];
        let stts = atom_offsets(&moov, b"stts")[0];
        moov[stsz + 12..stsz + 16].copy_from_slice(&1u32.to_be_bytes());
        moov[stsz + 16..stsz + 20].copy_from_slice(&u32::MAX.to_be_bytes());
        moov[stts + 12..stts + 16].copy_from_slice(&1u32.to_be_bytes());
        moov[stts + 16..stts + 20].copy_from_slice(&u32::MAX.to_be_bytes());

        // Act / Assert
        let result = Mp4Index::parse(&moov, FIXTURE_PROGRESSIVE_MP4.len() as u64);
        assert!(result.is_err());
    }

    #[test]
    fn rejects_uniform_samples_that_add_up_past_the_file_even_when_each_ends_inside_it() {
        // Arrange: the video's ten samples become 1500 bytes each; every chunk still ends inside
        // the 11980-byte file, but the samples overlap and add up to 15000 bytes
        let mut moov = moov(FIXTURE_PROGRESSIVE_MP4).to_vec();
        let stsz = atom_offsets(&moov, b"stsz")[0];
        moov[stsz + 12..stsz + 16].copy_from_slice(&1500u32.to_be_bytes());

        // Act
        let result = Mp4Index::parse(&moov, FIXTURE_PROGRESSIVE_MP4.len() as u64);

        // Assert
        assert!(result.is_err());
    }

    #[test]
    fn rejects_a_moov_header_with_an_invalid_size() {
        for size in [2u32, 3, 4, 5, 6, 7] {
            // Arrange
            let mut moov = moov(FIXTURE_PROGRESSIVE_MP4).to_vec();
            moov[..4].copy_from_slice(&size.to_be_bytes());

            // Act
            let error = Mp4Index::parse(&moov, FIXTURE_PROGRESSIVE_MP4.len() as u64)
                .err()
                .expect("invalid moov size is rejected")
                .to_string();

            // Assert
            assert!(error.contains("moov"), "size {size}: {error}");
            assert!(error.contains(&size.to_string()), "size {size}: {error}");
        }
    }

    #[test]
    fn indexes_a_moov_atom_with_a_64_bit_or_running_size() {
        // Arrange
        let original = moov(FIXTURE_PROGRESSIVE_MP4);
        let size = u32::from_be_bytes(original[..4].try_into().unwrap()) as u64;
        let mut running = original.to_vec();
        running[..4].copy_from_slice(&0u32.to_be_bytes());
        let mut extended = vec![0, 0, 0, 1, b'm', b'o', b'o', b'v'];
        extended.extend_from_slice(&(size + 8).to_be_bytes());
        extended.extend_from_slice(&original[8..]);

        // Act
        let expected = of_kind(
            &parse_file(FIXTURE_PROGRESSIVE_MP4).unwrap(),
            SampleKind::Video,
        )
        .len();
        let running_index =
            Mp4Index::parse(&running, FIXTURE_PROGRESSIVE_MP4.len() as u64).unwrap();
        let extended_index =
            Mp4Index::parse(&extended, FIXTURE_PROGRESSIVE_MP4.len() as u64).unwrap();

        // Assert
        assert_eq!(of_kind(&running_index, SampleKind::Video).len(), expected);
        assert_eq!(of_kind(&extended_index, SampleKind::Video).len(), expected);
    }

    #[test]
    fn indexes_a_file_whose_mdat_has_a_64_bit_size_or_runs_to_the_end() {
        // Arrange: the fixture puts moov before mdat
        let original = FIXTURE_MP3_MP4;
        let mdat = atom_offsets(original, b"mdat")[0];
        let mdat_size = u32::from_be_bytes(original[mdat..mdat + 4].try_into().unwrap());
        let mut running_to_the_end = original.to_vec();
        running_to_the_end[mdat..mdat + 4].copy_from_slice(&0u32.to_be_bytes());
        let mut large = original[..mdat].to_vec();
        large.extend_from_slice(&1u32.to_be_bytes());
        large.extend_from_slice(b"mdat");
        large.extend_from_slice(&(u64::from(mdat_size) + 8).to_be_bytes());
        large.extend_from_slice(&original[mdat + 8..]);

        for file in [running_to_the_end, large] {
            // Act
            let index = parse_file(&file).unwrap();

            // Assert
            assert_eq!(of_kind(&index, SampleKind::Audio).len(), 28);
        }
    }

    #[test]
    fn fragment_demuxer_describes_mp3_audio() {
        // Arrange
        let mut demuxer = Demuxer::new();

        // Act
        let events = demuxer.push(moov(FIXTURE_MP3_MP4)).unwrap();

        // Assert
        assert!(events.contains(&MediaEvent::AudioConfig(AudioConfig::Mp3 {
            sample_rate: 48_000,
            channels: 1
        })));
    }

    mod properties {
        use proptest::{collection::vec, prelude::*, sample::Index};

        use super::{
            super::{ChunkRun, Mp4Index, SampleKind, SampleTable, micros_i64, rebase},
            moov,
        };
        use crate::{
            mp4::Demuxer,
            test_support::{
                FIXTURE_PROGRESSIVE_MP4, atom_offsets, atom_words, boundary_u32, overwrite_words,
            },
        };

        fn sample_table_words(moov: &[u8]) -> Vec<usize> {
            let sizes = [b"trak", b"mdia", b"minf", b"stbl", b"edts"]
                .into_iter()
                .flat_map(|kind| atom_offsets(moov, kind));
            let fields = [
                b"mvhd", b"mdhd", b"elst", b"stts", b"ctts", b"stss", b"stsc", b"stsz", b"stco",
            ]
            .into_iter()
            .flat_map(|kind| atom_offsets(moov, kind))
            .flat_map(|offset| atom_words(moov, offset));
            sizes.chain(fields).collect()
        }

        #[derive(Debug)]
        struct Track {
            timescale: u32,
            edit_shift: i64,
            samples: Vec<(u32, i32, u32)>,
            chunk_lengths: Vec<usize>,
        }

        impl Track {
            fn table(&self) -> SampleTable {
                let mut chunk_runs: Vec<ChunkRun> = Vec::new();
                let mut chunk_offsets = Vec::new();
                let mut offset = 0u64;
                let mut sample = 0;
                for (index, &length) in self.chunk_lengths.iter().enumerate() {
                    if chunk_runs
                        .last()
                        .is_none_or(|run| run.samples_per_chunk as usize != length)
                    {
                        chunk_runs.push(ChunkRun {
                            first_chunk: index as u32 + 1,
                            samples_per_chunk: length as u32,
                        });
                    }
                    chunk_offsets.push(offset);
                    let sizes = &self.samples[sample..sample + length];
                    offset += sizes
                        .iter()
                        .map(|&(_, _, size)| u64::from(size))
                        .sum::<u64>()
                        + 100;
                    sample += length;
                }
                SampleTable {
                    durations: self
                        .samples
                        .iter()
                        .map(|&(duration, _, _)| duration)
                        .collect(),
                    composition_offsets: self
                        .samples
                        .iter()
                        .map(|&(_, offset, _)| offset)
                        .collect(),
                    sizes: self.samples.iter().map(|&(_, _, size)| size).collect(),
                    sync_samples: None,
                    chunk_offsets,
                    chunk_runs,
                }
            }

            fn times(&self) -> Vec<(i64, i64)> {
                let mut decode_time = -self.edit_shift;
                self.samples
                    .iter()
                    .map(|&(duration, composition, _)| {
                        let times = (
                            micros_i64(i128::from(decode_time), self.timescale),
                            micros_i64(
                                i128::from(decode_time) + i128::from(composition),
                                self.timescale,
                            ),
                        );
                        decode_time += i64::from(duration);
                        times
                    })
                    .collect()
            }
        }

        fn track() -> impl Strategy<Value = Track> {
            let sample = (0..3_000u32, -6_000..6_000i32, 1..2_000u32);
            (
                prop_oneof![Just(1_000u32), Just(48_000), Just(90_000)],
                prop_oneof![Just(0i64), -6_000..6_000i64],
                vec(vec(sample, 1..4), 1..6),
            )
                .prop_map(|(timescale, edit_shift, chunks)| Track {
                    timescale,
                    edit_shift,
                    chunk_lengths: chunks.iter().map(Vec::len).collect(),
                    samples: chunks.into_iter().flatten().collect(),
                })
        }

        const FIXTURE_FILE_SIZE: u64 = FIXTURE_PROGRESSIVE_MP4.len() as u64;

        #[derive(Debug)]
        enum Mutation {
            Byte(Index, u8),
            Word(Index, u32),
            Eight(Index, i64),
            Insert(Index, Vec<u8>),
            Delete(Index, usize),
            Duplicate(Index, usize),
        }

        fn mutation() -> impl Strategy<Value = Mutation> {
            prop_oneof![
                (
                    any::<Index>(),
                    prop_oneof![Just(0u8), Just(0x7f), Just(0x80), Just(0xff), any::<u8>()]
                )
                    .prop_map(|(index, value)| Mutation::Byte(index, value)),
                (any::<Index>(), boundary_u32())
                    .prop_map(|(index, value)| Mutation::Word(index, value)),
                (
                    any::<Index>(),
                    prop_oneof![
                        Just(i64::MIN),
                        Just(i64::MAX),
                        Just(-1),
                        Just(0),
                        any::<i64>()
                    ]
                )
                    .prop_map(|(index, value)| Mutation::Eight(index, value)),
                (any::<Index>(), vec(any::<u8>(), 1..=8))
                    .prop_map(|(index, bytes)| Mutation::Insert(index, bytes)),
                (any::<Index>(), 1..=16_usize)
                    .prop_map(|(index, len)| Mutation::Delete(index, len)),
                (any::<Index>(), 1..=16_usize)
                    .prop_map(|(index, len)| Mutation::Duplicate(index, len)),
            ]
        }

        fn mutate(bytes: &[u8], mutations: &[Mutation]) -> Vec<u8> {
            let mut out = bytes.to_vec();
            for mutation in mutations {
                match mutation {
                    Mutation::Byte(index, value) => {
                        if !out.is_empty() {
                            let position = index.index(out.len());
                            out[position] = *value;
                        }
                    }
                    Mutation::Word(index, value) => {
                        if out.len() >= 4 {
                            let position = index.index(out.len() - 3);
                            out[position..position + 4].copy_from_slice(&value.to_be_bytes());
                        }
                    }
                    Mutation::Eight(index, value) => {
                        if out.len() >= 8 {
                            let position = index.index(out.len() - 7);
                            out[position..position + 8].copy_from_slice(&value.to_be_bytes());
                        }
                    }
                    Mutation::Insert(index, bytes) => {
                        let position = index.index(out.len() + 1);
                        out.splice(position..position, bytes.iter().copied());
                    }
                    Mutation::Delete(index, len) => {
                        if !out.is_empty() {
                            let position = index.index(out.len());
                            let end = (position + len).min(out.len());
                            out.drain(position..end);
                        }
                    }
                    Mutation::Duplicate(index, len) => {
                        if !out.is_empty() {
                            let position = index.index(out.len());
                            let end = (position + len).min(out.len());
                            let copy = out[position..end].to_vec();
                            out.splice(position..position, copy);
                        }
                    }
                }
            }
            out
        }

        proptest! {
            #[test]
            fn the_index_starts_at_zero_and_keeps_each_samples_times(track in track()) {
                // Arrange
                let table = track.table();

                // Act
                let raw = table
                    .expand(SampleKind::Video, track.timescale, track.edit_shift, u64::MAX)
                    .unwrap();
                let (indexed, _) = rebase(raw).unwrap();

                // Assert
                let times = track.times();
                let base = times.iter().flat_map(|&(dts, pts)| [dts, pts]).min().unwrap();
                prop_assert_eq!(indexed.len(), times.len());
                let mut offset = None;
                for (sample, &(dts, pts)) in indexed.iter().zip(&times) {
                    prop_assert_eq!(sample.dts.micros() as i64, dts - base);
                    prop_assert_eq!(sample.pts.micros() as i64, pts - base);
                    prop_assert!(offset.is_none_or(|offset| sample.offset >= offset));
                    offset = Some(sample.offset + u64::from(sample.size));
                }
            }

            #[test]
            fn arbitrary_mutations_of_a_valid_moov_never_panic(
                mutations in vec(mutation(), 1..6),
                file_size in prop_oneof![
                    Just(0u64),
                    Just(FIXTURE_FILE_SIZE),
                    Just(u64::MAX),
                    0..=FIXTURE_FILE_SIZE * 2,
                ],
            ) {
                // Arrange
                let valid = moov(FIXTURE_PROGRESSIVE_MP4);
                let mutated = mutate(valid, &mutations);

                // Act / Assert: neither parser may panic on any mutation
                let _ = Mp4Index::parse(&mutated, file_size);
                let mut demuxer = Demuxer::new();
                let _ = demuxer.push(&mutated).and_then(|_| demuxer.finish());
            }

            #[test]
            fn a_malformed_sample_table_is_an_error_not_a_panic(
                writes in vec((any::<Index>(), boundary_u32()), 1..4),
                file_size in prop_oneof![Just(0u64), Just(FIXTURE_FILE_SIZE)],
            ) {
                // Arrange
                let moov = moov(FIXTURE_PROGRESSIVE_MP4);
                let moov = overwrite_words(moov, &sample_table_words(moov), &writes);

                // Act / Assert
                let _ = Mp4Index::parse(&moov, file_size);
            }

            #[test]
            fn an_accepted_index_keeps_every_sample_within_the_file(
                writes in vec((any::<Index>(), boundary_u32()), 0..=4),
                file_size in prop_oneof![
                    Just(0u64),
                    Just(1),
                    Just(FIXTURE_FILE_SIZE - 1),
                    Just(FIXTURE_FILE_SIZE),
                    Just(FIXTURE_FILE_SIZE + 1),
                    0..=FIXTURE_FILE_SIZE * 2,
                ],
            ) {
                // Arrange
                let moov = moov(FIXTURE_PROGRESSIVE_MP4);
                let moov = overwrite_words(moov, &sample_table_words(moov), &writes);

                // Act
                let parsed = Mp4Index::parse(&moov, file_size);

                // Assert
                if let Ok(index) = parsed {
                    for sample in index.samples() {
                        prop_assert!(
                            sample.offset + u64::from(sample.size) <= file_size,
                            "sample at offset {} with size {} passes the {}-byte file",
                            sample.offset,
                            sample.size,
                            file_size
                        );
                    }
                }
            }
        }
    }
}

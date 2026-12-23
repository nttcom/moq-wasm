use std::ops::Range;

use anyhow::{Context, Result, ensure};
use bytes::{BufMut, Bytes, BytesMut};

use crate::{
    mp4::{
        atom::{Atom, FullAtom, find, full_atom, parse_atom_header, read_u32, strict_atoms},
        fragment::read_fragment_strict,
        isobmff::{UNITY_MATRIX, ftyp, full_box, plain_box},
        track::{Media, read_track},
    },
    sample::Timestamp,
};

const MOVIE_TIMESCALE: u32 = 1_000_000;
const EMPTY_EDIT_MEDIA_TIME: i64 = -1;
const MOVIE_CHILDREN: [&[u8]; 4] = [b"mvhd", b"trak", b"mvex", b"udta"];

/// Builds a progressive MP4 plan (`ftyp`, `moov`, one `mdat`) from the
/// top-level atoms of a fragmented MP4, without holding media data.
///
/// Feed the source `moov` to [`Self::new`], then each complete `moof` and its
/// following `mdat` to [`Self::push_fragment`]. [`Self::finish`] returns the
/// header bytes to write first and the source file ranges to copy after it in
/// order.
pub struct ProgressiveMp4 {
    tracks: Vec<TrackState>,
    ranges: Vec<Range<u64>>,
    payload_offset: u64,
}

/// The header and source ranges of a progressive MP4. Writing `header` and
/// then copying each range of the source file in order produces the file.
#[derive(Debug)]
pub struct ProgressivePlan {
    pub header: Bytes,
    pub ranges: Vec<Range<u64>>,
}

struct TrackState {
    track_id: u32,
    handler: [u8; 4],
    tkhd: SourceTkhd,
    mdhd: SourceMdhd,
    hdlr: Bytes,
    media_header: Bytes,
    dinf: Bytes,
    stsd: Bytes,
    samples: Vec<SampleRecord>,
}

struct SourceTkhd {
    flags: u32,
    track_id: u32,
    layer: u16,
    alternate_group: u16,
    volume: u16,
    matrix: [u32; 9],
    width: u32,
    height: u32,
}

struct SourceMdhd {
    flags: u32,
    timescale: u32,
    language: u16,
}

struct SampleRecord {
    decode_time: u64,
    duration: u64,
    size: u32,
    composition_offset: i64,
    is_sync: bool,
    output_offset: u64,
}

struct TrackTables {
    stts: Vec<(u32, u32)>,
    ctts: Option<Vec<(u32, i32)>>,
    stss: Option<Vec<u32>>,
    sizes: Vec<u32>,
    stsc: Vec<(u32, u32)>,
    chunk_offsets: Vec<u64>,
    media_duration: u64,
    media_time: i64,
    delay_movie: u64,
    edit_duration_movie: u64,
}

impl ProgressiveMp4 {
    /// Reads the source movie's track metadata. The `moov` atom must be
    /// complete and include its header.
    pub fn new(moov: &[u8]) -> Result<Self> {
        let header = parse_atom_header(moov, moov.len() as u64)?;
        ensure!(header.kind == *b"moov", "expected a moov atom");
        let size = usize::try_from(header.size).context("moov size does not fit in memory")?;
        let payload = moov
            .get(header.header_length as usize..size)
            .context("moov atom is truncated")?;
        let children = strict_atoms(payload)?;
        for atom in &children {
            ensure!(
                MOVIE_CHILDREN.contains(&atom.kind),
                "unexpected atom {} in moov",
                atom.kind.escape_ascii()
            );
        }
        ensure!(
            children.iter().any(|atom| atom.kind == b"mvex"),
            "moov has no mvex atom; not a fragmented movie"
        );
        let tracks = children
            .iter()
            .filter(|atom| atom.kind == b"trak")
            .map(read_source_track)
            .collect::<Result<Vec<_>>>()?;
        ensure!(!tracks.is_empty(), "moov declares no tracks");
        for (index, track) in tracks.iter().enumerate() {
            ensure!(
                tracks[..index]
                    .iter()
                    .all(|other| other.track_id != track.track_id),
                "duplicate track id {}",
                track.track_id
            );
        }
        Ok(Self {
            tracks,
            ranges: Vec::new(),
            payload_offset: 0,
        })
    }

    /// Adds one complete fragment. `moof_offset` is the source file offset of
    /// the `moof` atom, and `mdat_size` is the total size of the following
    /// `mdat` atom, header included.
    pub fn push_fragment(&mut self, moof: &[u8], moof_offset: u64, mdat_size: u64) -> Result<()> {
        let header = parse_atom_header(moof, moof.len() as u64)?;
        ensure!(header.kind == *b"moof", "expected a moof atom");
        let moof_size = usize::try_from(header.size).context("moof size does not fit in memory")?;
        ensure!(moof_size == moof.len(), "moof atom is truncated");
        let payload = moof
            .get(header.header_length as usize..)
            .context("moof atom is truncated")?;
        ensure!(mdat_size >= 8, "mdat size {mdat_size} is below its header");
        let mdat_payload_length =
            usize::try_from(mdat_size - 8).context("mdat is too large to index")?;
        let fragment = read_fragment_strict(payload, moof_size, mdat_payload_length)?;
        let mdat_payload_start = moof_offset
            .checked_add(header.size)
            .and_then(|offset| offset.checked_add(8))
            .context("fragment offset overflow")?;
        let mdat_payload_bytes =
            u64::try_from(mdat_payload_length).context("mdat is too large to index")?;
        mdat_payload_start
            .checked_add(mdat_payload_bytes)
            .context("fragment offset overflow")?;

        let mut intervals = Vec::new();
        let mut total_samples = 0_usize;
        for run in &fragment.runs {
            let mut offset_in_mdat = run
                .data_offset
                .checked_sub(fragment.media_data_offset)
                .context("trun data offset precedes mdat payload")?;
            for sample in &run.samples {
                let end = offset_in_mdat
                    .checked_add(sample.size)
                    .context("sample offset overflow")?;
                ensure!(
                    end <= mdat_payload_length,
                    "mdat is shorter than sample at offset {offset_in_mdat}"
                );
                u32::try_from(sample.size).context("sample size does not fit in 32 bits")?;
                intervals.push((offset_in_mdat, end));
                total_samples = total_samples
                    .checked_add(1)
                    .context("sample count overflow")?;
                offset_in_mdat = end;
            }
        }
        ensure!(total_samples > 0, "fragment has no samples");
        intervals.sort_unstable();
        let mut position = 0_usize;
        for (start, end) in intervals {
            ensure!(
                start >= position,
                "sample at offset {start} overlaps the previous sample ending at {position}"
            );
            ensure!(
                start == position,
                "mdat payload has a {}-byte gap at offset {position}",
                start - position
            );
            position = end;
        }
        ensure!(
            position == mdat_payload_length,
            "mdat payload has {} bytes after the last sample",
            mdat_payload_length - position
        );

        let Self {
            tracks,
            ranges,
            payload_offset,
        } = self;
        for run in &fragment.runs {
            tracks
                .iter()
                .position(|track| track.track_id == run.track_id)
                .with_context(|| format!("fragment references unknown track {}", run.track_id))?;
            let mut decode_time = run.decode_time;
            for sample in &run.samples {
                decode_time = decode_time
                    .checked_add(sample.duration)
                    .context("decode time overflow")?;
            }
        }
        payload_offset
            .checked_add(mdat_payload_bytes)
            .context("mdat payload size overflow")?;

        for run in &fragment.runs {
            let track_index = tracks
                .iter()
                .position(|track| track.track_id == run.track_id)
                .context("fragment references a track that disappeared")?;
            let track = &mut tracks[track_index];
            let mut offset_in_mdat = run
                .data_offset
                .checked_sub(fragment.media_data_offset)
                .context("trun data offset precedes mdat payload")?;
            let mut decode_time = run.decode_time;
            let mut chunk_source = None;
            let mut chunk_bytes = 0_u64;
            let mut chunk_samples = 0_u32;
            let mut output_offset = *payload_offset;
            for sample in &run.samples {
                let end = offset_in_mdat
                    .checked_add(sample.size)
                    .context("sample offset overflow")?;
                let size =
                    u32::try_from(sample.size).context("sample size does not fit in 32 bits")?;
                let source_offset = mdat_payload_start
                    .checked_add(offset_in_mdat as u64)
                    .context("sample offset overflow")?;
                if chunk_source.is_none() {
                    chunk_source = Some(source_offset);
                }
                track.samples.push(SampleRecord {
                    decode_time,
                    duration: sample.duration,
                    size,
                    composition_offset: sample.composition_offset,
                    is_sync: sample.is_sync,
                    output_offset,
                });
                chunk_bytes = chunk_bytes
                    .checked_add(sample.size as u64)
                    .context("chunk size overflow")?;
                chunk_samples = chunk_samples
                    .checked_add(1)
                    .context("sample count overflow")?;
                output_offset = output_offset
                    .checked_add(sample.size as u64)
                    .context("mdat payload size overflow")?;
                offset_in_mdat = end;
                decode_time = decode_time
                    .checked_add(sample.duration)
                    .context("decode time overflow")?;
            }
            if chunk_samples > 0 {
                *payload_offset = output_offset;
                if let Some(start) = chunk_source {
                    let end = start.checked_add(chunk_bytes).context("range overflow")?;
                    push_range(ranges, start, end);
                }
            }
        }
        Ok(())
    }

    /// Builds the progressive header and source copy ranges. Fails when the
    /// input had no samples.
    pub fn finish(mut self) -> Result<ProgressivePlan> {
        ensure!(
            self.tracks.iter().any(|track| !track.samples.is_empty()),
            "fragmented file has no samples"
        );
        for track in &mut self.tracks {
            track.samples.sort_by_key(|sample| sample.decode_time);
        }
        let tables: Vec<_> = self
            .tracks
            .iter()
            .map(build_track_tables)
            .collect::<Result<_>>()?;
        let next_track_id = self
            .tracks
            .iter()
            .map(|track| track.track_id)
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .context("track id overflow")?;
        let movie_duration = tables
            .iter()
            .map(|table| {
                table
                    .delay_movie
                    .checked_add(table.edit_duration_movie)
                    .context("track duration overflow")
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .max()
            .unwrap_or(0);
        let moov_length =
            build_moov(&self.tracks, &tables, 0, movie_duration, next_track_id)?.len();
        let mdat_header = mdat_header(self.payload_offset)?;
        let header_length = (ftyp().len() + moov_length + mdat_header.len()) as u64;
        let moov = build_moov(
            &self.tracks,
            &tables,
            header_length,
            movie_duration,
            next_track_id,
        )?;
        debug_assert_eq!(moov.len(), moov_length);
        let mut header = BytesMut::with_capacity(header_length as usize);
        header.put_slice(&ftyp());
        header.put_slice(&moov);
        header.put_slice(&mdat_header);
        Ok(ProgressivePlan {
            header: header.freeze(),
            ranges: self.ranges,
        })
    }
}

fn read_source_track(trak: &Atom) -> Result<TrackState> {
    let tkhd_atom = find(trak.payload, b"tkhd").context("trak has no tkhd")?;
    let tkhd = parse_tkhd(&full_atom(tkhd_atom.payload, "tkhd")?)?;
    let (track_id, track) = read_track(trak)?.context("trak declares an unsupported codec")?;
    ensure!(
        track_id == tkhd.track_id,
        "trak track id {track_id} disagrees with tkhd {}",
        tkhd.track_id
    );
    let mdia = find(trak.payload, b"mdia").context("trak has no mdia")?;
    let mdhd_atom = find(mdia.payload, b"mdhd").context("mdia has no mdhd")?;
    let mdhd = parse_mdhd(&full_atom(mdhd_atom.payload, "mdhd")?)?;
    let hdlr_atom = find(mdia.payload, b"hdlr").context("mdia has no hdlr")?;
    let hdlr_header = full_atom(hdlr_atom.payload, "hdlr")?;
    let handler: [u8; 4] = hdlr_header
        .body
        .get(4..8)
        .context("hdlr has no handler type")?
        .try_into()?;
    ensure!(
        (handler == *b"vide" && matches!(&track.media, Media::Video(_)))
            || (handler == *b"soun" && matches!(&track.media, Media::Audio(_))),
        "track {track_id} handler {} disagrees with its media",
        handler.escape_ascii()
    );
    let minf = find(mdia.payload, b"minf").context("mdia has no minf")?;
    let media_header = find(minf.payload, b"vmhd")
        .or_else(|| find(minf.payload, b"smhd"))
        .context("minf has no media header")?;
    let dinf = find(minf.payload, b"dinf").context("minf has no dinf")?;
    let stbl = find(minf.payload, b"stbl").context("minf has no stbl")?;
    let stsd = find(stbl.payload, b"stsd").context("stbl has no stsd")?;
    Ok(TrackState {
        track_id: tkhd.track_id,
        handler,
        tkhd,
        mdhd,
        hdlr: copy_box(&hdlr_atom)?,
        media_header: copy_box(&media_header)?,
        dinf: copy_box(&dinf)?,
        stsd: copy_box(&stsd)?,
        samples: Vec::new(),
    })
}

fn copy_box(atom: &Atom) -> Result<Bytes> {
    let kind: &[u8; 4] = atom
        .kind
        .try_into()
        .context("atom kind is not four bytes")?;
    Ok(plain_box(kind, atom.payload))
}

fn parse_tkhd(header: &FullAtom) -> Result<SourceTkhd> {
    let body = header.body;
    let v1 = header.is_version_one();
    let track_id = read_u32(body, if v1 { 16 } else { 8 })?;
    let (layer_offset, volume_offset, matrix_offset, width_offset, height_offset) = if v1 {
        (40, 44, 48, 84, 88)
    } else {
        (28, 32, 36, 72, 76)
    };
    let mut matrix = [0_u32; 9];
    for (index, value) in matrix.iter_mut().enumerate() {
        *value = read_u32(body, matrix_offset + index * 4)?;
    }
    Ok(SourceTkhd {
        flags: header.flags,
        track_id,
        layer: read_u16(body, layer_offset)?,
        alternate_group: read_u16(body, layer_offset + 2)?,
        volume: read_u16(body, volume_offset)?,
        matrix,
        width: read_u32(body, width_offset)?,
        height: read_u32(body, height_offset)?,
    })
}

fn parse_mdhd(header: &FullAtom) -> Result<SourceMdhd> {
    let body = header.body;
    let v1 = header.is_version_one();
    let timescale = read_u32(body, if v1 { 16 } else { 8 })?;
    ensure!(timescale != 0, "mdhd declares a zero timescale");
    let language = read_u16(body, if v1 { 28 } else { 16 })?;
    Ok(SourceMdhd {
        flags: header.flags,
        timescale,
        language,
    })
}

fn read_u16(data: &[u8], offset: usize) -> Result<u16> {
    let bytes = data
        .get(offset..offset + 2)
        .context("16-bit field is truncated")?;
    Ok(u16::from_be_bytes(bytes.try_into()?))
}

fn build_track_tables(track: &TrackState) -> Result<TrackTables> {
    ensure!(
        track.samples.len() <= u32::MAX as usize,
        "track {} has too many samples",
        track.track_id
    );
    let timescale = track.mdhd.timescale;
    let mut stts: Vec<(u32, u32)> = Vec::new();
    let mut media_duration = 0_u64;
    let mut media_time = 0_i64;
    let mut delay_movie = 0_u64;
    let mut edit_duration_movie = 0_u64;
    if let Some(first) = track.samples.first() {
        let mut decode_time = 0_u64;
        let mut min_composition = i128::MAX;
        let mut max_presentation_end = i128::MIN;
        for (index, sample) in track.samples.iter().enumerate() {
            let duration = match track.samples.get(index + 1) {
                Some(next) => next
                    .decode_time
                    .checked_sub(sample.decode_time)
                    .context("decode time goes backwards")?,
                None => sample.duration,
            };
            let duration =
                u32::try_from(duration).context("sample duration does not fit in 32 bits")?;
            media_duration = media_duration
                .checked_add(u64::from(duration))
                .context("track duration overflow")?;
            push_run_length(&mut stts, duration);
            let composition = i128::from(decode_time) + i128::from(sample.composition_offset);
            min_composition = min_composition.min(composition);
            max_presentation_end = max_presentation_end.max(composition + i128::from(duration));
            decode_time = decode_time
                .checked_add(u64::from(duration))
                .context("decode time overflow")?;
        }
        ensure!(
            min_composition >= 0,
            "track {} has a presentation time before its first decode time",
            track.track_id
        );
        media_time =
            i64::try_from(min_composition).context("media time does not fit in 64 bits")?;
        let delay_media = i128::from(first.decode_time)
            .checked_add(min_composition)
            .context("edit delay overflow")?;
        let delay_media =
            u64::try_from(delay_media).context("edit delay does not fit in 64 bits")?;
        let edit_duration_media = max_presentation_end
            .checked_sub(min_composition)
            .context("edit duration overflow")?;
        let edit_duration_media =
            u64::try_from(edit_duration_media).context("edit duration does not fit in 64 bits")?;
        // The edit list stores the delay in microseconds and the reader rounds
        // it back to media ticks.
        let delay = Timestamp::from_ticks(delay_media, timescale);
        ensure!(
            delay.ticks(timescale) == delay_media,
            "track {} starts at tick {delay_media}, which microseconds cannot hold at timescale {timescale}",
            track.track_id
        );
        delay_movie = delay.micros();
        edit_duration_movie = Timestamp::from_ticks(edit_duration_media, timescale).micros();
    }
    let ctts = if track
        .samples
        .iter()
        .any(|sample| sample.composition_offset != 0)
    {
        let mut entries: Vec<(u32, i32)> = Vec::new();
        for sample in &track.samples {
            let offset = i32::try_from(sample.composition_offset)
                .context("composition offset does not fit in 32 bits")?;
            push_run_length(&mut entries, offset);
        }
        Some(entries)
    } else {
        None
    };
    let stss = if track.handler == *b"vide" && track.samples.iter().any(|sample| !sample.is_sync) {
        Some(
            track
                .samples
                .iter()
                .enumerate()
                .filter(|(_, sample)| sample.is_sync)
                .map(|(index, _)| index as u32 + 1)
                .collect(),
        )
    } else {
        None
    };
    let sizes = track.samples.iter().map(|sample| sample.size).collect();
    let mut chunks: Vec<(u64, u32)> = Vec::new();
    let mut previous_end: Option<u64> = None;
    for sample in &track.samples {
        let end = sample
            .output_offset
            .checked_add(u64::from(sample.size))
            .context("sample offset overflow")?;
        if previous_end == Some(sample.output_offset)
            && let Some(last) = chunks.last_mut()
        {
            last.1 = last.1.checked_add(1).context("sample count overflow")?;
        } else {
            chunks.push((sample.output_offset, 1));
        }
        previous_end = Some(end);
    }
    ensure!(
        chunks.len() <= u32::MAX as usize,
        "track {} has too many chunks",
        track.track_id
    );
    let mut stsc: Vec<(u32, u32)> = Vec::new();
    let mut chunk_offsets = Vec::with_capacity(chunks.len());
    for (index, &(offset, samples_per_chunk)) in chunks.iter().enumerate() {
        if stsc
            .last()
            .is_none_or(|&(_, count)| count != samples_per_chunk)
        {
            stsc.push((index as u32 + 1, samples_per_chunk));
        }
        chunk_offsets.push(offset);
    }
    Ok(TrackTables {
        stts,
        ctts,
        stss,
        sizes,
        stsc,
        chunk_offsets,
        media_duration,
        media_time,
        delay_movie,
        edit_duration_movie,
    })
}

fn push_run_length<T: PartialEq + Copy>(entries: &mut Vec<(u32, T)>, value: T) {
    if let Some((count, last)) = entries.last_mut()
        && *last == value
    {
        *count += 1;
    } else {
        entries.push((1, value));
    }
}

fn build_moov(
    tracks: &[TrackState],
    tables: &[TrackTables],
    base_offset: u64,
    movie_duration: u64,
    next_track_id: u32,
) -> Result<Bytes> {
    let mut moov = BytesMut::new();
    moov.put_slice(&write_mvhd(movie_duration, next_track_id));
    for (track, table) in tracks.iter().zip(tables) {
        let track_duration = table
            .delay_movie
            .checked_add(table.edit_duration_movie)
            .context("track duration overflow")?;
        let mut trak = BytesMut::new();
        trak.put_slice(&write_tkhd(track, track_duration));
        trak.put_slice(&write_edts(
            table.media_time,
            table.delay_movie,
            table.edit_duration_movie,
        ));
        let mut minf = BytesMut::new();
        minf.put_slice(&track.media_header);
        minf.put_slice(&track.dinf);
        minf.put_slice(&write_stbl(track, table, base_offset)?);
        let mut mdia = BytesMut::new();
        mdia.put_slice(&write_mdhd(track, table.media_duration));
        mdia.put_slice(&track.hdlr);
        mdia.put_slice(&plain_box(b"minf", &minf));
        trak.put_slice(&plain_box(b"mdia", &mdia));
        moov.put_slice(&plain_box(b"trak", &trak));
    }
    Ok(plain_box(b"moov", &moov))
}

fn write_mvhd(duration: u64, next_track_id: u32) -> Bytes {
    let mut payload = BytesMut::new();
    payload.put_u64(0);
    payload.put_u64(0);
    payload.put_u32(MOVIE_TIMESCALE);
    payload.put_u64(duration);
    payload.put_u32(0x0001_0000);
    payload.put_u16(0x0100);
    payload.put_u16(0);
    payload.put_bytes(0, 8);
    for value in UNITY_MATRIX {
        payload.put_u32(value);
    }
    payload.put_bytes(0, 24);
    payload.put_u32(next_track_id);
    full_box(b"mvhd", 1, 0, &payload)
}

fn write_tkhd(track: &TrackState, duration: u64) -> Bytes {
    let tkhd = &track.tkhd;
    let mut payload = BytesMut::new();
    payload.put_u64(0);
    payload.put_u64(0);
    payload.put_u32(tkhd.track_id);
    payload.put_u32(0);
    payload.put_u64(duration);
    payload.put_bytes(0, 8);
    payload.put_u16(tkhd.layer);
    payload.put_u16(tkhd.alternate_group);
    payload.put_u16(tkhd.volume);
    payload.put_u16(0);
    for value in tkhd.matrix {
        payload.put_u32(value);
    }
    payload.put_u32(tkhd.width);
    payload.put_u32(tkhd.height);
    full_box(b"tkhd", 1, tkhd.flags, &payload)
}

fn write_mdhd(track: &TrackState, duration: u64) -> Bytes {
    let mdhd = &track.mdhd;
    let mut payload = BytesMut::new();
    payload.put_u64(0);
    payload.put_u64(0);
    payload.put_u32(mdhd.timescale);
    payload.put_u64(duration);
    payload.put_u16(mdhd.language);
    payload.put_u16(0);
    full_box(b"mdhd", 1, mdhd.flags, &payload)
}

fn write_edts(media_time: i64, delay_movie: u64, edit_duration_movie: u64) -> Bytes {
    let mut payload = BytesMut::new();
    payload.put_u32(if delay_movie > 0 { 2 } else { 1 });
    if delay_movie > 0 {
        payload.put_u64(delay_movie);
        payload.put_i64(EMPTY_EDIT_MEDIA_TIME);
        payload.put_i16(1);
        payload.put_i16(0);
    }
    payload.put_u64(edit_duration_movie);
    payload.put_i64(media_time);
    payload.put_i16(1);
    payload.put_i16(0);
    plain_box(b"edts", &full_box(b"elst", 1, 0, &payload))
}

fn write_stbl(track: &TrackState, table: &TrackTables, base_offset: u64) -> Result<Bytes> {
    let mut payload = BytesMut::new();
    payload.put_slice(&track.stsd);
    let mut stts = BytesMut::new();
    stts.put_u32(table.stts.len() as u32);
    for &(count, delta) in &table.stts {
        stts.put_u32(count);
        stts.put_u32(delta);
    }
    payload.put_slice(&full_box(b"stts", 0, 0, &stts));
    if let Some(ctts) = &table.ctts {
        let mut body = BytesMut::new();
        body.put_u32(ctts.len() as u32);
        for &(count, offset) in ctts {
            body.put_u32(count);
            body.put_i32(offset);
        }
        payload.put_slice(&full_box(b"ctts", 1, 0, &body));
    }
    if let Some(stss) = &table.stss {
        let mut body = BytesMut::new();
        body.put_u32(stss.len() as u32);
        for &sample in stss {
            body.put_u32(sample);
        }
        payload.put_slice(&full_box(b"stss", 0, 0, &body));
    }
    let mut stsz = BytesMut::new();
    stsz.put_u32(0);
    stsz.put_u32(table.sizes.len() as u32);
    for &size in &table.sizes {
        stsz.put_u32(size);
    }
    payload.put_slice(&full_box(b"stsz", 0, 0, &stsz));
    let mut stsc = BytesMut::new();
    stsc.put_u32(table.stsc.len() as u32);
    for &(first_chunk, samples_per_chunk) in &table.stsc {
        stsc.put_u32(first_chunk);
        stsc.put_u32(samples_per_chunk);
        stsc.put_u32(1);
    }
    payload.put_slice(&full_box(b"stsc", 0, 0, &stsc));
    let mut co64 = BytesMut::new();
    co64.put_u32(table.chunk_offsets.len() as u32);
    for &offset in &table.chunk_offsets {
        let offset = base_offset
            .checked_add(offset)
            .context("chunk offset overflow")?;
        co64.put_u64(offset);
    }
    payload.put_slice(&full_box(b"co64", 0, 0, &co64));
    Ok(plain_box(b"stbl", &payload))
}

fn mdat_header(payload_length: u64) -> Result<Bytes> {
    let mut out = BytesMut::new();
    if let Some(total) = payload_length.checked_add(8)
        && total <= u64::from(u32::MAX)
    {
        out.put_u32(total as u32);
        out.put_slice(b"mdat");
    } else {
        let total = payload_length
            .checked_add(16)
            .context("mdat size overflow")?;
        out.put_u32(1);
        out.put_slice(b"mdat");
        out.put_u64(total);
    }
    Ok(out.freeze())
}

fn push_range(ranges: &mut Vec<Range<u64>>, start: u64, end: u64) {
    if start >= end {
        return;
    }
    if let Some(last) = ranges.last_mut()
        && last.end == start
    {
        last.end = end;
    } else {
        ranges.push(start..end);
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use proptest::{collection::vec, prelude::*};

    use super::ProgressiveMp4;
    use crate::{
        MediaEvent, Timestamp,
        mp4::{
            Demuxer, Fmp4Muxer, Mp4Index, SampleKind,
            atom::{atoms, find, full_atom, parse_atom_header, read_i64, read_u32, read_u64},
        },
        sample::{AudioConfig, AudioSample, StreamSet, VideoSample},
        test_support::{
            FIXTURE_MP4, convert_fragmented_mp4, cuts, delta_frame_annexb, fixture_video_config,
            keyframe_annexb, mono_48k, push_in_chunks,
        },
    };

    fn mux(events: &[MediaEvent]) -> Vec<u8> {
        let mut muxer = Fmp4Muxer::new();
        let mut out = Vec::new();
        for event in events {
            out.extend_from_slice(&muxer.push(event).unwrap());
        }
        out.extend_from_slice(&muxer.finish().unwrap());
        out
    }

    fn demux_chunks(data: &[u8], cuts: &[proptest::sample::Index]) -> Vec<MediaEvent> {
        let mut demuxer = Demuxer::new();
        let mut events = push_in_chunks(data, cuts, |chunk| demuxer.push(chunk)).unwrap();
        events.extend(demuxer.finish().unwrap());
        events
    }

    fn demux(data: &[u8]) -> Vec<MediaEvent> {
        demux_chunks(data, &[])
    }

    fn outcome_chunks(
        data: &[u8],
        cuts: &[proptest::sample::Index],
    ) -> (Vec<MediaEvent>, Option<String>) {
        let mut demuxer = Demuxer::new();
        let mut events = Vec::new();
        let error = push_in_chunks(data, cuts, |chunk| {
            let mut parsed = demuxer.push(chunk)?;
            events.append(&mut parsed);
            Ok(parsed)
        })
        .and_then(|_| {
            demuxer.finish().map(|mut finished| {
                events.append(&mut finished);
            })
        })
        .err()
        .map(|error| error.to_string());
        (events, error)
    }

    fn convert(file: &[u8]) -> Vec<u8> {
        convert_fragmented_mp4(file).unwrap()
    }

    fn audio_fragmented_file() -> Vec<u8> {
        mux(&[
            MediaEvent::Streams(StreamSet {
                has_video: false,
                has_audio: true,
            }),
            MediaEvent::AudioConfig(AudioConfig::Aac(mono_48k())),
            MediaEvent::Audio(AudioSample {
                data: sample_data(2),
                pts: Timestamp::ZERO,
                audio_level: None,
            }),
            MediaEvent::Audio(AudioSample {
                data: sample_data(2),
                pts: Timestamp::from_millis(20),
                audio_level: None,
            }),
        ])
    }

    fn first_fragment(file: &[u8]) -> (Vec<u8>, u64, u64) {
        let mut offset = 0_usize;
        while offset < file.len() {
            let header = parse_atom_header(&file[offset..], (file.len() - offset) as u64).unwrap();
            let size = header.size as usize;
            if header.kind == *b"moof" {
                let mdat_offset = offset + size;
                let mdat =
                    parse_atom_header(&file[mdat_offset..], (file.len() - mdat_offset) as u64)
                        .unwrap();
                assert_eq!(mdat.kind, *b"mdat");
                return (
                    file[offset..offset + size].to_vec(),
                    offset as u64,
                    mdat.size,
                );
            }
            offset += size;
        }
        panic!("file has no moof");
    }

    fn atom_body_offset(bytes: &[u8], kind: &[u8; 4]) -> usize {
        bytes.windows(4).position(|window| window == kind).unwrap() + 8
    }

    fn moov_payload(moov: &[u8]) -> &[u8] {
        let header = parse_atom_header(moov, moov.len() as u64).unwrap();
        &moov[header.header_length as usize..header.size as usize]
    }

    fn trak(moov: &[u8], track_index: usize) -> crate::mp4::atom::Atom<'_> {
        atoms(moov_payload(moov))
            .filter(|atom| atom.kind == b"trak")
            .nth(track_index)
            .unwrap()
    }

    fn edit_list(moov: &[u8], track_index: usize) -> Vec<(u64, i64)> {
        let trak = trak(moov, track_index);
        let edts = find(trak.payload, b"edts").unwrap();
        let elst = find(edts.payload, b"elst").unwrap();
        let header = full_atom(elst.payload, "elst").unwrap();
        assert!(header.is_version_one());
        let count = read_u32(header.body, 0).unwrap() as usize;
        (0..count)
            .map(|index| {
                let offset = 4 + index * 20;
                (
                    read_u64(header.body, offset).unwrap(),
                    read_i64(header.body, offset + 8).unwrap(),
                )
            })
            .collect()
    }

    fn chunk_offsets(moov: &[u8], track_index: usize) -> Vec<u64> {
        let trak = trak(moov, track_index);
        let mut payload = trak.payload;
        for kind in [b"mdia", b"minf", b"stbl"] {
            payload = find(payload, kind).unwrap().payload;
        }
        let co64 = find(payload, b"co64").unwrap();
        let header = full_atom(co64.payload, "co64").unwrap();
        let count = read_u32(header.body, 0).unwrap() as usize;
        (0..count)
            .map(|index| read_u64(header.body, 4 + index * 8).unwrap())
            .collect()
    }

    fn movie_duration(moov: &[u8]) -> u64 {
        let mvhd = find(moov_payload(moov), b"mvhd").unwrap();
        let header = full_atom(mvhd.payload, "mvhd").unwrap();
        assert!(header.is_version_one());
        read_u64(header.body, 20).unwrap()
    }

    fn track_duration(moov: &[u8], track_index: usize) -> u64 {
        let trak = trak(moov, track_index);
        let tkhd = find(trak.payload, b"tkhd").unwrap();
        let header = full_atom(tkhd.payload, "tkhd").unwrap();
        assert!(header.is_version_one());
        read_u64(header.body, 24).unwrap()
    }

    fn moov(file: &[u8]) -> &[u8] {
        let mut offset = 0;
        while offset < file.len() {
            let header = parse_atom_header(&file[offset..], (file.len() - offset) as u64).unwrap();
            if header.kind == *b"moov" {
                return &file[offset..offset + header.size as usize];
            }
            offset += header.size as usize;
        }
        panic!("no moov");
    }

    fn same_events(left: &[MediaEvent], right: &[MediaEvent]) -> Result<(), String> {
        if left.len() != right.len() {
            return Err(format!(
                "event counts differ: {} vs {}",
                left.len(),
                right.len()
            ));
        }
        for (index, (left, right)) in left.iter().zip(right).enumerate() {
            match (left, right) {
                (MediaEvent::Streams(left), MediaEvent::Streams(right)) if left == right => {}
                (MediaEvent::VideoConfig(left), MediaEvent::VideoConfig(right))
                    if left == right => {}
                (MediaEvent::AudioConfig(left), MediaEvent::AudioConfig(right))
                    if left == right => {}
                (MediaEvent::Video(left), MediaEvent::Video(right)) => {
                    if left.data != right.data
                        || left.is_keyframe != right.is_keyframe
                        || left.pts != right.pts
                        || left.dts != right.dts
                    {
                        return Err(format!(
                            "video event {index} differs: left pts {} dts {} key {} len {}, right pts {} dts {} key {} len {}",
                            left.pts.micros(),
                            left.dts.micros(),
                            left.is_keyframe,
                            left.data.len(),
                            right.pts.micros(),
                            right.dts.micros(),
                            right.is_keyframe,
                            right.data.len()
                        ));
                    }
                }
                (MediaEvent::Audio(left), MediaEvent::Audio(right)) => {
                    if left.data != right.data
                        || left.audio_level != right.audio_level
                        || left.pts != right.pts
                    {
                        return Err(format!(
                            "audio event {index} differs: left pts {} len {}, right pts {} len {}",
                            left.pts.micros(),
                            left.data.len(),
                            right.pts.micros(),
                            right.data.len()
                        ));
                    }
                }
                _ => return Err(format!("event {index} kinds differ")),
            }
        }
        Ok(())
    }

    #[test]
    fn converts_a_fragmented_fixture_to_a_progressive_file() {
        // Arrange
        let fragmented = FIXTURE_MP4;
        let expected = demux(fragmented);

        // Act
        let progressive = convert(fragmented);
        let actual = demux(&progressive);
        let index = Mp4Index::parse(moov(&progressive), progressive.len() as u64).unwrap();

        // Assert
        assert_eq!(
            same_events(&expected, &actual),
            Ok(()),
            "fixture conversion must preserve events"
        );
        let mut offset = 0;
        let mut top = Vec::new();
        while offset < progressive.len() {
            let header =
                parse_atom_header(&progressive[offset..], (progressive.len() - offset) as u64)
                    .unwrap();
            top.push(header.kind);
            offset += header.size as usize;
        }
        assert_eq!(top, [*b"ftyp", *b"moov", *b"mdat"]);
        assert!(index.video.is_some());
        assert!(index.audio.is_some());
    }

    #[test]
    fn rejects_a_fragmented_file_without_samples() {
        // Arrange
        let moov = moov(FIXTURE_MP4).to_vec();
        let builder = ProgressiveMp4::new(&moov).unwrap();

        // Act
        let error = builder.finish().unwrap_err().to_string();

        // Assert
        assert!(error.contains("no samples"), "{error}");
    }

    #[test]
    fn push_fragment_rejects_an_unknown_track() {
        // Arrange
        let fragmented = audio_fragmented_file();
        let moov_bytes = moov(&fragmented).to_vec();
        let (mut moof, moof_offset, mdat_size) = first_fragment(&fragmented);
        let tfhd = atom_body_offset(&moof, b"tfhd");
        moof[tfhd..tfhd + 4].copy_from_slice(&9999_u32.to_be_bytes());
        let mut builder = ProgressiveMp4::new(&moov_bytes).unwrap();

        // Act
        let error = builder
            .push_fragment(&moof, moof_offset, mdat_size)
            .unwrap_err()
            .to_string();

        // Assert
        assert!(
            error.contains("fragment references unknown track 9999"),
            "{error}"
        );
    }

    #[test]
    fn push_fragment_rejects_an_mdat_with_uncovered_bytes() {
        // Arrange
        let fragmented = audio_fragmented_file();
        let moov_bytes = moov(&fragmented).to_vec();
        let (moof, moof_offset, mdat_size) = first_fragment(&fragmented);
        let mut builder = ProgressiveMp4::new(&moov_bytes).unwrap();

        // Act
        let error = builder
            .push_fragment(&moof, moof_offset, mdat_size + 1)
            .unwrap_err()
            .to_string();

        // Assert
        assert!(
            error.contains("mdat payload has 1 bytes after the last sample"),
            "{error}"
        );
    }

    #[test]
    fn push_fragment_rejects_a_moof_offset_that_overflows() {
        // Arrange
        let fragmented = audio_fragmented_file();
        let moov_bytes = moov(&fragmented).to_vec();
        let (moof, _, mdat_size) = first_fragment(&fragmented);
        let mut builder = ProgressiveMp4::new(&moov_bytes).unwrap();

        // Act
        let error = builder
            .push_fragment(&moof, u64::MAX, mdat_size)
            .unwrap_err()
            .to_string();

        // Assert
        assert!(error.contains("fragment offset overflow"), "{error}");
    }

    #[test]
    fn push_fragment_leaves_the_builder_unchanged_on_error() {
        // Arrange
        let fragmented = audio_fragmented_file();
        let moov_bytes = moov(&fragmented).to_vec();
        let (mut bad_moof, moof_offset, mdat_size) = first_fragment(&fragmented);
        let tfhd = atom_body_offset(&bad_moof, b"tfhd");
        bad_moof[tfhd..tfhd + 4].copy_from_slice(&9999_u32.to_be_bytes());
        let (moof, _, _) = first_fragment(&fragmented);
        let mut expected_builder = ProgressiveMp4::new(&moov_bytes).unwrap();
        expected_builder
            .push_fragment(&moof, moof_offset, mdat_size)
            .unwrap();
        let expected = expected_builder.finish().unwrap();
        let mut builder = ProgressiveMp4::new(&moov_bytes).unwrap();

        // Act
        builder
            .push_fragment(&bad_moof, moof_offset, mdat_size)
            .unwrap_err();
        builder
            .push_fragment(&moof, moof_offset, mdat_size)
            .unwrap();
        let plan = builder.finish().unwrap();

        // Assert
        assert_eq!(plan.header, expected.header);
        assert_eq!(plan.ranges, expected.ranges);
    }

    #[test]
    fn converts_out_of_order_audio_samples_in_file_order() {
        // Arrange: the second fragment starts before the first ends
        let events = vec![
            MediaEvent::Streams(StreamSet {
                has_video: false,
                has_audio: true,
            }),
            MediaEvent::AudioConfig(AudioConfig::Aac(mono_48k())),
            MediaEvent::Audio(AudioSample {
                data: sample_data(2),
                pts: Timestamp::from_millis(100),
                audio_level: None,
            }),
            MediaEvent::Audio(AudioSample {
                data: sample_data(2),
                pts: Timestamp::from_millis(50),
                audio_level: None,
            }),
        ];
        let fragmented = mux(&events);
        let expected = demux(&fragmented);

        // Act
        let progressive = convert(&fragmented);
        let actual = demux(&progressive);
        let offsets = chunk_offsets(moov(&progressive), 0);

        // Assert: events stay in file order with their table times, and the
        // table's chunks point backwards in the output mdat
        assert_eq!(same_events(&expected, &actual), Ok(()));
        let times: Vec<u64> = actual
            .iter()
            .filter_map(|event| match event {
                MediaEvent::Audio(sample) => Some(sample.pts.micros()),
                _ => None,
            })
            .collect();
        assert_eq!(times, [100_000, 50_000]);
        assert!(offsets.len() >= 2 && offsets[0] > offsets[1], "{offsets:?}");
    }

    #[test]
    fn converts_audio_at_a_48khz_origin_without_losing_a_microsecond() {
        // Arrange: ticks 2048, 3072 and 4096 at 48 kHz
        let events = vec![
            MediaEvent::Streams(StreamSet {
                has_video: false,
                has_audio: true,
            }),
            MediaEvent::AudioConfig(AudioConfig::Aac(mono_48k())),
            MediaEvent::Audio(AudioSample {
                data: sample_data(2),
                pts: Timestamp::from_ticks(2048, 48_000),
                audio_level: None,
            }),
            MediaEvent::Audio(AudioSample {
                data: sample_data(2),
                pts: Timestamp::from_ticks(3072, 48_000),
                audio_level: None,
            }),
            MediaEvent::Audio(AudioSample {
                data: sample_data(2),
                pts: Timestamp::from_ticks(4096, 48_000),
                audio_level: None,
            }),
        ];
        let fragmented = mux(&events);

        // Act
        let progressive = convert(&fragmented);
        let actual = demux(&progressive);

        // Assert
        let times: Vec<u64> = actual
            .iter()
            .filter_map(|event| match event {
                MediaEvent::Audio(sample) => Some(sample.pts.micros()),
                _ => None,
            })
            .collect();
        assert_eq!(times, [42_666, 64_000, 85_333]);
    }

    #[test]
    fn writes_an_edit_list_covering_the_presentation_window() {
        // Arrange: nine 40 ms frames, each presented 50 ms after its decode time
        let mut events = vec![
            MediaEvent::Streams(StreamSet {
                has_video: true,
                has_audio: false,
            }),
            MediaEvent::VideoConfig(fixture_video_config()),
        ];
        for index in 0..9_u64 {
            let dts = Timestamp::from_micros(index * 40_000);
            events.push(MediaEvent::Video(VideoSample {
                data: if index == 0 {
                    keyframe_annexb()
                } else {
                    delta_frame_annexb()
                },
                is_keyframe: index == 0,
                pts: Timestamp::from_micros(index * 40_000 + 50_000),
                dts,
            }));
        }
        let fragmented = mux(&events);

        // Act
        let progressive = convert(&fragmented);
        let moov = moov(&progressive);
        let edits = edit_list(moov, 0);

        // Assert: ISO/IEC 14496-12 §8.6.6, in the 1,000,000 movie timescale and
        // the 90,000 video timescale
        assert_eq!(edits, [(50_000, -1), (360_000, 4_500)]);
        assert_eq!(movie_duration(moov), 410_000);
        assert_eq!(track_duration(moov, 0), 410_000);
        assert_eq!(
            movie_duration(moov),
            edits.iter().map(|&(duration, _)| duration).sum::<u64>()
        );
        assert_eq!(
            same_events(&demux(&fragmented), &demux(&progressive)),
            Ok(())
        );
    }

    #[test]
    fn omits_the_empty_edit_when_the_delay_is_zero() {
        // Arrange: audio starting at zero
        let events = vec![
            MediaEvent::Streams(StreamSet {
                has_video: false,
                has_audio: true,
            }),
            MediaEvent::AudioConfig(AudioConfig::Aac(mono_48k())),
            MediaEvent::Audio(AudioSample {
                data: sample_data(2),
                pts: Timestamp::ZERO,
                audio_level: None,
            }),
            MediaEvent::Audio(AudioSample {
                data: sample_data(2),
                pts: Timestamp::from_millis(20),
                audio_level: None,
            }),
        ];
        let fragmented = mux(&events);

        // Act
        let progressive = convert(&fragmented);
        let moov = moov(&progressive);
        let edits = edit_list(moov, 0);

        // Assert
        assert_eq!(edits, [(41_333, 0)]);
        assert_eq!(movie_duration(moov), 41_333);
    }

    #[test]
    fn rejects_a_start_time_the_edit_list_cannot_hold() {
        // Arrange: audio starting at 100 ms, with a timescale finer than the
        // edit list's microseconds
        let events = vec![
            MediaEvent::Streams(StreamSet {
                has_video: false,
                has_audio: true,
            }),
            MediaEvent::AudioConfig(AudioConfig::Aac(mono_48k())),
            MediaEvent::Audio(AudioSample {
                data: sample_data(2),
                pts: Timestamp::from_millis(100),
                audio_level: None,
            }),
        ];
        let mut fragmented = mux(&events);
        let mdhd = fragmented
            .windows(4)
            .position(|window| window == b"mdhd")
            .unwrap()
            - 4;
        fragmented[mdhd + 20..mdhd + 24].copy_from_slice(&8_371_072_u32.to_be_bytes());

        // Act
        let error = convert_fragmented_mp4(&fragmented).unwrap_err().to_string();

        // Assert
        assert!(error.contains("cannot hold"), "{error}");
    }

    #[test]
    fn rejects_a_negative_smallest_composition_time() {
        // Arrange: the first frame is presented before its decode time
        let events = vec![
            MediaEvent::Streams(StreamSet {
                has_video: true,
                has_audio: false,
            }),
            MediaEvent::VideoConfig(fixture_video_config()),
            MediaEvent::Video(VideoSample {
                data: keyframe_annexb(),
                is_keyframe: true,
                pts: Timestamp::ZERO,
                dts: Timestamp::from_millis(100),
            }),
            MediaEvent::Video(VideoSample {
                data: delta_frame_annexb(),
                is_keyframe: false,
                pts: Timestamp::from_millis(140),
                dts: Timestamp::from_millis(140),
            }),
        ];
        let fragmented = mux(&events);

        // Act
        let error = convert_fragmented_mp4(&fragmented).unwrap_err().to_string();

        // Assert
        assert!(error.contains("presentation time"), "{error}");
    }

    #[test]
    fn keeps_negative_composition_offsets_after_the_first_presentation() {
        // Arrange: the first frame leads by 100 ms, later frames trail by 50 ms
        let events = vec![
            MediaEvent::Streams(StreamSet {
                has_video: true,
                has_audio: false,
            }),
            MediaEvent::VideoConfig(fixture_video_config()),
            MediaEvent::Video(VideoSample {
                data: keyframe_annexb(),
                is_keyframe: true,
                pts: Timestamp::from_millis(100),
                dts: Timestamp::ZERO,
            }),
            MediaEvent::Video(VideoSample {
                data: delta_frame_annexb(),
                is_keyframe: false,
                pts: Timestamp::from_millis(150),
                dts: Timestamp::from_millis(200),
            }),
            MediaEvent::Video(VideoSample {
                data: delta_frame_annexb(),
                is_keyframe: false,
                pts: Timestamp::from_millis(250),
                dts: Timestamp::from_millis(300),
            }),
        ];
        let fragmented = mux(&events);

        // Act
        let progressive = convert(&fragmented);

        // Assert
        assert_eq!(
            same_events(&demux(&fragmented), &demux(&progressive)),
            Ok(())
        );
    }

    #[test]
    fn writes_a_64_bit_mdat_header_past_four_gigabytes() {
        // Arrange
        let boundary = u64::from(u32::MAX) - 8;

        // Act
        let small = super::mdat_header(boundary).unwrap();
        let large = super::mdat_header(boundary + 1).unwrap();

        // Assert
        assert_eq!(&small[..4], &u32::MAX.to_be_bytes());
        assert_eq!(&small[4..], b"mdat");
        assert_eq!(&large[..4], &1_u32.to_be_bytes());
        assert_eq!(&large[4..8], b"mdat");
        assert_eq!(&large[8..], &(boundary + 1 + 16).to_be_bytes());
    }

    #[test]
    fn rejects_a_progressive_file_with_mdat_before_moov() {
        // Arrange: ftyp, then an mdat, then a moov
        let progressive = convert(FIXTURE_MP4);
        let ftyp_len = parse_atom_header(&progressive, progressive.len() as u64)
            .unwrap()
            .size as usize;
        let moov_bytes = moov(&progressive).to_vec();
        let moov_offset = progressive
            .windows(4)
            .position(|window| window == b"moov")
            .unwrap()
            - 4;
        let mut before = progressive[..ftyp_len].to_vec();
        before.extend_from_slice(&progressive[ftyp_len..moov_offset]);
        before.extend_from_slice(&progressive[moov_offset + moov_bytes.len()..]);
        before.extend_from_slice(&moov_bytes);
        let mut demuxer = Demuxer::new();

        // Act
        let error = demuxer
            .push(&before)
            .and_then(|_| demuxer.finish())
            .unwrap_err()
            .to_string();

        // Assert
        assert!(error.contains("mdat before moov"), "{error}");
    }

    fn sample_data(len: usize) -> Bytes {
        Bytes::from(vec![0xAB; len])
    }

    fn video_track() -> impl Strategy<Value = Vec<MediaEvent>> {
        let start = prop_oneof![
            Just(0_u64),
            1..1_000_u64,
            1_000_000_000..2_000_000_000_u64,
            1_000_000_000_000..1_100_000_000_000_u64,
        ];
        let step = prop_oneof![
            Just(0_u64),
            1..100_u64,
            16_666..50_000_u64,
            100_000..2_000_000_u64,
        ];
        let composition = prop_oneof![Just(0_i64), 0..500_000_i64];
        (start, vec((step, composition, any::<bool>()), 0..=8)).prop_map(|(start, frames)| {
            let mut dts = start;
            frames
                .into_iter()
                .map(|(step, composition, keyframe)| {
                    let sample = VideoSample {
                        data: if keyframe {
                            keyframe_annexb()
                        } else {
                            delta_frame_annexb()
                        },
                        is_keyframe: keyframe,
                        pts: Timestamp::from_micros(dts.saturating_add_signed(composition)),
                        dts: Timestamp::from_micros(dts),
                    };
                    dts = dts.saturating_add(step);
                    MediaEvent::Video(sample)
                })
                .collect()
        })
    }

    fn audio_track() -> impl Strategy<Value = Vec<MediaEvent>> {
        let start = prop_oneof![
            Just(0_u64),
            1..1_000_u64,
            1_000_000_000..2_000_000_000_u64,
            1_000_000_000_000..1_100_000_000_000_u64,
        ];
        let step = prop_oneof![
            Just(0_i64),
            1..100_i64,
            20_000..40_000_i64,
            100_000..2_000_000_i64,
            -300_000..0_i64,
        ];
        (start, vec((step, 1..16_usize), 0..=10)).prop_map(|(start, frames)| {
            let mut dts = start;
            frames
                .into_iter()
                .map(|(step, len)| {
                    let sample = AudioSample {
                        data: sample_data(len),
                        pts: Timestamp::from_micros(dts),
                        audio_level: None,
                    };
                    dts = dts.saturating_add_signed(step);
                    MediaEvent::Audio(sample)
                })
                .collect()
        })
    }

    fn generated_file() -> impl Strategy<Value = Vec<MediaEvent>> {
        (
            prop_oneof![Just((true, true)), Just((true, false)), Just((false, true)),],
            video_track(),
            audio_track(),
        )
            .prop_flat_map(|((has_video, has_audio), video, audio)| {
                let video = if has_video { video } else { Vec::new() };
                let audio = if has_audio { audio } else { Vec::new() };
                let total = video.len() + audio.len();
                vec(any::<bool>(), total).prop_map(move |flags| {
                    let mut events = vec![MediaEvent::Streams(StreamSet {
                        has_video,
                        has_audio,
                    })];
                    if has_video {
                        events.push(MediaEvent::VideoConfig(fixture_video_config()));
                    }
                    if has_audio {
                        events.push(MediaEvent::AudioConfig(AudioConfig::Aac(mono_48k())));
                    }
                    let mut video = video.clone().into_iter().peekable();
                    let mut audio = audio.clone().into_iter().peekable();
                    for flag in flags {
                        let take_video = (flag && video.peek().is_some()) || audio.peek().is_none();
                        let event = if take_video {
                            video.next()
                        } else {
                            audio.next()
                        };
                        if let Some(event) = event {
                            events.push(event);
                        }
                    }
                    events
                })
            })
            .prop_filter("at least one sample", |events| {
                events
                    .iter()
                    .any(|event| matches!(event, MediaEvent::Video(_) | MediaEvent::Audio(_)))
            })
    }

    proptest! {
        #[test]
        fn converting_to_progressive_preserves_the_demuxed_events(events in generated_file()) {
            // Arrange
            let fragmented = mux(&events);
            let expected = demux(&fragmented);

            // Act
            let progressive = convert(&fragmented);
            let actual = demux(&progressive);
            let index = Mp4Index::parse(moov(&progressive), progressive.len() as u64);

            // Assert
            let result = same_events(&expected, &actual);
            prop_assert!(result.is_ok(), "{}", result.unwrap_err());
            prop_assert!(index.is_ok(), "Mp4Index::parse failed: {:?}", index.err());
        }

        #[test]
        fn progressive_demux_does_not_depend_on_chunking(
            events in generated_file(),
            cuts in cuts(),
        ) {
            // Arrange
            let fragmented = mux(&events);
            let progressive = convert(&fragmented);
            let whole = demux(&progressive);

            // Act
            let chunked = demux_chunks(&progressive, &cuts);

            // Assert
            prop_assert_eq!(chunked, whole);
        }

        #[test]
        fn progressive_demux_of_a_corrupt_sample_does_not_depend_on_chunking(
            events in generated_file().prop_filter(
                "at least two video samples",
                |events| {
                    events
                        .iter()
                        .filter(|event| matches!(event, MediaEvent::Video(_)))
                        .count()
                        >= 2
                },
            ),
            cuts in cuts(),
        ) {
            // Arrange: corrupt the last video sample so earlier samples decode first
            let fragmented = mux(&events);
            let mut progressive = convert(&fragmented);
            let index = Mp4Index::parse(moov(&progressive), progressive.len() as u64).unwrap();
            let sample = index
                .samples()
                .iter()
                .filter(|sample| sample.kind == SampleKind::Video)
                .max_by_key(|sample| sample.offset)
                .unwrap();
            let start = sample.offset as usize;
            progressive[start..start + 4].copy_from_slice(&u32::MAX.to_be_bytes());
            let whole = outcome_chunks(&progressive, &[]);

            // Act
            let chunked = outcome_chunks(&progressive, &cuts);

            // Assert
            prop_assert_eq!(chunked, whole);
        }
    }
}

use std::collections::{BTreeMap, VecDeque};

use anyhow::{Context, Error, Result, bail, ensure};
use bytes::{Bytes, BytesMut};

use crate::{
    mp4::{
        atom::{atoms, find, full_atom, read_u32},
        fragment::{SampleEntry, read_fragment},
        index::{
            UNKNOWN_FILE_SAMPLE_LIMIT, read_edit_timeline, read_movie_timescale, read_sample_table,
        },
        track::{Media, Track, find_path, read_track},
    },
    sample::{MediaEvent, StreamSet, Timestamp},
};

#[derive(Default)]
pub struct Demuxer {
    buffer: BytesMut,
    position: u64,
    tracks: BTreeMap<u32, Track>,
    pending_moof: Option<PendingMoof>,
    deferred_error: Option<Error>,
    movie_seen: bool,
    progressive: Option<ProgressiveState>,
}

struct PendingMoof {
    atom: Bytes,
    header_length: usize,
}

struct ProgressiveState {
    samples: VecDeque<ScheduledSample>,
    mdat: Option<StreamingMdat>,
}

struct ScheduledSample {
    track_id: u32,
    offset: u64,
    size: u32,
    dts: Timestamp,
    pts: Timestamp,
    is_sync: bool,
}

#[derive(Clone, Copy)]
struct StreamingMdat {
    payload_start: u64,
    end: u64,
}

impl Demuxer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the events of the atoms completed by `data`. When an atom is
    /// invalid after events were parsed in the same call, returns those events
    /// and fails on the next `push` or `finish`; otherwise fails at once.
    pub fn push(&mut self, data: &[u8]) -> Result<Vec<MediaEvent>> {
        self.take_deferred_error()?;
        self.buffer.extend_from_slice(data);
        let mut events = Vec::new();
        loop {
            match self.read_atom() {
                Ok(Some(parsed)) => {
                    events.extend(parsed);
                    if self.deferred_error.is_some() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(error) if events.is_empty() => return Err(error),
                Err(error) => {
                    self.deferred_error = Some(error);
                    break;
                }
            }
        }
        Ok(events)
    }

    pub fn finish(&mut self) -> Result<Vec<MediaEvent>> {
        self.take_deferred_error()?;
        ensure!(self.buffer.is_empty(), "truncated MP4 atom at end of input");
        ensure!(
            self.pending_moof.is_none(),
            "fragment has no mdat at end of input"
        );
        if let Some(progressive) = &self.progressive {
            ensure!(
                progressive.mdat.is_none(),
                "truncated MP4 mdat at end of input"
            );
            if let Some(sample) = progressive.samples.front() {
                bail!(
                    "sample at offset {} is missing from the input",
                    sample.offset
                );
            }
        }
        Ok(Vec::new())
    }

    fn take_deferred_error(&mut self) -> Result<()> {
        self.deferred_error.take().map_or(Ok(()), Err)
    }

    fn read_atom(&mut self) -> Result<Option<Vec<MediaEvent>>> {
        if self
            .progressive
            .as_ref()
            .is_some_and(|progressive| progressive.mdat.is_some())
        {
            return self.stream_progressive_mdat();
        }
        let Some((size, header_length, kind)) =
            peek_atom(&self.buffer, self.progressive.is_some())?
        else {
            return Ok(None);
        };
        if kind == *b"mdat" {
            ensure!(self.movie_seen, "MP4 has mdat before moov");
            if self.progressive.is_some() {
                let atom_start = self.position;
                let end = atom_start.checked_add(size).context("atom size overflow")?;
                let payload_start = atom_start
                    .checked_add(header_length as u64)
                    .context("atom offset overflow")?;
                let _ = self.buffer.split_to(header_length);
                self.position = payload_start;
                self.progressive
                    .as_mut()
                    .expect("checked progressive mode above")
                    .mdat = Some(StreamingMdat { payload_start, end });
                return self.stream_progressive_mdat();
            }
        }
        if (self.buffer.len() as u64) < size {
            return Ok(None);
        }
        let size_usize = usize::try_from(size).context("atom size does not fit in memory")?;
        let atom = self.buffer.split_to(size_usize).freeze();
        self.position += size;
        let payload = atom.slice(header_length..);
        let events = match &kind {
            b"moov" => {
                self.movie_seen = true;
                self.read_movie(&payload)?
            }
            b"moof" => {
                ensure!(
                    self.pending_moof.is_none(),
                    "fragment has no mdat before next moof"
                );
                self.pending_moof = Some(PendingMoof {
                    atom,
                    header_length,
                });
                Vec::new()
            }
            b"mdat" => self.read_media_data(&payload)?,
            _ => Vec::new(),
        };
        Ok(Some(events))
    }

    fn read_movie(&mut self, payload: &[u8]) -> Result<Vec<MediaEvent>> {
        let progressive = !is_fragmented_movie(payload) && has_sample_table(payload);
        if progressive {
            let movie_timescale = read_movie_timescale(payload)?;
            let mut scheduled = Vec::new();
            let mut sample_budget = UNKNOWN_FILE_SAMPLE_LIMIT;
            for trak in atoms(payload).filter(|atom| atom.kind == b"trak") {
                let Some((track_id, track)) = read_track(&trak)? else {
                    continue;
                };
                let stbl = find_path(trak.payload, &[b"mdia", b"minf", b"stbl"])
                    .context("trak has no stbl")?;
                let table = read_sample_table(stbl.payload, u64::MAX, &mut sample_budget)?;
                let timeline = read_edit_timeline(trak.payload)?;
                for sample in table.expand_progressive(
                    track.timescale,
                    &timeline,
                    movie_timescale,
                    u64::MAX,
                )? {
                    scheduled.push(ScheduledSample {
                        track_id,
                        offset: sample.offset,
                        size: sample.size,
                        dts: sample.dts,
                        pts: sample.pts,
                        is_sync: sample.is_sync,
                    });
                }
                self.tracks.insert(track_id, track);
            }
            scheduled.sort_by_key(|sample| sample.offset);
            self.progressive = Some(ProgressiveState {
                samples: scheduled.into(),
                mdat: None,
            });
        } else {
            for trak in atoms(payload).filter(|atom| atom.kind == b"trak") {
                if let Some((track_id, track)) = read_track(&trak)? {
                    self.tracks.insert(track_id, track);
                }
            }
        }
        ensure!(!self.tracks.is_empty(), "moov declares no supported track");

        let mut events = vec![MediaEvent::Streams(StreamSet {
            has_video: self.has(|media| matches!(media, Media::Video(_))),
            has_audio: self.has(|media| matches!(media, Media::Audio(_))),
        })];
        for track in self.tracks.values() {
            events.push(match &track.media {
                Media::Video(config) => MediaEvent::VideoConfig(config.clone()),
                Media::Audio(config) => MediaEvent::AudioConfig(config.clone()),
            });
        }
        Ok(events)
    }

    fn has(&self, predicate: impl Fn(&Media) -> bool) -> bool {
        self.tracks.values().any(|track| predicate(&track.media))
    }

    fn read_media_data(&mut self, payload: &Bytes) -> Result<Vec<MediaEvent>> {
        let Some(moof) = self.pending_moof.take() else {
            return Ok(Vec::new());
        };
        let fragment = read_fragment(
            &moof.atom[moof.header_length..],
            moof.atom.len(),
            payload.len(),
            false,
        )?;

        let mut events = Vec::new();
        for run in fragment.runs {
            let track = self
                .tracks
                .get(&run.track_id)
                .with_context(|| format!("fragment references unknown track {}", run.track_id))?;
            let mut decode_time = run.decode_time;
            let mut offset = run
                .data_offset
                .checked_sub(fragment.media_data_offset)
                .context("trun data offset precedes mdat payload")?;
            for sample in &run.samples {
                let end = offset
                    .checked_add(sample.size as usize)
                    .context("sample offset overflow")?;
                ensure!(
                    end <= payload.len(),
                    "mdat is shorter than sample at offset {offset}"
                );
                events.push(sample.build_event(track, payload.slice(offset..end), decode_time)?);
                offset = end;
                decode_time = decode_time
                    .checked_add(sample.duration)
                    .context("decode time overflow")?;
            }
        }
        Ok(events)
    }

    fn stream_progressive_mdat(&mut self) -> Result<Option<Vec<MediaEvent>>> {
        let mut events = Vec::new();
        let outcome = stream_progressive_samples(
            &mut self.buffer,
            &mut self.position,
            &self.tracks,
            self.progressive.as_mut(),
            &mut events,
        );
        match outcome {
            Ok(StreamOutcome::NoMdat) => Ok(None),
            Ok(StreamOutcome::Finished) => Ok(Some(events)),
            Ok(StreamOutcome::Waiting) => wait_or_events(events),
            Err(error) if events.is_empty() => Err(error),
            Err(error) => {
                self.deferred_error = Some(error);
                Ok(Some(events))
            }
        }
    }
}

enum StreamOutcome {
    NoMdat,
    Finished,
    Waiting,
}

fn stream_progressive_samples(
    buffer: &mut BytesMut,
    position: &mut u64,
    tracks: &BTreeMap<u32, Track>,
    progressive: Option<&mut ProgressiveState>,
    events: &mut Vec<MediaEvent>,
) -> Result<StreamOutcome> {
    let Some(progressive) = progressive else {
        return Ok(StreamOutcome::NoMdat);
    };
    let Some(mdat) = progressive.mdat else {
        return Ok(StreamOutcome::NoMdat);
    };
    loop {
        if *position >= mdat.end {
            progressive.mdat = None;
            return Ok(StreamOutcome::Finished);
        }
        let Some(sample) = progressive.samples.front() else {
            skip_buffered(buffer, position, mdat.end);
            if *position >= mdat.end {
                progressive.mdat = None;
                return Ok(StreamOutcome::Finished);
            }
            return Ok(StreamOutcome::Waiting);
        };
        ensure!(
            sample.offset >= mdat.payload_start,
            "sample at offset {} precedes mdat at {}",
            sample.offset,
            mdat.payload_start
        );
        if sample.offset >= mdat.end {
            skip_buffered(buffer, position, mdat.end);
            if *position >= mdat.end {
                progressive.mdat = None;
                return Ok(StreamOutcome::Finished);
            }
            return Ok(StreamOutcome::Waiting);
        }
        let sample_end = sample
            .offset
            .checked_add(u64::from(sample.size))
            .context("sample offset overflow")?;
        ensure!(
            sample_end <= mdat.end,
            "sample at offset {} with size {} passes the mdat end {}",
            sample.offset,
            sample.size,
            mdat.end
        );
        if sample.offset > *position {
            skip_buffered(buffer, position, sample.offset);
            if *position < sample.offset {
                return Ok(StreamOutcome::Waiting);
            }
            continue;
        }
        ensure!(
            sample.offset == *position,
            "sample at offset {} overlaps the previous sample ending at {}",
            sample.offset,
            *position
        );
        let size = sample.size as usize;
        if buffer.len() < size {
            return Ok(StreamOutcome::Waiting);
        }
        let sample = progressive.samples.pop_front().expect("checked above");
        let data = buffer.split_to(size).freeze();
        *position += size as u64;
        let track = tracks
            .get(&sample.track_id)
            .with_context(|| format!("sample references unknown track {}", sample.track_id))?;
        events.push(track.build_event(data, sample.dts, sample.pts, sample.is_sync)?);
    }
}

fn wait_or_events(events: Vec<MediaEvent>) -> Result<Option<Vec<MediaEvent>>> {
    if events.is_empty() {
        Ok(None)
    } else {
        Ok(Some(events))
    }
}

fn skip_buffered(buffer: &mut BytesMut, position: &mut u64, until: u64) {
    let available = until.saturating_sub(*position);
    let skip = available.min(buffer.len() as u64) as usize;
    let _ = buffer.split_to(skip);
    *position += skip as u64;
}

fn peek_atom(buffer: &[u8], allow_extended: bool) -> Result<Option<(u64, usize, [u8; 4])>> {
    if buffer.len() < 8 {
        return Ok(None);
    }
    let size32 = u32::from_be_bytes(buffer[..4].try_into()?) as u64;
    let kind: [u8; 4] = buffer[4..8].try_into()?;
    if allow_extended && size32 == 1 {
        if buffer.len() < 16 {
            return Ok(None);
        }
        let size = u64::from_be_bytes(buffer[8..16].try_into()?);
        ensure!(
            size >= 16,
            "atom {} has invalid size {size}",
            kind.escape_ascii()
        );
        Ok(Some((size, 16, kind)))
    } else {
        ensure!(
            size32 >= 8,
            "atom {} has invalid size {size32}",
            kind.escape_ascii()
        );
        Ok(Some((size32, 8, kind)))
    }
}

fn is_fragmented_movie(moov: &[u8]) -> bool {
    find(moov, b"mvex").is_some()
}

fn has_sample_table(moov: &[u8]) -> bool {
    atoms(moov).filter(|atom| atom.kind == b"trak").any(|trak| {
        find_path(trak.payload, &[b"mdia", b"minf", b"stbl"])
            .and_then(|stbl| find(stbl.payload, b"stsz"))
            .and_then(|stsz| full_atom(stsz.payload, "stsz").ok())
            .and_then(|stsz| read_u32(stsz.body, 4).ok())
            .is_some_and(|count| count > 0)
    })
}

impl SampleEntry {
    fn build_event(&self, track: &Track, data: Bytes, decode_time: u64) -> Result<MediaEvent> {
        let dts = Timestamp::from_ticks(decode_time, track.timescale);
        let pts = shift(dts, self.composition_offset, track.timescale);
        track.build_event(data, dts, pts, self.is_sync)
    }
}

fn shift(dts: Timestamp, composition_offset: i64, timescale: u32) -> Timestamp {
    let offset = Timestamp::from_ticks(composition_offset.unsigned_abs(), timescale);
    if composition_offset < 0 {
        dts.saturating_sub(offset)
    } else {
        dts.saturating_add(offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        av1, loc,
        mp4::{Fmp4Muxer, isobmff::plain_box},
        sample::{AudioConfig, AudioSample, VideoConfig},
        test_support::{
            FIXTURE_AV1_IVF, FIXTURE_MP4, FIXTURE_TS, FIXTURE_VP8_IVF, FIXTURE_VP9_IVF,
            atom_offsets, audio_samples, convert_fragmented_mp4, count_events, hevc_events,
            ivf_events, video_samples,
        },
    };

    fn demux(data: &[u8], chunk: usize) -> Vec<MediaEvent> {
        let mut demuxer = Demuxer::new();
        let mut events = Vec::new();
        for part in data.chunks(chunk) {
            events.extend(demuxer.push(part).unwrap());
        }
        events
    }

    /// The progressive form of the fixture, as the atoms before its `mdat` and
    /// the `mdat` payload, with every chunk offset moved forward by `shift`.
    fn progressive_parts(shift: usize) -> (Vec<u8>, Vec<u8>) {
        let mut head = convert_fragmented_mp4(FIXTURE_MP4).unwrap();
        let mdat = atom_offsets(&head, b"mdat")[0];
        let payload = head.split_off(mdat).split_off(8);
        for co64 in atom_offsets(&head, b"co64") {
            // Entries follow the 8-byte header, version/flags and entry count.
            let size = u32::from_be_bytes(head[co64..co64 + 4].try_into().unwrap()) as usize;
            for entry in head[co64 + 16..co64 + size].as_chunks_mut::<8>().0 {
                let offset = u64::from_be_bytes(*entry) + shift as u64;
                entry.copy_from_slice(&offset.to_be_bytes());
            }
        }
        (head, payload)
    }

    #[test]
    fn skips_the_mdat_bytes_no_sample_uses_however_the_input_is_split() {
        // Arrange: each case is a file and an offset in the middle of its unused bytes
        const UNUSED: [u8; 32] = [0; 32];
        const MDAT_HEADER: usize = 8;
        const MIDDLE: usize = UNUSED.len() / 2;
        let (head, payload) = progressive_parts(0);
        let mdat = plain_box(b"mdat", &payload);
        let plain = [&head[..], &mdat].concat();
        let (gap_head, _) = progressive_parts(UNUSED.len());
        let (second_head, _) = progressive_parts(MDAT_HEADER + UNUSED.len());
        let cases = [
            (
                "before the first sample",
                [
                    &gap_head[..],
                    &plain_box(b"mdat", &[&UNUSED[..], &payload].concat()),
                ]
                .concat(),
                head.len() + MDAT_HEADER + MIDDLE,
            ),
            (
                "after the last sample",
                [
                    &head[..],
                    &plain_box(b"mdat", &[&payload[..], &UNUSED].concat()),
                ]
                .concat(),
                head.len() + MDAT_HEADER + payload.len() + MIDDLE,
            ),
            (
                "a whole mdat",
                [&second_head[..], &plain_box(b"mdat", &UNUSED), &mdat].concat(),
                head.len() + MDAT_HEADER + MIDDLE,
            ),
        ];
        let (done_sender, done_receiver) = std::sync::mpsc::channel();

        // Act: on a thread, since a demuxer that stops advancing never returns
        std::thread::spawn(move || {
            let mut results = vec![("plain", plain.len(), demux(&plain, plain.len()))];
            for (name, file, middle) in cases {
                for cut in [file.len(), middle] {
                    let mut demuxer = Demuxer::new();
                    let mut events = demuxer.push(&file[..cut]).unwrap();
                    events.extend(demuxer.push(&file[cut..]).unwrap());
                    events.extend(demuxer.finish().unwrap());
                    results.push((name, cut, events));
                }
            }
            done_sender.send(results).unwrap();
        });
        let results = done_receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the demuxer failed or did not return");

        // Assert
        let expected = &results[0].2;
        assert_eq!(video_samples(expected).len(), 9);
        assert_eq!(audio_samples(expected).len(), 30);
        for (name, cut, events) in &results[1..] {
            assert_eq!(events, expected, "{name}, split at {cut}");
        }
    }

    #[test]
    fn a_sample_before_its_mdat_fails_the_push_that_reads_it() {
        // Arrange: an atom inserted before the mdat leaves the chunk offsets pointing before it
        let (head, payload) = progressive_parts(0);
        let mut demuxer = Demuxer::new();
        demuxer.push(&head).unwrap();

        // Act
        let result =
            demuxer.push(&[plain_box(b"free", &[0; 8]), plain_box(b"mdat", &payload)].concat());

        // Assert
        let error = result.expect_err("the push fails at once").to_string();
        assert!(error.contains("precedes mdat"), "{error}");
    }

    #[test]
    fn demuxes_fragments_of_a_movie_without_mvex() {
        // Arrange
        let mut file = FIXTURE_MP4.to_vec();
        let mvex = atom_offsets(&file, b"mvex")[0];
        file[mvex + 4..mvex + 8].copy_from_slice(b"free");

        // Act
        let events = demux(&file, file.len());

        // Assert
        assert_eq!(video_samples(&events).len(), 9);
        assert_eq!(audio_samples(&events).len(), 30);
    }

    #[test]
    fn demuxes_an_ffmpeg_written_fragmented_file() {
        // Arrange / Act
        let events = demux(FIXTURE_MP4, 997);

        // Assert
        assert_eq!(
            events[0],
            MediaEvent::Streams(StreamSet {
                has_video: true,
                has_audio: true
            })
        );
        assert_eq!(
            count_events(&events, |event| matches!(event, MediaEvent::VideoConfig(_))),
            1
        );
        assert_eq!(
            count_events(&events, |event| matches!(event, MediaEvent::AudioConfig(_))),
            1
        );
        let video = video_samples(&events);
        assert_eq!(video.len(), 9);
        assert_eq!(video.iter().filter(|sample| sample.is_keyframe).count(), 2);
        assert_eq!(audio_samples(&events).len(), 30);
        assert!(
            video
                .iter()
                .all(|sample| sample.data.starts_with(&[0, 0, 0, 1]))
        );
        assert!(video.windows(2).all(|pair| pair[0].dts < pair[1].dts));
    }

    #[test]
    fn reports_the_configuration_the_file_declares() {
        // Arrange
        let mut transport = crate::mpegts::Demuxer::new();
        let mut source = transport.push(FIXTURE_TS).unwrap();
        source.extend(transport.finish().unwrap());

        // Act
        let events = demux(FIXTURE_MP4, FIXTURE_MP4.len());

        // Assert
        let expected = source
            .iter()
            .find(|event| matches!(event, MediaEvent::VideoConfig(_)));
        let actual = events
            .iter()
            .find(|event| matches!(event, MediaEvent::VideoConfig(_)));
        assert_eq!(actual, expected);
    }

    #[test]
    fn round_trips_the_samples_the_muxer_wrote() {
        // Arrange
        let expected = demux(FIXTURE_MP4, FIXTURE_MP4.len());
        let mut muxer = Fmp4Muxer::new();
        let mut stream = BytesMut::new();
        for event in &expected {
            stream.extend_from_slice(&muxer.push(event).unwrap());
        }
        stream.extend_from_slice(&muxer.finish().unwrap());

        // Act
        let actual = demux(&stream, stream.len());

        // Assert
        let (expected_video, actual_video) = (video_samples(&expected), video_samples(&actual));
        assert_eq!(actual_video.len(), expected_video.len());
        for (index, (left, right)) in actual_video.iter().zip(&expected_video).enumerate() {
            assert_eq!(
                (index, left.is_keyframe, left.data.len()),
                (index, right.is_keyframe, right.data.len())
            );
            assert_eq!(left.data, right.data, "sample {index}");
            assert!(left.pts.micros().abs_diff(right.pts.micros()) <= 12);
            assert!(left.dts.micros().abs_diff(right.dts.micros()) <= 12);
        }
        assert_eq!(audio_samples(&actual).len(), audio_samples(&expected).len());
    }

    #[test]
    fn round_trips_vp8_vp9_av1_and_h265_video_the_muxer_wrote() {
        let cases = [
            (
                loc::VideoCodec::Vp8,
                ivf_events(loc::VideoCodec::Vp8, FIXTURE_VP8_IVF),
            ),
            (
                loc::VideoCodec::Vp9,
                ivf_events(loc::VideoCodec::Vp9, FIXTURE_VP9_IVF),
            ),
            (
                loc::VideoCodec::Av1,
                ivf_events(loc::VideoCodec::Av1, FIXTURE_AV1_IVF),
            ),
            (loc::VideoCodec::H265, hevc_events()),
        ];
        for (codec, source) in cases {
            // Arrange
            let mut muxer = Fmp4Muxer::new();
            let mut stream = BytesMut::new();
            for event in &source {
                stream.extend_from_slice(&muxer.push(event).unwrap());
            }
            stream.extend_from_slice(&muxer.finish().unwrap());

            // Act
            let events = demux(&stream, stream.len());

            // Assert: the muxer drops AV1 temporal delimiters and its 90 kHz timescale loses at most one tick (≤ 12 µs)
            let config = |events: &[MediaEvent]| {
                events.iter().find_map(|event| match event {
                    MediaEvent::VideoConfig(config) => Some(config.clone()),
                    _ => None,
                })
            };
            let expected_config = config(&source).unwrap();
            assert_eq!(config(&events), Some(expected_config.clone()));
            let (expected, actual) = (video_samples(&source), video_samples(&events));
            assert_eq!(actual.len(), expected.len(), "{codec:?}");
            for (left, right) in actual.iter().zip(&expected) {
                let expected_data = match expected_config {
                    VideoConfig::Av1(_) => av1::without_temporal_delimiters(&right.data).unwrap(),
                    _ => right.data.clone(),
                };
                assert_eq!(left.data, expected_data, "{codec:?}");
                assert_eq!(left.is_keyframe, right.is_keyframe, "{codec:?}");
                assert!(left.pts.micros().abs_diff(right.pts.micros()) <= 12);
            }
        }
    }

    #[test]
    fn round_trips_opus_alaw_and_mp3_audio_the_muxer_wrote() {
        // Arrange: (config, frame, frame ms): Opus TOC 0xFC and 160 A-law bytes at
        // 8 kHz are 20 ms; 1152 MP3 samples at 48 kHz are 24 ms
        let cases = [
            (
                AudioConfig::Opus {
                    sample_rate: 48_000,
                    channels: 2,
                },
                Bytes::from_static(&[0xFC, 0x01, 0x02, 0x03]),
                20,
            ),
            (
                AudioConfig::Pcma {
                    sample_rate: 8_000,
                    channels: 1,
                },
                Bytes::from(vec![0xD5; 160]),
                20,
            ),
            (
                AudioConfig::Mp3 {
                    sample_rate: 48_000,
                    channels: 2,
                },
                Bytes::from_static(&[0xFF, 0xFB, 0x94, 0x64, 0x00, 0x00]),
                24,
            ),
        ];
        for (config, frame, frame_millis) in cases {
            let mut muxer = Fmp4Muxer::new();
            let mut stream = BytesMut::new();
            muxer
                .push(&MediaEvent::Streams(StreamSet {
                    has_video: false,
                    has_audio: true,
                }))
                .unwrap();
            muxer
                .push(&MediaEvent::AudioConfig(config.clone()))
                .unwrap();
            for index in 0..3 {
                let sample = AudioSample {
                    data: frame.clone(),
                    pts: Timestamp::from_millis(frame_millis * index),
                    audio_level: None,
                };
                stream.extend_from_slice(&muxer.push(&MediaEvent::Audio(sample)).unwrap());
            }

            // Act
            let events = demux(&stream, stream.len());

            // Assert
            assert_eq!(events[1], MediaEvent::AudioConfig(config.clone()));
            let samples = audio_samples(&events);
            assert_eq!(samples.len(), 3, "{config:?}");
            for (index, sample) in samples.iter().enumerate() {
                assert_eq!(sample.data, frame);
                assert_eq!(
                    sample.pts,
                    Timestamp::from_millis(frame_millis * index as u64)
                );
            }
        }
    }

    #[test]
    fn rejects_incomplete_input_on_finish() {
        // Arrange
        let mut demuxer = Demuxer::new();

        // Act
        demuxer.push(&FIXTURE_MP4[..FIXTURE_MP4.len() - 1]).unwrap();

        // Assert
        assert!(demuxer.finish().is_err());
    }

    #[test]
    fn refuses_a_top_level_atom_with_a_size_below_its_header() {
        for size in [0u32, 1, 7] {
            // Arrange
            let mut demuxer = Demuxer::new();

            // Act
            let result = demuxer.push(&[&size.to_be_bytes()[..], b"mdat"].concat());

            // Assert
            let error = result
                .expect_err("invalid atom size is rejected on push")
                .to_string();
            assert!(error.contains("mdat"), "size {size}: {error}");
            assert!(error.contains(&size.to_string()), "size {size}: {error}");
        }
    }

    #[test]
    fn rejects_an_unknown_file_sample_table_beyond_the_limit() {
        // Arrange: the fixture's video stsz claims more uniform samples than the limit
        let file = crate::test_support::FIXTURE_PROGRESSIVE_MP4;
        let mut offset = 0;
        let mut moov = None;
        while let Ok(Some((size, kind))) = crate::mp4::atom::peek(&file[offset..]) {
            if kind == b"moov" {
                moov = Some(file[offset..offset + size].to_vec());
                break;
            }
            offset += size;
        }
        let mut moov = moov.unwrap();
        let stsz = crate::test_support::atom_offsets(&moov, b"stsz")[0];
        let stts = crate::test_support::atom_offsets(&moov, b"stts")[0];
        let count = (UNKNOWN_FILE_SAMPLE_LIMIT + 1) as u32;
        moov[stsz + 12..stsz + 16].copy_from_slice(&1u32.to_be_bytes());
        moov[stsz + 16..stsz + 20].copy_from_slice(&count.to_be_bytes());
        moov[stts + 12..stts + 16].copy_from_slice(&1u32.to_be_bytes());
        moov[stts + 16..stts + 20].copy_from_slice(&count.to_be_bytes());
        moov[stts + 20..stts + 24].copy_from_slice(&1u32.to_be_bytes());
        let mut demuxer = Demuxer::new();

        // Act
        let error = demuxer.push(&moov).unwrap_err().to_string();

        // Assert
        assert!(error.contains("sample limit"), "{error}");
    }

    #[test]
    fn returns_parsed_events_before_an_invalid_atom_and_fails_on_the_next_call() {
        // Arrange
        let mut data = FIXTURE_MP4.to_vec();
        data.extend_from_slice(&[0; 8]);
        let mut after_push = Demuxer::new();
        let mut after_finish = Demuxer::new();

        // Act
        let events = after_push.push(&data).unwrap();
        let push_error = after_push.push(&[]).unwrap_err().to_string();
        let finish_events = after_finish.push(&data).unwrap();
        let finish_error = after_finish.finish().unwrap_err().to_string();

        // Assert
        assert_eq!(video_samples(&events).len(), 9);
        assert_eq!(finish_events, events);
        assert_eq!(push_error, r"atom \x00\x00\x00\x00 has invalid size 0");
        assert!(finish_error.contains("invalid size 0"), "{finish_error}");
    }

    mod properties {
        use proptest::{collection::vec, prelude::*, sample::Index};

        use super::Demuxer;
        use crate::test_support::{
            FIXTURE_MP4, atom_offsets, atom_words, boundary_u32, cuts, overwrite_words,
            push_in_chunks,
        };

        fn fragment_words() -> Vec<usize> {
            let sizes = [b"moof", b"traf", b"mdat"]
                .into_iter()
                .flat_map(|kind| atom_offsets(FIXTURE_MP4, kind));
            let fields = [b"tfhd", b"tfdt", b"trun"]
                .into_iter()
                .flat_map(|kind| atom_offsets(FIXTURE_MP4, kind))
                .flat_map(|offset| atom_words(FIXTURE_MP4, offset));
            sizes.chain(fields).collect()
        }

        fn demux(cuts: &[proptest::sample::Index]) -> Vec<crate::MediaEvent> {
            let mut demuxer = Demuxer::new();
            let mut events =
                push_in_chunks(FIXTURE_MP4, cuts, |chunk| demuxer.push(chunk)).unwrap();
            events.extend(demuxer.finish().unwrap());
            events
        }

        fn outcome(file: &[u8], cuts: &[Index]) -> (Vec<crate::MediaEvent>, Option<String>) {
            let mut demuxer = Demuxer::new();
            let mut events = Vec::new();
            let error = push_in_chunks(file, cuts, |chunk| {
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

        fn atom_size() -> impl Strategy<Value = u32> {
            prop_oneof![Just(0), Just(1), Just(7), Just(8), Just(9), boundary_u32(),]
        }

        /// The size word of each atom the demuxer parses.
        fn atom_size_words() -> Vec<usize> {
            [
                b"ftyp", b"moov", b"moof", b"traf", b"mdat", b"tfhd", b"tfdt", b"trun",
            ]
            .into_iter()
            .flat_map(|kind| atom_offsets(FIXTURE_MP4, kind))
            .collect()
        }

        proptest! {
            #[test]
            fn the_events_do_not_depend_on_how_the_input_is_chunked(cuts in cuts()) {
                // Arrange
                let whole = demux(&[]);

                // Act
                let chunked = demux(&cuts);

                // Assert
                prop_assert_eq!(chunked, whole);
            }

            #[test]
            fn the_outcome_does_not_depend_on_how_the_input_is_chunked(
                writes in vec((any::<Index>(), atom_size()), 1..4),
                cuts in cuts(),
            ) {
                // Arrange
                let file = overwrite_words(FIXTURE_MP4, &atom_size_words(), &writes);

                // Act
                let whole = outcome(&file, &[]);
                let chunked = outcome(&file, &cuts);

                // Assert
                prop_assert_eq!(chunked, whole);
            }

            #[test]
            fn a_malformed_fragment_is_an_error_not_a_panic(
                writes in vec((any::<Index>(), boundary_u32()), 1..4),
            ) {
                // Arrange
                let file = overwrite_words(FIXTURE_MP4, &fragment_words(), &writes);
                let mut demuxer = Demuxer::new();

                // Act / Assert
                let _ = demuxer.push(&file).and_then(|_| demuxer.finish());
            }
        }
    }
}

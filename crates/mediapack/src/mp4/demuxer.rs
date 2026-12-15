use std::collections::BTreeMap;

use anyhow::{Context, Result, anyhow, ensure};
use bytes::{Bytes, BytesMut};

use crate::{
    mp4::{
        atom::{
            HEADER_LENGTH as ATOM_HEADER_LENGTH, atoms, find_full_atom, full_atom, peek, read_u32,
            read_u64,
        },
        track::{Media, Track, annexb_access_unit, read_track},
    },
    sample::{AudioSample, MediaEvent, StreamSet, Timestamp, VideoConfig, VideoSample},
};

const TFHD_BASE_DATA_OFFSET: u32 = 0x01;
const TFHD_SAMPLE_DESCRIPTION_INDEX: u32 = 0x02;
const TFHD_DEFAULT_SAMPLE_DURATION: u32 = 0x08;
const TFHD_DEFAULT_SAMPLE_SIZE: u32 = 0x10;
const TFHD_DEFAULT_SAMPLE_FLAGS: u32 = 0x20;
const TRUN_DATA_OFFSET: u32 = 0x0001;
const TRUN_FIRST_SAMPLE_FLAGS: u32 = 0x0004;
const TRUN_SAMPLE_DURATION: u32 = 0x0100;
const TRUN_SAMPLE_SIZE: u32 = 0x0200;
const TRUN_SAMPLE_FLAGS: u32 = 0x0400;
const TRUN_COMPOSITION_OFFSET: u32 = 0x0800;
const SAMPLE_IS_NON_SYNC: u32 = 0x0001_0000;

#[derive(Default)]
pub struct Demuxer {
    buffer: BytesMut,
    tracks: BTreeMap<u32, Track>,
    pending_moof: Option<Bytes>,
}

/// trun states the offset of its samples from the start of the enclosing moof,
/// so the fragment remembers how far the moof reached into the stream.
struct Fragment {
    runs: Vec<Run>,
    media_data_offset: usize,
}

struct Run {
    track_id: u32,
    data_offset: usize,
    decode_time: u64,
    samples: Vec<SampleEntry>,
}

struct SampleEntry {
    size: usize,
    duration: u64,
    composition_offset: i64,
    is_sync: bool,
}

impl Demuxer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the events of the atoms completed by `data`. When a later atom
    /// is invalid after events were parsed in the same call, returns those
    /// events and leaves that atom buffered, so the next `push` or `finish`
    /// fails; when no event was parsed, fails at once.
    pub fn push(&mut self, data: &[u8]) -> Result<Vec<MediaEvent>> {
        self.buffer.extend_from_slice(data);
        let mut events = Vec::new();
        loop {
            let (size, kind) = match peek(&self.buffer) {
                Ok(Some((size, kind))) => (size, kind.to_vec()),
                Ok(None) => break,
                Err(_) if !events.is_empty() => break,
                Err(error) => return Err(error),
            };
            if self.buffer.len() < size {
                break;
            }
            let atom = self.buffer.split_to(size).freeze();
            let payload = atom.slice(ATOM_HEADER_LENGTH..);
            let result = match kind.as_slice() {
                b"moov" => self.read_movie(&payload),
                b"moof" => {
                    if self.pending_moof.is_some() {
                        Err(anyhow!("fragment has no mdat before next moof"))
                    } else {
                        self.pending_moof = Some(atom.clone());
                        Ok(Vec::new())
                    }
                }
                b"mdat" => self.read_media_data(&payload),
                _ => Ok(Vec::new()),
            };
            match result {
                Ok(parsed) => events.extend(parsed),
                Err(error) if events.is_empty() => return Err(error),
                Err(_) => {
                    let mut buffer = BytesMut::with_capacity(atom.len() + self.buffer.len());
                    buffer.extend_from_slice(&atom);
                    buffer.extend_from_slice(&self.buffer);
                    self.buffer = buffer;
                    break;
                }
            }
        }
        Ok(events)
    }

    pub fn finish(&mut self) -> Result<Vec<MediaEvent>> {
        let events = self.push(&[])?;
        ensure!(self.buffer.is_empty(), "truncated MP4 atom at end of input");
        ensure!(
            self.pending_moof.is_none(),
            "fragment has no mdat at end of input"
        );
        Ok(events)
    }

    fn read_movie(&mut self, payload: &[u8]) -> Result<Vec<MediaEvent>> {
        for trak in atoms(payload).filter(|atom| atom.kind == b"trak") {
            if let Some((track_id, track)) = read_track(&trak)? {
                self.tracks.insert(track_id, track);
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
        let Some(moof) = self.pending_moof.as_ref() else {
            return Ok(Vec::new());
        };
        let fragment = read_fragment(&moof[ATOM_HEADER_LENGTH..], moof.len(), payload.len())?;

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
                    .checked_add(sample.size)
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
        self.pending_moof = None;
        Ok(events)
    }
}

impl SampleEntry {
    fn build_event(&self, track: &Track, data: Bytes, decode_time: u64) -> Result<MediaEvent> {
        let dts = Timestamp::from_ticks(decode_time, track.timescale);
        let pts = shift(dts, self.composition_offset, track.timescale);
        Ok(match &track.media {
            Media::Video(config) => MediaEvent::Video(VideoSample {
                data: match config {
                    VideoConfig::Avc(record) => annexb_access_unit(record, &data, self.is_sync)?,
                    VideoConfig::Hevc(record) => annexb_access_unit(record, &data, self.is_sync)?,
                    VideoConfig::Vp8(_) | VideoConfig::Vp9(_) | VideoConfig::Av1(_) => data,
                },
                is_keyframe: self.is_sync,
                pts,
                dts,
            }),
            Media::Audio(_) => MediaEvent::Audio(AudioSample {
                data,
                pts,
                audio_level: None,
            }),
        })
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

fn read_fragment(payload: &[u8], moof_size: usize, media_data_length: usize) -> Result<Fragment> {
    // Every sample of a supported codec holds at least one byte, so the runs
    // of a fragment hold at most as many samples as its mdat has bytes.
    let mut sample_budget = media_data_length;
    let mut runs = Vec::new();
    for traf in atoms(payload).filter(|atom| atom.kind == b"traf") {
        runs.extend(read_track_fragment(traf.payload, &mut sample_budget)?);
    }
    Ok(Fragment {
        runs,
        media_data_offset: moof_size + ATOM_HEADER_LENGTH,
    })
}

fn read_track_fragment(payload: &[u8], sample_budget: &mut usize) -> Result<Vec<Run>> {
    let header = find_full_atom(payload, "tfhd")?.context("traf has no tfhd")?;
    let track_id = read_u32(header.body, 0)?;
    let mut offset = 4;
    ensure!(
        header.flags & TFHD_BASE_DATA_OFFSET == 0,
        "absolute fragment base data offsets are unsupported"
    );
    if header.flags & TFHD_SAMPLE_DESCRIPTION_INDEX != 0 {
        offset += 4;
    }
    let mut field = |flag| optional_u32(header.body, &mut offset, header.flags, flag);
    let defaults = RunDefaults {
        track_id,
        duration: field(TFHD_DEFAULT_SAMPLE_DURATION)?,
        size: field(TFHD_DEFAULT_SAMPLE_SIZE)?,
        flags: field(TFHD_DEFAULT_SAMPLE_FLAGS)?,
    };

    let mut decode_time = match find_full_atom(payload, "tfdt")? {
        Some(header) => {
            if header.is_version_one() {
                read_u64(header.body, 0)?
            } else {
                read_u32(header.body, 0)? as u64
            }
        }
        None => 0,
    };

    let mut runs = Vec::new();
    for trun in atoms(payload).filter(|atom| atom.kind == b"trun") {
        let run = read_run(trun.payload, &defaults, decode_time, sample_budget)?;
        for sample in &run.samples {
            decode_time = decode_time
                .checked_add(sample.duration)
                .context("decode time overflow")?;
        }
        runs.push(run);
    }
    Ok(runs)
}

struct RunDefaults {
    track_id: u32,
    duration: Option<u32>,
    size: Option<u32>,
    flags: Option<u32>,
}

fn read_run(
    payload: &[u8],
    defaults: &RunDefaults,
    decode_time: u64,
    sample_budget: &mut usize,
) -> Result<Run> {
    let header = full_atom(payload, "trun")?;
    let sample_count = read_u32(header.body, 0)? as usize;
    *sample_budget = sample_budget
        .checked_sub(sample_count)
        .context("trun lists more samples than its mdat has bytes")?;
    let mut offset = 4;
    let mut field = |flag| optional_u32(header.body, &mut offset, header.flags, flag);
    let data_offset = field(TRUN_DATA_OFFSET)?;
    let first_sample_flags = field(TRUN_FIRST_SAMPLE_FLAGS)?;

    let mut samples = Vec::new();
    for index in 0..sample_count {
        let duration = field(TRUN_SAMPLE_DURATION)?
            .or(defaults.duration)
            .unwrap_or(0);
        let size = field(TRUN_SAMPLE_SIZE)?
            .or(defaults.size)
            .context("trun states no sample size")?;
        let flags = field(TRUN_SAMPLE_FLAGS)?
            .or_else(|| (index == 0).then_some(first_sample_flags).flatten())
            .or(defaults.flags)
            .unwrap_or(0);
        let composition_offset = field(TRUN_COMPOSITION_OFFSET)?.map_or(0, |value| {
            if header.is_version_one() {
                value as i32 as i64
            } else {
                value as i64
            }
        });
        samples.push(SampleEntry {
            size: size as usize,
            duration: duration as u64,
            composition_offset,
            is_sync: flags & SAMPLE_IS_NON_SYNC == 0,
        });
    }

    Ok(Run {
        track_id: defaults.track_id,
        data_offset: usize::try_from(data_offset.context("trun has no data offset")? as i32)
            .context("negative trun data offsets are unsupported")?,
        decode_time,
        samples,
    })
}

fn optional_u32(body: &[u8], offset: &mut usize, flags: u32, wanted: u32) -> Result<Option<u32>> {
    if flags & wanted == 0 {
        return Ok(None);
    }
    let value = read_u32(body, *offset)?;
    *offset += 4;
    Ok(Some(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        av1, loc,
        mp4::Fmp4Muxer,
        sample::AudioConfig,
        test_support::{
            FIXTURE_AV1_IVF, FIXTURE_MP4, FIXTURE_TS, FIXTURE_VP8_IVF, FIXTURE_VP9_IVF,
            audio_samples, count_events, hevc_events, ivf_events, video_samples,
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
        assert!(push_error.contains("invalid size 0"), "{push_error}");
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

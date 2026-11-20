use anyhow::Result;
use bytes::Bytes;

use crate::{
    av1::{self, Av1Config},
    h264::{AvcDecoderConfigurationRecord, avcc::avcc_to_annexb},
    hevc::HevcDecoderConfigurationRecord,
    htj2k::{self, Htj2kConfig},
    loc::object::LocObject,
    parameter_sets::{NalDecoderConfig, ParameterSetTracker},
    sample::{
        AudioConfig, AudioSample, MediaEvent, StreamSet, Timestamp, VideoConfig, VideoSample,
    },
    vp8::{self, Vp8Config},
    vp9::{self, Vp9Config},
};

const DEFAULT_NAL_LENGTH_SIZE: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    H265,
    Vp8,
    Vp9,
    Av1,
    Htj2k,
}

impl From<&VideoConfig> for VideoCodec {
    fn from(config: &VideoConfig) -> Self {
        match config {
            VideoConfig::Avc(_) => Self::H264,
            VideoConfig::Hevc(_) => Self::H265,
            VideoConfig::Vp8(_) => Self::Vp8,
            VideoConfig::Vp9(_) => Self::Vp9,
            VideoConfig::Av1(_) => Self::Av1,
            VideoConfig::Htj2k(_) => Self::Htj2k,
        }
    }
}

impl VideoCodec {
    /// Reads a WebCodecs codec string, the form a catalog's `codec` takes;
    /// `None` for any other codec.
    pub fn from_codec_string(codec: &str) -> Option<Self> {
        let family = codec.split('.').next().unwrap_or_default();
        match family {
            "avc1" | "avc3" => Some(Self::H264),
            "hvc1" | "hev1" => Some(Self::H265),
            "vp8" => Some(Self::Vp8),
            "vp09" => Some(Self::Vp9),
            "av01" => Some(Self::Av1),
            htj2k::CODEC_STRING => Some(Self::Htj2k),
            _ => None,
        }
    }
}

/// A LOC track carries one codec, and its kind, codec and audio configuration
/// come from the catalog, so the caller states them.
pub struct Demuxer {
    track: Track,
    capture_origin: Option<Timestamp>,
    last_pts: Timestamp,
    announced: bool,
}

/// The VP8, VP9, AV1 and HTJ2K variants hold the configuration last reported.
enum Track {
    H264(NalTrack<AvcDecoderConfigurationRecord>),
    H265(NalTrack<HevcDecoderConfigurationRecord>),
    Vp8(Option<Vp8Config>),
    Vp9(Option<Vp9Config>),
    Av1(Option<Av1Config>),
    Htj2k(Option<Htj2kConfig>),
    Audio(AudioConfig),
}

impl Demuxer {
    pub fn video(codec: VideoCodec) -> Self {
        Self::new(match codec {
            VideoCodec::H264 => Track::H264(NalTrack::default()),
            VideoCodec::H265 => Track::H265(NalTrack::default()),
            VideoCodec::Vp8 => Track::Vp8(None),
            VideoCodec::Vp9 => Track::Vp9(None),
            VideoCodec::Av1 => Track::Av1(None),
            VideoCodec::Htj2k => Track::Htj2k(None),
        })
    }

    pub fn audio(config: AudioConfig) -> Self {
        Self::new(Track::Audio(config))
    }

    fn new(track: Track) -> Self {
        Self {
            track,
            capture_origin: None,
            last_pts: Timestamp::ZERO,
            announced: false,
        }
    }

    /// Measures presentation time from `capture_origin` instead of the first
    /// Timestamp seen on this track, so the demuxers of the tracks of
    /// one broadcast share one origin and their samples stay aligned.
    pub fn with_capture_origin(mut self, capture_origin: Timestamp) -> Self {
        self.capture_origin = Some(capture_origin);
        self
    }

    pub fn push(&mut self, object: &LocObject) -> Result<Vec<MediaEvent>> {
        let mut events = Vec::new();
        if !self.announced {
            self.announced = true;
            let has_audio = matches!(self.track, Track::Audio(_));
            events.push(MediaEvent::Streams(StreamSet {
                has_video: !has_audio,
                has_audio,
            }));
            if let Track::Audio(config) = &self.track {
                events.push(MediaEvent::AudioConfig(config.clone()));
            }
        }

        let pts = self.presentation_timestamp(object);
        let payload = &object.payload;
        let (data, is_keyframe) = match &mut self.track {
            Track::H264(track) => match track.read(object, &mut events)? {
                Some(unit) => unit,
                None => return Ok(events),
            },
            Track::H265(track) => match track.read(object, &mut events)? {
                Some(unit) => unit,
                None => return Ok(events),
            },
            Track::Vp8(current) => {
                let frame = vp8::parse_frame(payload)?;
                events.extend(config_change(current, frame.config, VideoConfig::Vp8));
                (payload.clone(), frame.is_keyframe)
            }
            Track::Vp9(current) => {
                let frame = vp9::parse_frame(payload)?;
                events.extend(config_change(current, frame.config, VideoConfig::Vp9));
                (payload.clone(), frame.is_keyframe)
            }
            Track::Av1(current) => {
                let unit = av1::parse_temporal_unit(payload, current.as_ref())?;
                events.extend(config_change(current, unit.config, VideoConfig::Av1));
                (payload.clone(), unit.is_keyframe)
            }
            Track::Htj2k(current) => {
                let config = Htj2kConfig::from_codestream(payload)?;
                events.extend(config_change(current, Some(config), VideoConfig::Htj2k));
                (payload.clone(), true)
            }
            Track::Audio(_) => {
                events.push(MediaEvent::Audio(AudioSample {
                    data: payload.clone(),
                    pts,
                    audio_level: object.audio_level(),
                }));
                return Ok(events);
            }
        };
        events.push(MediaEvent::Video(VideoSample {
            data,
            is_keyframe,
            pts,
            dts: pts,
        }));
        Ok(events)
    }

    fn presentation_timestamp(&mut self, object: &LocObject) -> Timestamp {
        let Some(capture) = object.timestamp() else {
            return self.last_pts;
        };
        let origin = *self.capture_origin.get_or_insert(capture);
        self.last_pts = capture.saturating_sub(origin);
        self.last_pts
    }
}

/// Keeps `parsed` as the track's configuration and reports it when it differs
/// from the one reported before.
fn config_change<T: Clone + PartialEq>(
    current: &mut Option<T>,
    parsed: Option<T>,
    to_video_config: fn(T) -> VideoConfig,
) -> Option<MediaEvent> {
    let parsed = parsed.filter(|parsed| current.as_ref() != Some(parsed))?;
    *current = Some(parsed.clone());
    Some(MediaEvent::VideoConfig(to_video_config(parsed)))
}

struct NalTrack<C> {
    parameter_sets: ParameterSetTracker<C>,
    /// The NAL length size of the last Video Config; `Some` once the track has
    /// carried one.
    nal_length_size: Option<usize>,
}

impl<C: NalDecoderConfig> Default for NalTrack<C> {
    fn default() -> Self {
        Self {
            parameter_sets: ParameterSetTracker::new(),
            nal_length_size: None,
        }
    }
}

impl<C: NalDecoderConfig> NalTrack<C> {
    /// The access unit in Annex-B form and whether it is a keyframe, after
    /// pushing a `VideoConfig` event to `events` when its parameter sets
    /// changed; `None` for an object without a slice, whose parameter sets
    /// are kept for the next one.
    fn read(
        &mut self,
        object: &LocObject,
        events: &mut Vec<MediaEvent>,
    ) -> Result<Option<(Bytes, bool)>> {
        let annexb = self.read_annexb(object)?;
        let Some(unit) = self.parameter_sets.track(&annexb)? else {
            return Ok(None);
        };
        if let Some(config) = unit.config_changed {
            events.push(MediaEvent::VideoConfig(config.into()));
        }
        Ok(Some((unit.data, unit.is_keyframe)))
    }

    /// draft-ietf-moq-loc-04 §2.1.3–2.1.4: a length of 1 is a 4-byte start code,
    /// and a 3-byte start code is allowed only on a track that never carried
    /// Video Config, so only such a track reads `00 00 01` as one.
    fn read_annexb(&mut self, object: &LocObject) -> Result<Bytes> {
        if let Some(config) = object
            .video_config()
            .and_then(|config| C::parse(&config).ok())
        {
            self.nal_length_size = Some(usize::from(config.nal_length_size()));
        }
        let payload = &object.payload;
        if payload.starts_with(&[0, 0, 0, 1])
            || (self.nal_length_size.is_none() && payload.starts_with(&[0, 0, 1]))
        {
            return Ok(payload.clone());
        }
        avcc_to_annexb(
            payload,
            self.nal_length_size.unwrap_or(DEFAULT_NAL_LENGTH_SIZE),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        h264::annexb::with_start_codes,
        htj2k::Htj2kSampling,
        loc::object::{AUDIO_LEVEL_ID, LocExtension, TIMESCALE_ID, TIMESTAMP_ID, VIDEO_CONFIG_ID},
        sample::AudioLevel,
        test_support::annexb_to_avcc,
        test_support::{
            FIXTURE_AV1_IVF, FIXTURE_PPS, FIXTURE_SPS, FIXTURE_VP8_IVF, FIXTURE_VP9_IVF, IDR_SLICE,
            NON_IDR_SLICE, delta_frame_annexb, fixture_record, fixture_video_config,
            hevc_delta_frame_annexb, hevc_fixture_record, hevc_keyframe_annexb, ivf_frames,
            keyframe_annexb, keyframe_sample, mono_48k, video_samples,
        },
    };

    fn video_object(pts_micros: u64, payload: Bytes) -> LocObject {
        LocObject {
            extensions: vec![LocExtension::varint(TIMESTAMP_ID, pts_micros)],
            payload,
        }
    }

    #[test]
    fn measures_presentation_time_from_a_shared_origin() {
        // Arrange
        let mut demuxer =
            Demuxer::video(VideoCodec::H264).with_capture_origin(Timestamp::from_micros(1_000_000));

        // Act
        let events = demuxer
            .push(&video_object(1_500_000, keyframe_annexb()))
            .unwrap();

        // Assert
        assert_eq!(
            video_samples(&events)[0].pts,
            Timestamp::from_micros(500_000)
        );
    }

    #[test]
    fn announces_the_track_and_reports_the_configuration_from_the_payload() {
        // Arrange
        let mut demuxer = Demuxer::video(VideoCodec::H264);

        // Act
        let events = demuxer
            .push(&video_object(1_000_000, keyframe_annexb()))
            .unwrap();

        // Assert
        assert_eq!(
            events[0],
            MediaEvent::Streams(StreamSet {
                has_video: true,
                has_audio: false
            })
        );
        assert_eq!(events[1], MediaEvent::VideoConfig(fixture_video_config()));
        assert_eq!(
            events[2],
            MediaEvent::Video(keyframe_sample(Timestamp::ZERO))
        );
    }

    #[test]
    fn holds_an_object_of_parameter_sets_alone_for_the_next_keyframe() {
        // Arrange
        let mut demuxer = Demuxer::video(VideoCodec::H264);
        let parameter_sets = with_start_codes([&FIXTURE_SPS[..], &FIXTURE_PPS]);
        let bare_keyframe = with_start_codes([&IDR_SLICE[..]]);

        // Act
        let held = demuxer
            .push(&video_object(1_000_000, parameter_sets))
            .unwrap();
        let events = demuxer
            .push(&video_object(1_000_000, bare_keyframe))
            .unwrap();

        // Assert
        assert!(video_samples(&held).is_empty());
        assert_eq!(
            events,
            [
                MediaEvent::VideoConfig(fixture_video_config()),
                MediaEvent::Video(keyframe_sample(Timestamp::ZERO))
            ]
        );
    }

    #[test]
    fn measures_timestamps_from_the_first_capture_timestamp() {
        // Arrange
        let mut demuxer = Demuxer::video(VideoCodec::H264);
        demuxer
            .push(&video_object(1_000_000, keyframe_annexb()))
            .unwrap();

        // Act
        let events = demuxer
            .push(&video_object(1_040_000, delta_frame_annexb()))
            .unwrap();

        // Assert
        assert_eq!(
            events,
            [MediaEvent::Video(VideoSample {
                data: delta_frame_annexb(),
                is_keyframe: false,
                pts: Timestamp::from_millis(40),
                dts: Timestamp::from_millis(40)
            })]
        );
    }

    #[test]
    fn measures_timestamps_in_media_time() {
        // Arrange
        let object = |timestamp, payload| LocObject {
            extensions: vec![
                LocExtension::varint(TIMESCALE_ID, 90_000),
                LocExtension::varint(TIMESTAMP_ID, timestamp),
            ],
            payload,
        };
        let mut demuxer = Demuxer::video(VideoCodec::H264);
        demuxer.push(&object(90_000, keyframe_annexb())).unwrap();

        // Act
        let events = demuxer.push(&object(93_600, delta_frame_annexb())).unwrap();

        // Assert: 3600 ticks are 40 ms
        assert_eq!(
            events,
            [MediaEvent::Video(VideoSample {
                data: delta_frame_annexb(),
                is_keyframe: false,
                pts: Timestamp::from_millis(40),
                dts: Timestamp::from_millis(40)
            })]
        );
    }

    #[test]
    fn converts_a_length_prefixed_payload_using_the_video_config_extension() {
        // Arrange
        let mut config = fixture_record();
        config.nal_length_size = 2;
        let mut demuxer = Demuxer::video(VideoCodec::H264);
        let object = LocObject {
            extensions: vec![
                LocExtension::varint(TIMESTAMP_ID, 0),
                LocExtension::bytes(VIDEO_CONFIG_ID, config.to_bytes()),
            ],
            payload: annexb_to_avcc(&keyframe_annexb(), 2),
        };

        // Act
        let events = demuxer.push(&object).unwrap();

        // Assert
        assert_eq!(
            events.last(),
            Some(&MediaEvent::Video(keyframe_sample(Timestamp::ZERO)))
        );
    }

    #[test]
    fn reads_a_length_of_256_as_a_length_on_a_track_with_video_config() {
        // Arrange
        let mut demuxer = Demuxer::video(VideoCodec::H264);
        demuxer
            .push(&LocObject {
                extensions: vec![
                    LocExtension::varint(TIMESTAMP_ID, 0),
                    LocExtension::bytes(VIDEO_CONFIG_ID, fixture_record().to_bytes()),
                ],
                payload: annexb_to_avcc(&keyframe_annexb(), 4),
            })
            .unwrap();
        let mut slice = NON_IDR_SLICE.to_vec();
        slice.resize(256, 0xAA);
        let delta = with_start_codes([&slice[..]]);

        // Act: the 4-byte length 0x00000100 begins like a 3-byte start code
        let events = demuxer
            .push(&video_object(40_000, annexb_to_avcc(&delta, 4)))
            .unwrap();

        // Assert
        assert_eq!(
            events.last(),
            Some(&MediaEvent::Video(VideoSample {
                data: delta,
                is_keyframe: false,
                pts: Timestamp::from_millis(40),
                dts: Timestamp::from_millis(40)
            }))
        );
    }

    #[test]
    fn reads_a_three_byte_start_code_on_a_track_without_video_config() {
        // Arrange
        let mut demuxer = Demuxer::video(VideoCodec::H264);
        let mut payload = vec![0, 0, 1];
        payload.extend_from_slice(&keyframe_annexb()[4..]);

        // Act
        let events = demuxer
            .push(&video_object(0, Bytes::from(payload)))
            .unwrap();

        // Assert
        assert_eq!(
            events.last(),
            Some(&MediaEvent::Video(keyframe_sample(Timestamp::ZERO)))
        );
    }

    #[test]
    fn keeps_the_previous_timestamp_when_an_object_carries_none() {
        // Arrange
        let mut demuxer = Demuxer::video(VideoCodec::H264);
        demuxer
            .push(&video_object(5_000_000, keyframe_annexb()))
            .unwrap();

        // Act
        let events = demuxer
            .push(&LocObject {
                extensions: Vec::new(),
                payload: delta_frame_annexb(),
            })
            .unwrap();

        // Assert
        let MediaEvent::Video(sample) = &events[0] else {
            panic!("expected a video sample, got {:?}", events[0]);
        };
        assert_eq!(sample.pts, Timestamp::ZERO);
    }

    #[test]
    fn round_trips_the_samples_a_transport_stream_carries() {
        // Arrange
        let mut source = crate::mpegts::Demuxer::new();
        let mut events = source.push(crate::test_support::FIXTURE_TS).unwrap();
        events.extend(source.finish().unwrap());
        let expected = crate::test_support::video_samples(&events);
        let muxer = crate::loc::Muxer::new(Timestamp::from_micros(1_700_000_000_000_000));
        let mut demuxer = Demuxer::video(VideoCodec::H264);

        // Act
        let mut decoded = Vec::new();
        for event in &events {
            let Some(object) = muxer.push(event) else {
                continue;
            };
            if matches!(event, MediaEvent::Video(_)) {
                decoded.extend(demuxer.push(&object).unwrap());
            }
        }

        // Assert
        let actual = crate::test_support::video_samples(&decoded);
        assert_eq!(actual.len(), expected.len());
        assert!(
            actual
                .iter()
                .zip(&expected)
                .all(|(left, right)| left.data == right.data
                    && left.is_keyframe == right.is_keyframe)
        );
        let first_pts = expected[0].pts;
        assert!(
            actual
                .iter()
                .zip(&expected)
                .all(|(left, right)| left.pts == right.pts.saturating_sub(first_pts))
        );
    }

    #[test]
    fn reports_the_configuration_of_each_codec_once_and_passes_its_frames_through() {
        for (codec, fixture) in [
            (VideoCodec::Vp8, FIXTURE_VP8_IVF),
            (VideoCodec::Vp9, FIXTURE_VP9_IVF),
            (VideoCodec::Av1, FIXTURE_AV1_IVF),
        ] {
            // Arrange: a keyframe, an inter frame, then the keyframe again
            let frames = ivf_frames(fixture);
            let payloads = [frames[0].clone(), frames[1].clone(), frames[0].clone()];
            let mut demuxer = Demuxer::video(codec);

            // Act
            let mut events = Vec::new();
            for (index, payload) in payloads.iter().enumerate() {
                events.extend(
                    demuxer
                        .push(&video_object(index as u64 * 40_000, payload.clone()))
                        .unwrap(),
                );
            }

            // Assert
            let configs: Vec<&VideoConfig> = events
                .iter()
                .filter_map(|event| match event {
                    MediaEvent::VideoConfig(config) => Some(config),
                    _ => None,
                })
                .collect();
            assert_eq!(configs.len(), 1, "{codec:?}");
            let samples = video_samples(&events);
            assert!(
                samples.iter().map(|sample| &sample.data).eq(&payloads),
                "{codec:?}"
            );
            assert_eq!(
                samples
                    .iter()
                    .map(|sample| sample.is_keyframe)
                    .collect::<Vec<_>>(),
                [true, false, true],
                "{codec:?}"
            );
        }
    }

    #[test]
    fn reads_the_codec_from_a_webcodecs_codec_string() {
        // Act / Assert
        assert_eq!(
            VideoCodec::from_codec_string("avc1.640028"),
            Some(VideoCodec::H264)
        );
        assert_eq!(VideoCodec::from_codec_string("vp8"), Some(VideoCodec::Vp8));
        assert_eq!(
            VideoCodec::from_codec_string("vp09.00.10.08"),
            Some(VideoCodec::Vp9)
        );
        assert_eq!(
            VideoCodec::from_codec_string("av01.0.08M.08"),
            Some(VideoCodec::Av1)
        );
        for codec in ["hvc1.1.6.L93.B0", "hev1.1.6.L93.B0"] {
            assert_eq!(VideoCodec::from_codec_string(codec), Some(VideoCodec::H265));
        }
        assert_eq!(VideoCodec::from_codec_string("theora"), None);
    }

    #[test]
    fn reads_an_h265_track_with_parameter_sets_in_band() {
        // Arrange
        let mut demuxer = Demuxer::video(VideoCodec::H265);

        // Act
        let mut events = demuxer
            .push(&video_object(0, hevc_keyframe_annexb()))
            .unwrap();
        events.extend(
            demuxer
                .push(&video_object(40_000, hevc_delta_frame_annexb()))
                .unwrap(),
        );

        // Assert
        assert_eq!(
            events[1],
            MediaEvent::VideoConfig(VideoConfig::Hevc(hevc_fixture_record()))
        );
        let samples = video_samples(&events);
        assert_eq!(samples[0].data, hevc_keyframe_annexb());
        assert!(samples[0].is_keyframe);
        assert_eq!(samples[1].data, hevc_delta_frame_annexb());
        assert!(!samples[1].is_keyframe);
    }

    #[test]
    fn reads_an_h265_track_with_parameter_sets_in_the_video_config() {
        // Arrange: 2-byte NAL lengths, as the Video Config says
        let mut record = hevc_fixture_record();
        record.nal_length_size = 2;
        let mut demuxer = Demuxer::video(VideoCodec::H265);

        // Act
        let events = demuxer
            .push(&LocObject {
                extensions: vec![
                    LocExtension::varint(TIMESTAMP_ID, 0),
                    LocExtension::bytes(VIDEO_CONFIG_ID, record.to_bytes()),
                ],
                payload: annexb_to_avcc(&hevc_keyframe_annexb(), 2),
            })
            .unwrap();

        // Assert
        let samples = video_samples(&events);
        assert_eq!(samples[0].data, hevc_keyframe_annexb());
        assert!(samples[0].is_keyframe);
    }

    #[test]
    fn reports_a_keyframe_that_changes_the_frame_size() {
        // Arrange
        let keyframe = ivf_frames(FIXTURE_VP8_IVF)[0].clone();
        let mut resized = keyframe.to_vec();
        resized[6] = 32;
        let mut demuxer = Demuxer::video(VideoCodec::Vp8);
        demuxer.push(&video_object(0, keyframe)).unwrap();

        // Act
        let events = demuxer
            .push(&video_object(40_000, Bytes::from(resized)))
            .unwrap();

        // Assert
        assert_eq!(
            events[0],
            MediaEvent::VideoConfig(VideoConfig::Vp8(Vp8Config {
                width: 32,
                height: 48
            }))
        );
    }

    #[test]
    fn reads_every_htj2k_frame_as_a_keyframe_and_reports_its_size_once() {
        // Arrange
        let codestream = Bytes::from(htj2k::tests::codestream_header(
            (640, 360),
            (0, 0),
            Some((2, 1)),
        ));
        let mut demuxer = Demuxer::video(VideoCodec::Htj2k);
        let first = demuxer.push(&video_object(0, codestream.clone())).unwrap();

        // Act
        let second = demuxer.push(&video_object(33_333, codestream)).unwrap();

        // Assert
        assert_eq!(
            first[1],
            MediaEvent::VideoConfig(VideoConfig::Htj2k(Htj2kConfig {
                width: 640,
                height: 360,
                sampling: Htj2kSampling::YCbCr422,
            }))
        );
        assert_eq!(second.len(), 1);
        assert!(video_samples(&first)[0].is_keyframe);
        assert!(video_samples(&second)[0].is_keyframe);
    }

    #[test]
    fn reads_the_audio_level_property_into_the_sample() {
        // Arrange
        let mut demuxer = Demuxer::audio(AudioConfig::Aac(mono_48k()));
        let object = LocObject {
            extensions: vec![
                LocExtension::varint(TIMESTAMP_ID, 2_000_000),
                LocExtension::varint(AUDIO_LEVEL_ID, 0x80 | 20),
            ],
            payload: Bytes::from_static(&[7]),
        };

        // Act
        let events = demuxer.push(&object).unwrap();

        // Assert
        let Some(MediaEvent::Audio(sample)) = events.last() else {
            panic!("expected an audio sample: {events:?}");
        };
        assert_eq!(
            sample.audio_level,
            Some(AudioLevel {
                level: 20,
                voice_activity: true
            })
        );
    }

    #[test]
    fn reports_the_audio_configuration_the_caller_supplied() {
        // Arrange
        let mut demuxer = Demuxer::audio(AudioConfig::Aac(mono_48k()));
        let object = LocObject {
            extensions: vec![LocExtension::varint(TIMESTAMP_ID, 2_000_000)],
            payload: Bytes::from_static(&[7, 7]),
        };

        // Act
        let events = demuxer.push(&object).unwrap();
        let subsequent = demuxer.push(&object).unwrap();

        // Assert
        assert!(matches!(subsequent.as_slice(), [MediaEvent::Audio(_)]));
        assert_eq!(
            events,
            [
                MediaEvent::Streams(StreamSet {
                    has_video: false,
                    has_audio: true
                }),
                MediaEvent::AudioConfig(AudioConfig::Aac(mono_48k())),
                MediaEvent::Audio(AudioSample {
                    data: Bytes::from_static(&[7, 7]),
                    pts: Timestamp::ZERO,
                    audio_level: None
                })
            ]
        );
    }
}

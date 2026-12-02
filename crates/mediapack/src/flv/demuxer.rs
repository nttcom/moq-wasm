use anyhow::{Context, Result};
use bytes::{Bytes, BytesMut};

use crate::{
    aac::AudioSpecificConfig,
    flv::tag::{Tag, TagType, complete_tag_length, parse_file_header, parse_tag},
    h264::{AvcDecoderConfigurationRecord, avcc::avcc_to_annexb},
    parameter_sets::NalDecoderConfig,
    sample::{AudioConfig, AudioSample, MediaEvent, Timestamp, VideoConfig, VideoSample},
};

const VIDEO_CODEC_AVC: u8 = 7;
const AUDIO_FORMAT_AAC: u8 = 10;
const FRAME_TYPE_KEY: u8 = 1;
const FRAME_TYPE_COMMAND: u8 = 5;
const PACKET_TYPE_SEQUENCE_HEADER: u8 = 0;
const PACKET_TYPE_PAYLOAD: u8 = 1;

#[derive(Default)]
pub struct Demuxer {
    buffer: BytesMut,
    header_parsed: bool,
    video_config: Option<AvcDecoderConfigurationRecord>,
    audio_config: Option<AudioSpecificConfig>,
}

impl Demuxer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, data: &[u8]) -> Result<Vec<MediaEvent>> {
        self.buffer.extend_from_slice(data);
        let mut events = Vec::new();
        if !self.header_parsed {
            let Some((streams, body_start)) = parse_file_header(&self.buffer)? else {
                return Ok(events);
            };
            let _ = self.buffer.split_to(body_start);
            self.header_parsed = true;
            events.push(MediaEvent::Streams(streams));
        }
        // Each complete tag is split off the buffer and frozen, so the tag's
        // data slices those bytes instead of copying them. Only the incomplete
        // tail stays in the buffer, and appending to it never copies the tag
        // being accumulated.
        while let Some(consumed) = complete_tag_length(&self.buffer) {
            let tag_bytes = self.buffer.split_to(consumed).freeze();
            let Some((tag, _)) = parse_tag(&tag_bytes)? else {
                // `complete_tag_length` only returns a length for a whole tag.
                unreachable!("complete FLV tag parsed as incomplete");
            };
            events.extend(self.push_tag(&tag)?);
        }
        Ok(events)
    }

    pub fn push_tag(&mut self, tag: &Tag) -> Result<Vec<MediaEvent>> {
        match tag.tag_type {
            TagType::Video => self.push_video_tag(tag.timestamp, &tag.data),
            TagType::Audio => self.push_audio_tag(tag.timestamp, &tag.data),
            TagType::Other(_) => Ok(Vec::new()),
        }
    }

    fn push_video_tag(&mut self, timestamp: Timestamp, data: &[u8]) -> Result<Vec<MediaEvent>> {
        let Some((&flags, rest)) = data.split_first() else {
            return Ok(Vec::new());
        };
        let frame_type = flags >> 4;
        if flags & 0x0F != VIDEO_CODEC_AVC || frame_type == FRAME_TYPE_COMMAND || rest.len() < 4 {
            return Ok(Vec::new());
        }
        let packet_type = rest[0];
        let composition_offset_ms = i32::from_be_bytes([0, rest[1], rest[2], rest[3]]) << 8 >> 8;
        let body = &rest[4..];
        match packet_type {
            PACKET_TYPE_SEQUENCE_HEADER => {
                let config = AvcDecoderConfigurationRecord::parse(body)
                    .context("parse FLV AVC sequence header")?;
                self.video_config = Some(config.clone());
                Ok(vec![MediaEvent::VideoConfig(VideoConfig::Avc(config))])
            }
            PACKET_TYPE_PAYLOAD => {
                let config = self
                    .video_config
                    .as_ref()
                    .context("FLV AVC NALU received before sequence header")?;
                let annexb = avcc_to_annexb(body, config.nal_length_size as usize)?;
                let is_keyframe = frame_type == FRAME_TYPE_KEY;
                let data = if is_keyframe {
                    config.with_parameter_sets(annexb)
                } else {
                    annexb
                };
                let pts_micros = timestamp.micros() as i64 + composition_offset_ms as i64 * 1_000;
                Ok(vec![MediaEvent::Video(VideoSample {
                    data,
                    is_keyframe,
                    pts: Timestamp::from_micros(pts_micros.max(0) as u64),
                    dts: timestamp,
                })])
            }
            _ => Ok(Vec::new()),
        }
    }

    fn push_audio_tag(&mut self, timestamp: Timestamp, data: &Bytes) -> Result<Vec<MediaEvent>> {
        let Some((&flags, rest)) = data.split_first() else {
            return Ok(Vec::new());
        };
        if flags >> 4 != AUDIO_FORMAT_AAC || rest.is_empty() {
            return Ok(Vec::new());
        }
        let body = data.slice(2..);
        match rest[0] {
            PACKET_TYPE_SEQUENCE_HEADER => {
                let config =
                    AudioSpecificConfig::parse(&body).context("parse FLV AAC sequence header")?;
                self.audio_config = Some(config.clone());
                Ok(vec![MediaEvent::AudioConfig(AudioConfig::Aac(config))])
            }
            PACKET_TYPE_PAYLOAD => Ok(vec![MediaEvent::Audio(AudioSample {
                data: body,
                pts: timestamp,
                audio_level: None,
            })]),
            _ => Ok(Vec::new()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        sample::StreamSet,
        test_support::annexb_to_avcc,
        test_support::{
            FIXTURE_FLV, IDR_SLICE, audio_samples, count_events, delta_frame_annexb,
            fixture_record, fixture_video_config, keyframe_annexb, keyframe_sample, mono_48k,
            video_samples,
        },
    };

    fn video_tag(timestamp_ms: u64, payload: &[u8]) -> Tag {
        Tag {
            tag_type: TagType::Video,
            timestamp: Timestamp::from_millis(timestamp_ms),
            data: Bytes::copy_from_slice(payload),
        }
    }

    fn sequence_header_tag() -> Tag {
        let mut payload = vec![0x17, 0x00, 0, 0, 0];
        payload.extend_from_slice(&fixture_record().to_bytes());
        video_tag(0, &payload)
    }

    fn nalu_tag(timestamp_ms: u64, is_keyframe: bool, cts_ms: i32, annexb: &[u8]) -> Tag {
        let mut payload = vec![if is_keyframe { 0x17 } else { 0x27 }, 0x01];
        payload.extend_from_slice(&cts_ms.to_be_bytes()[1..]);
        payload.extend_from_slice(&annexb_to_avcc(annexb, 4));
        video_tag(timestamp_ms, &payload)
    }

    #[test]
    fn converts_avc_tags_to_annexb_samples() {
        // Arrange
        let mut demuxer = Demuxer::new();
        let bare_idr = crate::h264::annexb::with_start_codes([&IDR_SLICE[..]]);

        // Act
        let config_events = demuxer.push_tag(&sequence_header_tag()).unwrap();
        let key_events = demuxer.push_tag(&nalu_tag(40, true, 0, &bare_idr)).unwrap();
        let delta_events = demuxer
            .push_tag(&nalu_tag(80, false, -40, &delta_frame_annexb()))
            .unwrap();

        // Assert
        assert_eq!(
            config_events,
            [MediaEvent::VideoConfig(fixture_video_config())]
        );
        assert_eq!(
            key_events,
            [MediaEvent::Video(keyframe_sample(Timestamp::from_millis(
                40
            )))]
        );
        assert_eq!(
            delta_events,
            [MediaEvent::Video(VideoSample {
                data: delta_frame_annexb(),
                is_keyframe: false,
                pts: Timestamp::from_millis(40),
                dts: Timestamp::from_millis(80),
            })]
        );
    }

    #[test]
    fn rejects_nalu_before_sequence_header() {
        // Arrange
        let mut demuxer = Demuxer::new();

        // Act
        let result = demuxer.push_tag(&nalu_tag(0, true, 0, &keyframe_annexb()));

        // Assert
        assert!(result.is_err());
    }

    #[test]
    fn converts_aac_tags_to_audio_samples() {
        // Arrange
        let mut demuxer = Demuxer::new();
        let mut header = vec![0xAF, 0x00];
        header.extend_from_slice(&mono_48k().to_bytes());
        let audio_tag = |timestamp_ms, data: &[u8]| Tag {
            tag_type: TagType::Audio,
            timestamp: Timestamp::from_millis(timestamp_ms),
            data: Bytes::copy_from_slice(data),
        };

        // Act
        let config_events = demuxer.push_tag(&audio_tag(0, &header)).unwrap();
        let sample_events = demuxer
            .push_tag(&audio_tag(21, &[0xAF, 0x01, 9, 8]))
            .unwrap();

        // Assert
        assert_eq!(
            config_events,
            [MediaEvent::AudioConfig(AudioConfig::Aac(mono_48k()))]
        );
        assert_eq!(
            sample_events,
            [MediaEvent::Audio(AudioSample {
                data: Bytes::from_static(&[9, 8]),
                pts: Timestamp::from_millis(21),
                audio_level: None
            })]
        );
    }

    #[test]
    fn demuxes_ffmpeg_generated_file_in_chunks() {
        // Arrange
        let mut demuxer = Demuxer::new();
        let mut events = Vec::new();

        // Act
        for chunk in FIXTURE_FLV.chunks(701) {
            events.extend(demuxer.push(chunk).unwrap());
        }

        // Assert
        assert_eq!(
            events[0],
            MediaEvent::Streams(StreamSet {
                has_video: true,
                has_audio: true
            })
        );
        let video = video_samples(&events);
        assert_eq!(video.len(), 9);
        assert_eq!(video.iter().filter(|sample| sample.is_keyframe).count(), 2);
        assert_eq!(audio_samples(&events).len(), 30);
        assert!(video[0].is_keyframe);
        assert_eq!(
            video[0].data,
            fixture_record().with_parameter_sets(video[0].data.clone())
        );
        assert_eq!(
            count_events(&events, |event| matches!(event, MediaEvent::VideoConfig(_))),
            1
        );
        assert_eq!(
            count_events(&events, |event| matches!(event, MediaEvent::AudioConfig(_))),
            1
        );
    }

    #[test]
    fn passes_the_same_events_when_fed_one_byte_at_a_time() {
        // Arrange
        let mut whole = Demuxer::new();
        let mut byte_at_a_time = Demuxer::new();

        // Act
        let whole_events = whole.push(FIXTURE_FLV).unwrap();
        let mut chunked_events = Vec::new();
        for byte in FIXTURE_FLV {
            chunked_events.extend(byte_at_a_time.push(std::slice::from_ref(byte)).unwrap());
        }

        // Assert
        assert_eq!(chunked_events, whole_events);
    }

    mod properties {
        use proptest::prelude::*;

        use super::Demuxer;
        use crate::test_support::{FIXTURE_FLV, cuts, push_in_chunks};

        fn demux(cuts: &[proptest::sample::Index]) -> Vec<crate::MediaEvent> {
            let mut demuxer = Demuxer::new();
            push_in_chunks(FIXTURE_FLV, cuts, |chunk| demuxer.push(chunk)).unwrap()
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
        }
    }
}

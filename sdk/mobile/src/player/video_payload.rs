//! Turns one LOC H.264 object into an Annex B access unit with its parameter
//! sets in band.

use bytes::Bytes;
use mediapack::{
    h264::{AvcDecoderConfigurationRecord, avcc::avcc_to_annexb},
    loc::LocObject,
    parameter_sets::ParameterSetTracker,
};

/// One decoded LOC video object as platform steps see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VideoFrame {
    pub(crate) data: Bytes,
    pub(crate) keyframe: bool,
}

/// The parameter sets and NAL framing of one subscription. LOC publishers
/// here send Annex B with 4-byte start codes and SPS/PPS on every keyframe;
/// length-prefixed payloads and Video Config extension records are converted
/// to the same form, and a bare keyframe gets the record's parameter sets.
#[derive(Default)]
pub(crate) struct VideoPayload {
    tracker: ParameterSetTracker<AvcDecoderConfigurationRecord>,
    record: Option<AvcDecoderConfigurationRecord>,
    nal_length_size: Option<usize>,
}

impl VideoPayload {
    pub(crate) fn read(&mut self, object: &LocObject) -> Option<VideoFrame> {
        if let Some(config) = object.video_config()
            && let Ok(record) = AvcDecoderConfigurationRecord::parse(&config)
        {
            self.nal_length_size = Some(usize::from(record.nal_length_size));
            if self.record.as_ref() != Some(&record) {
                self.tracker = ParameterSetTracker::from_record(&record);
                self.record = Some(record);
            }
        }
        let payload = &object.payload;
        let annexb = if payload.starts_with(&[0, 0, 0, 1])
            || (self.nal_length_size.is_none() && payload.starts_with(&[0, 0, 1]))
        {
            payload.clone()
        } else {
            match avcc_to_annexb(payload, self.nal_length_size.unwrap_or(4)) {
                Ok(annexb) => annexb,
                Err(error) => {
                    tracing::debug!(
                        error = %format!("{error:#}"),
                        "LOC video object has an unreadable NAL framing"
                    );
                    return None;
                }
            }
        };
        match self.tracker.track(&annexb) {
            Ok(Some(unit)) => Some(VideoFrame {
                data: unit.data,
                keyframe: unit.is_keyframe,
            }),
            Ok(None) => None,
            Err(error) => {
                tracing::debug!(
                    error = %format!("{error:#}"),
                    "LOC video object could not be read"
                );
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use mediapack::loc::{LocExtension, LocObject, VIDEO_CONFIG_ID};

    use super::*;
    use crate::tests::support::{H264_IDR, H264_NON_IDR, H264_PPS, H264_SPS, h264_access_unit};

    fn annexb(payloads: &[&[u8]]) -> Bytes {
        h264_access_unit(payloads).into()
    }

    fn object(payload: Bytes, config: Option<Bytes>) -> LocObject {
        LocObject {
            extensions: config
                .into_iter()
                .map(|config| LocExtension::bytes(VIDEO_CONFIG_ID, config))
                .collect(),
            payload,
        }
    }

    #[test]
    fn an_annex_b_keyframe_keeps_its_parameter_sets_and_a_delta_is_not_a_keyframe() {
        // Arrange
        let mut payload = VideoPayload::default();

        // Act
        let keyframe = payload
            .read(&object(annexb(&[&H264_SPS, &H264_PPS, &H264_IDR]), None))
            .expect("keyframe");
        let delta = payload
            .read(&object(annexb(&[&H264_NON_IDR]), None))
            .expect("delta");

        // Assert
        assert!(keyframe.keyframe);
        assert_eq!(keyframe.data, annexb(&[&H264_SPS, &H264_PPS, &H264_IDR]));
        assert!(!delta.keyframe);
    }

    #[test]
    fn a_bare_keyframe_gets_the_parameter_sets_from_the_video_config_extension() {
        // Arrange
        let record = AvcDecoderConfigurationRecord::from_parameter_sets(
            vec![Bytes::from_static(&H264_SPS)],
            vec![Bytes::from_static(&H264_PPS)],
        )
        .expect("record");
        let mut payload = VideoPayload::default();

        // Act
        let frame = payload
            .read(&object(annexb(&[&H264_IDR]), Some(record.to_bytes())))
            .expect("keyframe");

        // Assert
        assert!(frame.keyframe);
        assert_eq!(frame.data, annexb(&[&H264_SPS, &H264_PPS, &H264_IDR]));
    }

    #[test]
    fn a_length_prefixed_keyframe_is_converted_and_completed() {
        // Arrange
        let record = AvcDecoderConfigurationRecord::from_parameter_sets(
            vec![Bytes::from_static(&H264_SPS)],
            vec![Bytes::from_static(&H264_PPS)],
        )
        .expect("record");
        let length_prefixed = Bytes::from_static(&[0, 0, 0, 3, 0x65, 0x88, 0x84]);
        let mut payload = VideoPayload::default();

        // Act
        let frame = payload
            .read(&object(length_prefixed, Some(record.to_bytes())))
            .expect("keyframe");

        // Assert
        assert!(frame.keyframe);
        assert_eq!(frame.data, annexb(&[&H264_SPS, &H264_PPS, &H264_IDR]));
    }

    #[test]
    fn an_object_with_only_parameter_sets_produces_no_access_unit() {
        // Arrange
        let mut payload = VideoPayload::default();

        // Act / Assert
        assert!(
            payload
                .read(&object(annexb(&[&H264_SPS, &H264_PPS]), None))
                .is_none()
        );
    }
}

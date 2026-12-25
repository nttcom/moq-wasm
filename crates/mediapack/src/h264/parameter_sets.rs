use crate::{h264::AvcDecoderConfigurationRecord, parameter_sets};

pub type ParameterSetTracker = parameter_sets::ParameterSetTracker<AvcDecoderConfigurationRecord>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        h264::annexb::with_start_codes,
        sample::{MediaEvent, Timestamp},
        test_support::{
            FIXTURE_PPS, FIXTURE_SPS, IDR_SLICE, delta_frame_annexb, fixture_record,
            fixture_video_config, keyframe_annexb, keyframe_sample,
        },
    };

    #[test]
    fn reports_config_once_and_keeps_inline_parameter_sets() {
        // Arrange
        let mut tracker = ParameterSetTracker::new();

        // Act
        let first = tracker.track(&keyframe_annexb()).unwrap().unwrap();
        let second = tracker.track(&keyframe_annexb()).unwrap().unwrap();

        // Assert
        assert_eq!(first.config_changed, Some(fixture_record()));
        assert!(first.is_keyframe);
        assert_eq!(first.data, keyframe_annexb());
        assert!(second.config_changed.is_none());
    }

    #[test]
    fn prepends_known_parameter_sets_to_bare_keyframes() {
        // Arrange
        let mut tracker = ParameterSetTracker::new();
        tracker.track(&keyframe_annexb()).unwrap();

        // Act
        let unit = tracker
            .track(&with_start_codes([&IDR_SLICE[..]]))
            .unwrap()
            .unwrap();

        // Assert
        assert_eq!(unit.data, keyframe_annexb());
        assert!(unit.is_keyframe);
    }

    #[test]
    fn completes_bare_keyframes_from_an_out_of_band_record() {
        // Arrange
        let mut tracker = ParameterSetTracker::from_record(&fixture_record());

        // Act
        let unit = tracker
            .track(&with_start_codes([&IDR_SLICE[..]]))
            .unwrap()
            .unwrap();

        // Assert: the record is already known, so it is not reported again
        assert_eq!(unit.data, keyframe_annexb());
        assert!(unit.config_changed.is_none());
    }

    #[test]
    fn leaves_delta_frames_untouched() {
        // Arrange
        let mut tracker = ParameterSetTracker::new();

        // Act
        let unit = tracker.track(&delta_frame_annexb()).unwrap().unwrap();

        // Assert
        assert!(!unit.is_keyframe);
        assert!(unit.config_changed.is_none());
        assert_eq!(unit.data, delta_frame_annexb());
    }

    #[test]
    fn a_changed_config_precedes_the_sample_it_came_with() {
        // Arrange
        let mut tracker = ParameterSetTracker::new();
        let pts = Timestamp::from_millis(40);

        // Act
        let events = tracker
            .track(&keyframe_annexb())
            .unwrap()
            .unwrap()
            .into_events(pts, pts);

        // Assert
        assert_eq!(events[0], MediaEvent::VideoConfig(fixture_video_config()));
        assert_eq!(events[1], MediaEvent::Video(keyframe_sample(pts)));
    }

    #[test]
    fn ignores_payload_without_nal_units() {
        // Arrange
        let mut tracker = ParameterSetTracker::new();

        // Act / Assert
        assert!(tracker.track(&[0, 0, 0]).unwrap().is_none());
    }

    #[test]
    fn holds_parameter_sets_without_a_slice_for_the_next_keyframe() {
        // Arrange
        let mut tracker = ParameterSetTracker::new();
        let parameter_sets = with_start_codes([&FIXTURE_SPS[..], &FIXTURE_PPS]);
        let bare_keyframe = with_start_codes([&IDR_SLICE[..]]);

        // Act
        let held = tracker.track(&parameter_sets).unwrap();
        let keyframe = tracker.track(&bare_keyframe).unwrap().unwrap();

        // Assert
        assert!(held.is_none());
        assert_eq!(keyframe.config_changed, Some(fixture_record()));
        assert!(keyframe.is_keyframe);
        assert_eq!(keyframe.data, keyframe_annexb());
    }

    #[test]
    fn ignores_an_access_unit_delimiter_or_sei_without_a_slice() {
        // Arrange
        let mut tracker = ParameterSetTracker::new();
        let delimiter = with_start_codes([&[0x09, 0xF0][..]]);
        let sei = with_start_codes([&[0x06, 0x05, 0x01, 0x00, 0x80][..]]);

        // Act / Assert
        assert!(tracker.track(&delimiter).unwrap().is_none());
        assert!(tracker.track(&sei).unwrap().is_none());
    }

    #[test]
    fn rejects_more_parameter_sets_than_a_record_holds() {
        // Arrange
        let mut tracker = ParameterSetTracker::new();
        let sets: Vec<[u8; 4]> = (0..100_000_u32)
            .map(|index| {
                let [_, high, middle, low] = index.to_be_bytes();
                [0x68, high | 0x80, middle | 0x80, low | 0x80]
            })
            .collect();
        let access_unit = with_start_codes(sets.iter().map(<[u8; 4]>::as_slice));

        // Act / Assert
        assert!(tracker.track(&access_unit).is_err());
    }

    #[test]
    fn keeps_one_copy_of_a_parameter_set_repeated_before_every_slice() {
        // Arrange
        let mut tracker = ParameterSetTracker::new();
        let slices = [&FIXTURE_SPS[..], &FIXTURE_PPS, &IDR_SLICE].repeat(100);

        // Act
        let unit = tracker.track(&with_start_codes(slices)).unwrap().unwrap();

        // Assert
        assert_eq!(unit.config_changed, Some(fixture_record()));
    }

    #[test]
    fn limits_the_bytes_of_the_kept_parameter_sets_across_access_units() {
        // Arrange: each access unit alone is under the limit
        let mut tracker = ParameterSetTracker::new();
        let large = |header: u8| [&[header][..], &[0xAA; 40 * 1024]].concat();
        let sps = large(0x67);
        let pps = large(0x68);
        tracker.track(&with_start_codes([&sps[..]])).unwrap();

        // Act / Assert
        assert!(tracker.track(&with_start_codes([&pps[..]])).is_err());
    }
}

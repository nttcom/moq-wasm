use anyhow::Result;
use mediapack::{MediaEvent, Timestamp, VideoConfig, VideoSample, mp4::Fmp4TrackMuxer};
use moqt::publish::{GroupBoundary, OutgoingObject};

use crate::broadcast::{Broadcast, cmaf_track_name};

/// The CMAF sibling of a LOC video track.
pub(crate) struct CmafVideo {
    track_name: String,
    muxer: Fmp4TrackMuxer,
    held_group: GroupBoundary,
}

impl CmafVideo {
    pub(crate) fn new(config: VideoConfig, video_track: &str) -> Self {
        Self {
            track_name: cmaf_track_name(video_track),
            muxer: Fmp4TrackMuxer::video(config),
            held_group: GroupBoundary::Within,
        }
    }

    /// `push`, then sends the fragment of the frame it released.
    pub(crate) async fn send(
        &mut self,
        broadcast: &Broadcast,
        sample: &VideoSample,
        group: GroupBoundary,
        capture_origin: Timestamp,
    ) -> Result<()> {
        if let Some(fragment) = self.push(sample, group, capture_origin)? {
            broadcast
                .send_aligned_object(&self.track_name, fragment)
                .await?;
        }
        Ok(())
    }

    /// Sends the fragment of the frame `push` still holds. Call it before the
    /// track ends or a new `CmafVideo` replaces this one.
    pub(crate) async fn send_held(&mut self, broadcast: &Broadcast) -> Result<()> {
        if let Some(fragment) = self.finish()? {
            broadcast
                .send_aligned_object(&self.track_name, fragment)
                .await?;
        }
        Ok(())
    }

    pub(crate) fn push(
        &mut self,
        sample: &VideoSample,
        group: GroupBoundary,
        capture_origin: Timestamp,
    ) -> Result<Option<OutgoingObject>> {
        let captured = VideoSample {
            pts: capture_origin.saturating_add(sample.pts),
            dts: capture_origin.saturating_add(sample.dts),
            ..sample.clone()
        };
        let fragment = self.muxer.push(&MediaEvent::Video(captured))?;
        let held_group = std::mem::replace(&mut self.held_group, group);
        Ok(fragment.map(|fragment| OutgoingObject::plain(held_group, fragment)))
    }

    /// The fragment of the frame `push` still holds.
    pub(crate) fn finish(&mut self) -> Result<Option<OutgoingObject>> {
        let fragment = self.muxer.finish()?;
        let held_group = std::mem::replace(&mut self.held_group, GroupBoundary::Within);
        Ok(fragment.map(|fragment| OutgoingObject::plain(held_group, fragment)))
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use mediapack::{Timestamp, vp8::Vp8Config};

    use super::*;
    use crate::test_support::video_sample;

    #[test]
    fn a_fragment_starts_the_group_its_sample_was_pushed_with_though_its_decode_time_repeats() {
        // Arrange
        let mut cmaf = CmafVideo::new(
            VideoConfig::Vp8(Vp8Config {
                width: 64,
                height: 48,
            }),
            "video",
        );
        cmaf.push(
            &video_sample(0, false),
            GroupBoundary::Within,
            Timestamp::ZERO,
        )
        .unwrap();

        // Act
        let delta = cmaf
            .push(
                &video_sample(0, true),
                GroupBoundary::At(7),
                Timestamp::ZERO,
            )
            .unwrap();
        let keyframe = cmaf
            .push(
                &video_sample(40_000, false),
                GroupBoundary::Within,
                Timestamp::ZERO,
            )
            .unwrap();

        // Assert
        assert_eq!(delta.unwrap().group, GroupBoundary::Within);
        assert_eq!(keyframe.unwrap().group, GroupBoundary::At(7));
    }

    mod properties {
        use proptest::prelude::*;

        use super::*;
        use crate::test_support::{VIDEO_TICK_US, decode_times, vp8_config};

        fn capture_origin_us() -> impl Strategy<Value = u64> {
            prop_oneof![
                Just(0),
                1_700_000_000_000_000..2_000_000_000_000_000u64,
                Just(1 << 53),
            ]
        }

        fn gap_us() -> impl Strategy<Value = u64> {
            prop_oneof![VIDEO_TICK_US..=34, Just(33_333), 1_000_000..=60_000_000u64]
        }

        proptest! {
            #[test]
            fn a_fragment_decodes_at_the_capture_timestamp_of_its_sample(
                origin_us in capture_origin_us(),
                gaps in prop::collection::vec(gap_us(), 2..20),
            ) {
                // Arrange
                let origin = Timestamp::from_micros(origin_us);
                let mut cmaf = CmafVideo::new(vp8_config(), "video");
                let dts_us: Vec<u64> = gaps
                    .iter()
                    .scan(0, |dts, gap| {
                        *dts += gap;
                        Some(*dts)
                    })
                    .collect();

                // Act
                let mut fragments: Vec<Bytes> = dts_us
                    .iter()
                    .filter_map(|&dts| {
                        cmaf.push(&video_sample(dts, true), GroupBoundary::Within, origin)
                            .unwrap()
                    })
                    .map(|object| object.payload)
                    .collect();
                fragments.extend(cmaf.finish().unwrap().map(|object| object.payload));

                // Assert: every sample decodes within a tick of its LOC Timestamp
                let init = Fmp4TrackMuxer::video(vp8_config()).init_segment().unwrap();
                let decoded = decode_times(&init, &fragments);
                prop_assert_eq!(decoded.len(), dts_us.len());
                for (decoded, dts) in decoded.iter().zip(&dts_us) {
                    let captured = origin.saturating_add(Timestamp::from_micros(*dts));
                    prop_assert!(
                        decoded.micros().abs_diff(captured.micros()) <= VIDEO_TICK_US,
                        "{decoded:?} is not within a tick of {captured:?}"
                    );
                }
            }
        }
    }
}

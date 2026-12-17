use crate::{
    mp4::isobmff::VIDEO_TIMESCALE,
    sample::{Timestamp, VideoSample},
};

/// A nominal 30 fps frame in `VIDEO_TIMESCALE` ticks, used for a sample that
/// has no next sample to define its duration.
const NOMINAL_FRAME_DURATION: u32 = VIDEO_TIMESCALE / 30;

#[derive(Default)]
pub(super) struct HeldVideo {
    pending: Option<VideoSample>,
    last_duration: Option<u32>,
}

impl HeldVideo {
    /// The previous sample and its duration in `VIDEO_TIMESCALE` ticks. A
    /// sample whose decode time is not after the previous one moves to one
    /// tick after it: a LOC publisher can repeat a capture time, and
    /// GStreamer's `av1parse` drops the PTS of a buffer that repeats the
    /// previous PTS. The duration is the difference of the two decode times
    /// in ticks, each rounded as its fragment's decode time is, so a
    /// fragment ends where the next one starts.
    pub(super) fn push(&mut self, sample: &VideoSample) -> Option<(VideoSample, u32)> {
        let mut sample = sample.clone();
        if let Some(previous) = &self.pending {
            let previous_ticks = previous.dts.ticks(VIDEO_TIMESCALE);
            if sample.dts.ticks(VIDEO_TIMESCALE) <= previous_ticks {
                let dts = Timestamp::from_ticks(previous_ticks + 1, VIDEO_TIMESCALE);
                sample.pts = sample.pts.saturating_add(dts.saturating_sub(sample.dts));
                sample.dts = dts;
            }
        }
        let next_ticks = sample.dts.ticks(VIDEO_TIMESCALE);
        let previous = self.pending.replace(sample)?;
        let duration = (next_ticks - previous.dts.ticks(VIDEO_TIMESCALE)) as u32;
        self.last_duration = Some(duration);
        Some((previous, duration))
    }

    /// Ends the sequence. A sample with no previous interval lasts a nominal
    /// 30 fps frame; the next sequence starts without its duration.
    pub(super) fn finish(&mut self) -> Option<(VideoSample, u32)> {
        let sample = self.pending.take()?;
        Some((
            sample,
            self.last_duration.take().unwrap_or(NOMINAL_FRAME_DURATION),
        ))
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;

    fn sample(dts_micros: u64) -> VideoSample {
        VideoSample {
            data: Bytes::new(),
            is_keyframe: false,
            pts: Timestamp::from_micros(dts_micros + 40_000),
            dts: Timestamp::from_micros(dts_micros),
        }
    }

    fn times(sample: &VideoSample) -> (u64, u64) {
        (sample.dts.micros(), sample.pts.micros())
    }

    #[test]
    fn moves_a_sample_that_repeats_the_decode_time_one_tick_later() {
        // Arrange
        let mut held = HeldVideo::default();

        // Act
        held.push(&sample(0));
        let (first, first_duration) = held.push(&sample(0)).unwrap();
        let (repeated, repeated_duration) = held.push(&sample(50_000)).unwrap();

        // Assert: the repeated sample keeps its composition offset
        assert_eq!((times(&first), first_duration), ((0, 40_000), 1));
        assert_eq!((times(&repeated), repeated_duration), ((11, 40_011), 4_499));
    }

    #[test]
    fn a_track_of_one_sample_ends_at_a_nominal_frame_duration() {
        // Arrange
        let mut held = HeldVideo::default();
        held.push(&sample(0));

        // Act
        let (_, duration) = held.finish().unwrap();

        // Assert
        assert_eq!(duration, 3_000);
    }

    #[test]
    fn a_sample_after_finish_does_not_inherit_the_previous_duration() {
        // Arrange
        let mut held = HeldVideo::default();
        held.push(&sample(0));
        held.push(&sample(40_000));
        assert_eq!(held.finish().unwrap().1, 3_600);
        held.push(&sample(500_000));

        // Act
        let (_, duration) = held.finish().unwrap();

        // Assert
        assert_eq!(duration, 3_000);
    }

    mod properties {
        use proptest::{collection::vec, prelude::*};

        use super::{super::HeldVideo, sample};
        use crate::{mp4::isobmff::VIDEO_TIMESCALE, sample::VideoSample};

        fn step() -> impl Strategy<Value = i64> {
            prop_oneof![
                Just(0i64),
                -20..20i64,
                33_300..33_400i64,
                -100_000..0i64,
                0..1_000_000i64,
            ]
        }

        fn decode_times() -> impl Strategy<Value = Vec<u64>> {
            (
                0..1u64 << 40,
                prop_oneof![Just(0usize), Just(1usize), 2..32usize],
            )
                .prop_flat_map(|(start, len)| (Just(start), vec(step(), len)))
                .prop_map(|(start, steps)| {
                    let mut dts = start;
                    std::iter::once(start)
                        .chain(steps.into_iter().map(|step| {
                            dts = dts.saturating_add_signed(step);
                            dts
                        }))
                        .collect()
                })
        }

        fn ticks(sample: &VideoSample) -> u64 {
            sample.dts.ticks(VIDEO_TIMESCALE)
        }

        proptest! {
            #[test]
            fn each_sample_lasts_until_the_next_one_starts(decode_times in decode_times()) {
                // Arrange
                let mut held = HeldVideo::default();

                // Act
                let mut out: Vec<(VideoSample, u32)> = decode_times
                    .iter()
                    .filter_map(|&dts| held.push(&sample(dts)))
                    .collect();
                out.extend(held.finish());

                // Assert: every sample has a non-zero duration
                prop_assert_eq!(out.len(), decode_times.len());
                prop_assert!(out.iter().all(|(_, duration)| *duration > 0));
                for pair in out.windows(2) {
                    let [(previous, duration), (next, _)] = pair else { unreachable!() };
                    prop_assert!(ticks(previous) < ticks(next));
                    prop_assert_eq!(ticks(previous) + u64::from(*duration), ticks(next));
                }
                for (sample, _) in &out {
                    prop_assert_eq!(sample.pts.micros() - sample.dts.micros(), 40_000);
                }
            }
        }
    }
}

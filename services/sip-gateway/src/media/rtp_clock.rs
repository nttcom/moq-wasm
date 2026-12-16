use std::time::Duration;

use mediapack::rtp::packet::extend_wrapping;

const RTP_CLOCK_RATE: u64 = 8_000;
const MICROS_PER_SAMPLE: u64 = 1_000_000 / RTP_CLOCK_RATE;
/// Reordering and hold gaps are followed by their timestamps; only a jump
/// beyond the wall-clock advance by this much, or a backward step this large,
/// is a restarted RTP stream.
const RESTART_TOLERANCE: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(crate) struct RtpClock {
    highest: Option<u64>,
    stream_origin: u64,
    stream_start: Duration,
    last_output: Duration,
    last_arrival: Duration,
    highest_arrival: Duration,
    last_ssrc: Option<u32>,
}

impl RtpClock {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Maps an RTP timestamp received at `arrival` to media time from 0. The
    /// result never goes backwards.
    pub(crate) fn observe(
        &mut self,
        timestamp: u32,
        ssrc: Option<u32>,
        arrival: Duration,
    ) -> Duration {
        let previous_highest = self.highest;
        let mut extended = extend_wrapping(&mut self.highest, u64::from(timestamp), 32);
        let ssrc_changed = matches!((self.last_ssrc, ssrc), (Some(previous), Some(current)) if previous != current);
        let restarted = previous_highest.is_none_or(|previous_highest| {
            ssrc_changed || self.is_timestamp_restart(previous_highest, extended, arrival)
        });
        if restarted {
            // A fresh extension starts one cycle above zero, and a backward step
            // is at most half a cycle, so it stays above zero.
            self.highest = None;
            extended = extend_wrapping(&mut self.highest, u64::from(timestamp), 32);
            self.stream_origin = extended;
            self.stream_start = match previous_highest {
                Some(_) => self.last_output + arrival.saturating_sub(self.last_arrival),
                None => Duration::ZERO,
            };
        }
        if restarted || Some(extended) > previous_highest {
            self.highest_arrival = arrival;
        }
        self.last_ssrc = ssrc.or(self.last_ssrc);
        self.last_arrival = arrival;
        let candidate =
            self.stream_start + samples_to_duration(extended.saturating_sub(self.stream_origin));
        self.last_output = candidate.max(self.last_output);
        self.last_output
    }

    fn is_timestamp_restart(
        &self,
        previous_highest: u64,
        extended: u64,
        arrival: Duration,
    ) -> bool {
        if extended >= previous_highest {
            let step = samples_to_duration(extended - previous_highest);
            let elapsed = arrival.saturating_sub(self.highest_arrival);
            step > elapsed + RESTART_TOLERANCE
        } else {
            let backward = samples_to_duration(previous_highest - extended);
            backward > RESTART_TOLERANCE
        }
    }
}

fn samples_to_duration(samples: u64) -> Duration {
    Duration::from_micros(samples * MICROS_PER_SAMPLE)
}

#[cfg(test)]
mod tests {
    use std::ops::RangeInclusive;

    use proptest::prelude::*;

    use super::*;

    const PACKET: u32 = 160;
    const PACKET_TIME: Duration = Duration::from_millis(20);
    /// From the largest step 32 bits can express to the first one beyond
    /// `RESTART_TOLERANCE`.
    const BACKWARD_RESTART: RangeInclusive<i64> = -(1 << 31)..=-8_001;

    fn at(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    #[test]
    fn the_first_packet_starts_at_zero_and_follows_the_timestamps() {
        // Arrange
        let mut clock = RtpClock::new();

        // Act
        let first = clock.observe(12_345, Some(1), at(0));
        let second = clock.observe(12_345 + PACKET, Some(1), at(20));
        let third = clock.observe(12_345 + 2 * PACKET, Some(1), at(40));

        // Assert
        assert_eq!(first, Duration::ZERO);
        assert_eq!(second, PACKET_TIME);
        assert_eq!(third, 2 * PACKET_TIME);
    }

    #[test]
    fn the_first_packet_starts_at_zero_however_late_it_arrives() {
        // Arrange
        let mut clock = RtpClock::new();

        // Act
        let first = clock.observe(12_345, Some(1), at(3_000));
        let second = clock.observe(12_345 + PACKET, Some(1), at(3_020));

        // Assert
        assert_eq!(first, Duration::ZERO);
        assert_eq!(second, PACKET_TIME);
    }

    #[test]
    fn a_ten_second_gap_advances_the_media_time_by_ten_seconds() {
        // Arrange
        let mut clock = RtpClock::new();
        let start = 1_000;
        clock.observe(start, Some(1), at(0));

        // Act
        let after_gap = clock.observe(start + 10 * 8000, Some(1), at(10_000));
        let next = clock.observe(start + 10 * 8000 + PACKET, Some(1), at(10_020));

        // Assert
        assert_eq!(after_gap, Duration::from_secs(10));
        assert_eq!(next, Duration::from_secs(10) + PACKET_TIME);
    }

    #[test]
    fn timestamps_continue_across_the_wrap_at_two_to_the_thirty_two() {
        // Arrange: the last packet before the wrap, then one after it
        let mut clock = RtpClock::new();
        let start = u32::MAX - 2 * PACKET + 1;
        clock.observe(start, Some(1), at(0));

        // Act
        let before = clock.observe(start + PACKET, Some(1), at(20));
        let wrapped = clock.observe(0, Some(1), at(40));
        let after = clock.observe(PACKET, Some(1), at(60));

        // Assert
        assert_eq!(before, PACKET_TIME);
        assert_eq!(wrapped, 2 * PACKET_TIME);
        assert_eq!(after, 3 * PACKET_TIME);
    }

    #[test]
    fn an_out_of_order_packet_does_not_move_the_output_back() {
        // Arrange
        let mut clock = RtpClock::new();
        clock.observe(1_000, Some(1), at(0));
        clock.observe(1_000 + 2 * PACKET, Some(1), at(40));

        // Act
        let late = clock.observe(1_000 + PACKET, Some(1), at(60));
        let next = clock.observe(1_000 + 3 * PACKET, Some(1), at(80));

        // Assert
        assert_eq!(late, 2 * PACKET_TIME);
        assert_eq!(next, 3 * PACKET_TIME);
    }

    #[test]
    fn a_duplicate_keeps_the_previous_output() {
        // Arrange
        let mut clock = RtpClock::new();
        clock.observe(500, Some(1), at(0));
        let first = clock.observe(500 + PACKET, Some(1), at(20));

        // Act
        let duplicate = clock.observe(500 + PACKET, Some(1), at(40));
        let next = clock.observe(500 + 2 * PACKET, Some(1), at(60));

        // Assert
        assert_eq!(duplicate, first);
        assert_eq!(next, 2 * PACKET_TIME);
    }

    #[test]
    fn a_forward_restart_advances_by_the_wall_time_then_follows_the_new_timestamps() {
        // Arrange
        let mut clock = RtpClock::new();
        clock.observe(1_000, Some(1), at(0));
        let before = clock.observe(1_000 + PACKET, Some(1), at(20));

        // Act: the new timestamp jumps far ahead while only 20 ms passed
        let restarted = clock.observe(5_000_000, Some(1), at(40));
        let next = clock.observe(5_000_000 + PACKET, Some(1), at(60));

        // Assert
        assert_eq!(before, PACKET_TIME);
        assert_eq!(restarted, before + PACKET_TIME);
        assert_eq!(next, restarted + PACKET_TIME);
    }

    #[test]
    fn a_backward_restart_advances_by_the_wall_time_then_follows_the_new_timestamps() {
        // Arrange
        let mut clock = RtpClock::new();
        clock.observe(1_000_000, Some(1), at(0));
        let before = clock.observe(1_000_000 + PACKET, Some(1), at(20));

        // Act: the new timestamp steps far back while 20 ms passed
        let restarted = clock.observe(1_000, Some(1), at(40));
        let next = clock.observe(1_000 + PACKET, Some(1), at(60));

        // Assert
        assert_eq!(before, PACKET_TIME);
        assert_eq!(restarted, before + PACKET_TIME);
        assert_eq!(next, restarted + PACKET_TIME);
    }

    #[test]
    fn repeated_backward_restarts_of_almost_half_a_cycle_each_advance_by_the_wall_time() {
        // Arrange
        let mut clock = RtpClock::new();
        let mut timestamp = u32::MAX;
        clock.observe(timestamp, Some(1), at(0));

        for restart in 1..=8 {
            // Act
            timestamp = timestamp.wrapping_sub((1 << 31) - 1);
            let restarted = clock.observe(timestamp, Some(1), at(20 * restart));

            // Assert
            assert_eq!(restarted, PACKET_TIME * restart as u32);
        }
    }

    #[test]
    fn a_new_ssrc_restarts_even_with_the_same_timestamp() {
        // Arrange
        let mut clock = RtpClock::new();
        clock.observe(1_000, Some(1), at(0));
        let before = clock.observe(1_000 + PACKET, Some(1), at(20));

        // Act
        let restarted = clock.observe(1_000 + PACKET, Some(2), at(40));
        let next = clock.observe(1_000 + 2 * PACKET, Some(2), at(60));

        // Assert
        assert_eq!(restarted, before + PACKET_TIME);
        assert_eq!(next, restarted + PACKET_TIME);
    }

    #[test]
    fn a_backward_restart_is_followed_even_when_the_next_packet_is_late() {
        // Arrange
        let mut clock = RtpClock::new();
        clock.observe(1_000_000, Some(1), at(0));
        let restarted = clock.observe(1_000, Some(1), at(20));

        // Act
        let next = clock.observe(1_000 + PACKET, Some(1), at(100));

        // Assert
        assert_eq!(next, restarted + PACKET_TIME);
    }

    #[test]
    fn a_jump_is_measured_from_the_arrival_of_the_newest_packet() {
        // Arrange: the second packet was held for five seconds
        let mut clock = RtpClock::new();
        clock.observe(1_000, Some(1), at(0));
        let newest = clock.observe(1_000 + PACKET, Some(1), at(5_000));

        // Act: the timestamp jumps three seconds while 20 ms passed
        let jumped = clock.observe(1_000 + PACKET + 3 * 8_000, Some(1), at(5_020));

        // Assert: a restart
        assert_eq!(jumped, newest + PACKET_TIME);
    }

    #[test]
    fn a_jump_is_not_measured_from_the_arrival_of_a_late_packet() {
        // Arrange: an older packet arrives five seconds after the newest one
        let mut clock = RtpClock::new();
        clock.observe(1_000, Some(1), at(0));
        let newest = clock.observe(1_000 + 2 * PACKET, Some(1), at(40));
        clock.observe(1_000 + PACKET, Some(1), at(5_000));

        // Act
        let jumped = clock.observe(1_000 + 2 * PACKET + 3 * 8_000, Some(1), at(5_020));

        // Assert: the same stream after a gap
        assert_eq!(jumped, newest + Duration::from_secs(3));
    }

    #[test]
    fn a_jump_after_a_restart_is_measured_from_the_restart() {
        // Arrange
        let mut clock = RtpClock::new();
        clock.observe(1_000_000, Some(1), at(0));
        let restarted = clock.observe(1_000, Some(1), at(5_000));

        // Act: the timestamp jumps three seconds while 20 ms passed
        let jumped = clock.observe(1_000 + 3 * 8_000, Some(1), at(5_020));

        // Assert: another restart
        assert_eq!(jumped, restarted + PACKET_TIME);
    }

    #[test]
    fn a_packet_without_an_ssrc_keeps_the_stream_s_ssrc() {
        // Arrange
        let mut clock = RtpClock::new();
        clock.observe(1_000, Some(1), at(0));
        let unmarked = clock.observe(1_000 + PACKET, None, at(20));

        // Act
        let restarted = clock.observe(1_000 + 2 * PACKET, Some(2), at(100));

        // Assert: a restart advances by the 80 ms of wall time, not by one packet
        assert_eq!(unmarked, PACKET_TIME);
        assert_eq!(restarted, unmarked + at(80));
    }

    #[test]
    fn a_burst_after_a_delay_follows_the_timestamps_without_drift() {
        // Arrange: the second packet was held for five seconds
        let mut clock = RtpClock::new();
        clock.observe(1_000, Some(1), at(0));

        // Act
        let delayed = clock.observe(1_000 + PACKET, Some(1), at(5_000));
        let burst = clock.observe(1_000 + 2 * PACKET, Some(1), at(5_020));
        let next = clock.observe(1_000 + 3 * PACKET, Some(1), at(5_040));

        // Assert
        assert_eq!(delayed, PACKET_TIME);
        assert_eq!(burst, 2 * PACKET_TIME);
        assert_eq!(next, 3 * PACKET_TIME);
    }

    #[test]
    fn a_slightly_late_packet_does_not_trigger_a_restart_for_the_next_packet() {
        // Arrange: a packet 40 ms behind arrives just after the stream passed it
        let mut clock = RtpClock::new();
        clock.observe(1_000, Some(1), at(0));
        let highest = 1_000 + 10 * 8_000;
        clock.observe(highest, Some(1), at(10_000));

        // Act
        let late = clock.observe(highest - 320, Some(1), at(10_020));
        let next = clock.observe(highest + PACKET, Some(1), at(10_040));

        // Assert
        assert_eq!(late, Duration::from_secs(10));
        assert_eq!(next, Duration::from_secs(10) + PACKET_TIME);
    }

    proptest! {
        #[test]
        fn timestamps_follow_their_sample_offsets_and_never_go_back(
            mut base in any::<u32>(),
            events in prop::collection::vec(
                (
                    prop_oneof![
                        Just(0i64),
                        Just(160),
                        160i64..=800,
                        800i64..=80_000,
                        -800i64..=-160,
                        BACKWARD_RESTART,
                        Just(*BACKWARD_RESTART.start()),
                    ],
                    prop_oneof![0u64..=20, Just(5_000)],
                ),
                1..200,
            ),
        ) {
            // Arrange: the model knows the true sample offset of each timestamp
            let mut clock = RtpClock::new();
            let mut offset = 0i64;
            let mut highest_offset = 0i64;
            let mut arrival = Duration::ZERO;
            let mut stream_start = Duration::ZERO;
            let mut expected = Duration::ZERO;
            prop_assert_eq!(clock.observe(base, Some(7), arrival), Duration::ZERO);

            for (step, jitter_ms) in events {
                let jitter = Duration::from_millis(jitter_ms);
                if BACKWARD_RESTART.contains(&step) {
                    base = base.wrapping_add((highest_offset + step) as u32);
                    offset = 0;
                    highest_offset = 0;
                    stream_start = expected + jitter;
                } else {
                    let desired = offset.saturating_add(step);
                    let new_offset = desired.max(highest_offset - 400);
                    let actual_step = new_offset - offset;
                    offset = new_offset;
                    highest_offset = highest_offset.max(offset);
                    if actual_step > 0 {
                        arrival += samples_to_duration(actual_step as u64);
                    }
                }
                arrival += jitter;

                // Act
                let output = clock.observe(base.wrapping_add(offset as u32), Some(7), arrival);

                // Assert
                let candidate = if offset > 0 {
                    samples_to_duration(offset as u64)
                } else {
                    Duration::ZERO
                };
                expected = expected.max(stream_start + candidate);
                prop_assert_eq!(output, expected);
            }
        }
    }
}

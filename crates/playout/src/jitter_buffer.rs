use std::collections::VecDeque;
use std::time::Duration;

use crate::time::{CaptureTime, LocalTime};

const WINDOW_MICROS: i64 = 10_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MediaKind {
    Audio,
    Video,
}

/// The jitter buffer's bounds. `minimum == maximum` fixes the target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferPolicy {
    pub minimum: Duration,
    pub maximum: Duration,
}

impl Default for BufferPolicy {
    fn default() -> Self {
        Self {
            minimum: Duration::ZERO,
            maximum: Duration::MAX,
        }
    }
}

impl BufferPolicy {
    fn minimum_micros(self) -> i64 {
        i64::try_from(self.minimum.as_micros()).unwrap_or(i64::MAX)
    }

    fn maximum_micros(self) -> i64 {
        i64::try_from(self.maximum.as_micros()).unwrap_or(i64::MAX)
    }
}

#[derive(Clone, Copy, Debug)]
struct Arrival {
    at: i64,
    delay: i64,
    kind: MediaKind,
}

/// Arrival delays over the last 10 s, per kind.
#[derive(Clone, Debug)]
pub struct JitterBuffer {
    policy: BufferPolicy,
    arrivals: VecDeque<Arrival>,
    observing_since: Option<i64>,
}

impl JitterBuffer {
    pub fn new(policy: BufferPolicy) -> Self {
        Self {
            policy,
            arrivals: VecDeque::new(),
            observing_since: None,
        }
    }

    pub fn fixed(&self) -> bool {
        self.policy.minimum >= self.policy.maximum
    }

    pub fn observe(&mut self, kind: MediaKind, capture: CaptureTime, arrived_at: LocalTime) {
        let at = arrived_at.micros();
        self.observing_since.get_or_insert(at);
        self.arrivals.push_back(Arrival {
            at,
            delay: arrived_at - capture,
            kind,
        });
        let oldest = at.saturating_sub(WINDOW_MICROS);
        while self
            .arrivals
            .front()
            .is_some_and(|arrival| arrival.at < oldest)
        {
            self.arrivals.pop_front();
        }
    }

    pub fn settled(&self) -> bool {
        let Some(newest) = self.arrivals.back() else {
            return false;
        };
        let Some(since) = self.observing_since else {
            return false;
        };
        self.fixed() || newest.at.saturating_sub(since) >= WINDOW_MICROS
    }

    pub fn fastest_delay_micros(&self, kind: Option<MediaKind>) -> Option<i64> {
        self.arrivals
            .iter()
            .filter(|arrival| kind.is_none_or(|kind| arrival.kind == kind))
            .map(|arrival| arrival.delay)
            .min()
    }

    /// The spread between the fastest arrival and the slowest arrival of
    /// each kind. A kind that arrives seldom, such as the audio of a silence,
    /// is not lost in the share of both.
    pub fn spread_micros(&self) -> Option<i64> {
        let fastest = self.fastest_delay_micros(None)?;
        let slowest = self
            .slowest_delay_micros(MediaKind::Audio)
            .max(self.slowest_delay_micros(MediaKind::Video));
        Some(slowest.saturating_sub(fastest))
    }

    /// `spread` plus `output_latency`, clamped to the policy. A maximum below
    /// `output_floor` gives way to the floor, so audio output is never left
    /// without the time it needs.
    pub fn target_micros(
        &self,
        output_latency_micros: i64,
        output_floor_micros: i64,
        spread_micros: Option<i64>,
    ) -> i64 {
        let minimum = self.policy.minimum_micros();
        let maximum = self.policy.maximum_micros().max(output_floor_micros);
        let spread = spread_micros.or_else(|| self.spread_micros()).unwrap_or(0);
        let target = spread.saturating_add(output_latency_micros);
        target.clamp(minimum, maximum.max(minimum))
    }

    pub fn reset(&mut self) {
        self.arrivals.clear();
        self.observing_since = None;
    }

    fn slowest_delay_micros(&self, kind: MediaKind) -> i64 {
        self.arrivals
            .iter()
            .filter(|arrival| arrival.kind == kind)
            .map(|arrival| arrival.delay)
            .max()
            .unwrap_or(i64::MIN / 2)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const MICROS_PER_MILLI: i64 = 1_000;
    const ARRIVAL_INTERVAL_MS: i64 = 20;

    fn observe_arrivals(buffer: &mut JitterBuffer) {
        let delays_ms: Vec<i64> = std::iter::once(0)
            .chain(std::iter::repeat_n(50, 94))
            .chain(std::iter::repeat_n(500, 5))
            .collect();
        for (index, delay_ms) in delays_ms.into_iter().enumerate() {
            let capture_ms = index as i64 * ARRIVAL_INTERVAL_MS;
            buffer.observe(
                MediaKind::Audio,
                CaptureTime::from_micros(capture_ms * MICROS_PER_MILLI),
                LocalTime::from_micros((capture_ms + delay_ms) * MICROS_PER_MILLI),
            );
        }
    }

    #[test]
    fn by_default_the_spread_reaches_the_slowest_arrival() {
        // Arrange
        let mut buffer = JitterBuffer::new(BufferPolicy::default());

        // Act
        observe_arrivals(&mut buffer);

        // Assert
        assert_eq!(buffer.spread_micros(), Some(500 * MICROS_PER_MILLI));
    }

    const OUTPUT_LATENCY_MS: i64 = 200;
    const OUTPUT_FLOOR_MS: i64 = 220;

    #[test]
    fn a_maximum_above_the_output_floor_caps_the_target() {
        // Arrange
        let mut buffer = JitterBuffer::new(BufferPolicy {
            minimum: Duration::ZERO,
            maximum: Duration::from_millis(300),
        });
        observe_arrivals(&mut buffer);

        // Act
        let target = buffer.target_micros(
            OUTPUT_LATENCY_MS * MICROS_PER_MILLI,
            OUTPUT_FLOOR_MS * MICROS_PER_MILLI,
            None,
        );

        // Assert
        assert_eq!(target, 300 * MICROS_PER_MILLI);
    }

    #[test]
    fn a_maximum_below_the_output_floor_gives_way_to_it() {
        // Arrange
        let mut buffer = JitterBuffer::new(BufferPolicy {
            minimum: Duration::ZERO,
            maximum: Duration::from_millis(40),
        });
        observe_arrivals(&mut buffer);

        // Act
        let target = buffer.target_micros(
            OUTPUT_LATENCY_MS * MICROS_PER_MILLI,
            OUTPUT_FLOOR_MS * MICROS_PER_MILLI,
            None,
        );

        // Assert
        assert_eq!(target, OUTPUT_FLOOR_MS * MICROS_PER_MILLI);
    }

    #[test]
    fn the_seldom_audio_of_a_silence_keeps_its_delay_in_the_spread_of_a_steady_picture() {
        // Arrange
        let mut buffer = JitterBuffer::new(BufferPolicy::default());

        // Act
        let mut elapsed_ms = 0;
        while elapsed_ms < 10_000 {
            buffer.observe(
                MediaKind::Video,
                CaptureTime::from_micros(elapsed_ms * MICROS_PER_MILLI),
                LocalTime::from_micros((elapsed_ms + 50) * MICROS_PER_MILLI),
            );
            if elapsed_ms % 400 == 0 {
                buffer.observe(
                    MediaKind::Audio,
                    CaptureTime::from_micros(elapsed_ms * MICROS_PER_MILLI),
                    LocalTime::from_micros((elapsed_ms + 90) * MICROS_PER_MILLI),
                );
            }
            elapsed_ms += 40;
        }

        // Assert
        assert_eq!(buffer.spread_micros(), Some(40 * MICROS_PER_MILLI));
    }

    #[test]
    fn a_fixed_policy_settles_at_once_and_the_window_slides() {
        // Arrange
        let mut buffer = JitterBuffer::new(BufferPolicy {
            minimum: Duration::from_millis(50),
            maximum: Duration::from_millis(50),
        });

        // Act
        buffer.observe(
            MediaKind::Video,
            CaptureTime::from_micros(0),
            LocalTime::from_micros(10 * MICROS_PER_MILLI),
        );

        // Assert
        assert!(buffer.settled());
        buffer.observe(
            MediaKind::Video,
            CaptureTime::from_micros(11_000 * MICROS_PER_MILLI),
            LocalTime::from_micros(11_100 * MICROS_PER_MILLI),
        );
        assert_eq!(buffer.fastest_delay_micros(None), Some(100_000));
        assert_eq!(buffer.arrivals.len(), 1);
    }

    #[derive(Clone, Copy, Debug)]
    struct Step {
        kind_is_audio: bool,
        delay_ms: i64,
        gap_ms: i64,
    }

    fn step_strategy() -> impl Strategy<Value = Step> {
        (any::<bool>(), -200i64..500i64, 0i64..3_000i64).prop_map(
            |(kind_is_audio, delay_ms, gap_ms)| Step {
                kind_is_audio,
                delay_ms,
                gap_ms,
            },
        )
    }

    /// An independent model of the sliding 10 s window and the spread.
    fn brute_force_spread(model: &[(bool, i64, i64)], now_ms: i64) -> Option<i64> {
        let window: Vec<(bool, i64)> = model
            .iter()
            .filter(|(_, at_ms, _)| *at_ms >= now_ms - 10_000)
            .map(|(is_audio, _, delay_ms)| (*is_audio, delay_ms * 1_000))
            .collect();
        let fastest = window.iter().map(|(_, delay)| *delay).min()?;
        // The slowest arrival of each kind, then the later of the two.
        let slowest_audio = window
            .iter()
            .filter(|(is_audio, _)| *is_audio)
            .map(|(_, delay)| *delay)
            .max();
        let slowest_video = window
            .iter()
            .filter(|(is_audio, _)| !*is_audio)
            .map(|(_, delay)| *delay)
            .max();
        let slowest = match (slowest_audio, slowest_video) {
            (Some(audio), Some(video)) => audio.max(video),
            (Some(audio), None) => audio,
            (None, Some(video)) => video,
            (None, None) => return Some(0),
        };
        Some(slowest - fastest)
    }

    proptest! {
        #[test]
        fn spread_matches_a_brute_force_model(steps in proptest::collection::vec(step_strategy(), 1..80)) {
            // Arrange
            let mut buffer = JitterBuffer::new(BufferPolicy::default());
            let mut model: Vec<(bool, i64, i64)> = Vec::new();
            let mut now_ms = 0i64;

            for step in steps {
                now_ms += step.gap_ms;
                let capture_ms = now_ms - step.delay_ms;
                buffer.observe(
                    if step.kind_is_audio { MediaKind::Audio } else { MediaKind::Video },
                    CaptureTime::from_micros(capture_ms * 1_000),
                    LocalTime::from_micros(now_ms * 1_000),
                );
                model.push((step.kind_is_audio, now_ms, step.delay_ms));

                // Act
                let actual = buffer.spread_micros();

                // Assert
                prop_assert_eq!(actual, brute_force_spread(&model, now_ms));
            }
        }
    }
}

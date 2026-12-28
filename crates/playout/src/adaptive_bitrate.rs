//! Adaptive bitrate decisions, ported from the browser player's
//! `adaptiveBitrate.ts`. Lags are milliseconds.

use std::collections::VecDeque;

use crate::time::LocalTime;

const THROUGHPUT_WINDOW_MS: f64 = 2_000.0;
const SETTLE_MS: f64 = 3_000.0;
const RECENT_LAG_WINDOW_MS: f64 = 1_000.0;
const THROUGHPUT_SAFETY: f64 = 0.8;
const INITIAL_UP_HOLD_MS: f64 = 10_000.0;
const MAX_UP_HOLD_MS: f64 = 120_000.0;
const UP_HOLD_DECAY_MS: f64 = 60_000.0;
const FAILED_UP_MS: f64 = 20_000.0;
const RAISE_BLOCK_MS: f64 = 10_000.0;
/// How far the least lag of the recent window may exceed the least lag since
/// the rendition started before it counts as queueing.
const EXCESS_LAG_MS: f64 = 400.0;

/// One rendition of a switching set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rendition {
    pub name: String,
    pub bitrate: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub alt_group: Option<u64>,
}

/// A rendition the ladder can choose, with an estimated bitrate when the
/// catalog does not carry one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rung {
    pub name: String,
    pub bitrate: u64,
    pub height: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DeliverySample {
    pub arrived_at: LocalTime,
    pub bytes: u64,
    pub lag_ms: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchReason {
    Height,
    Raise,
    Congested,
    Calm,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RenditionChoice {
    pub name: String,
    pub reason: SwitchReason,
    pub recent_lag_ms: Option<f64>,
    pub baseline_lag_ms: Option<f64>,
    pub throughput_bps: f64,
}

fn millis(time: LocalTime) -> f64 {
    time.micros() as f64 / 1_000.0
}

fn pixels(rendition: &Rendition) -> Option<u64> {
    let width = rendition.width.filter(|width| *width > 0)?;
    let height = rendition.height.filter(|height| *height > 0)?;
    Some(u64::from(width) * u64::from(height))
}

fn estimate_bitrate(rendition: &Rendition, reference: Option<&Rendition>) -> Option<u64> {
    let reference = reference?;
    let reference_bitrate = reference.bitrate.filter(|bitrate| *bitrate > 0)?;
    let track_pixels = pixels(rendition)?;
    let reference_pixels = pixels(reference)?;
    let bitrate =
        (u128::from(reference_bitrate) * u128::from(track_pixels)) / u128::from(reference_pixels);
    Some(u64::try_from(bitrate).unwrap_or(u64::MAX))
}

pub fn bitrate_ladder(tracks: &[Rendition], current: &Rendition) -> Vec<Rung> {
    let Some(group) = current.alt_group else {
        return Vec::new();
    };
    let set: Vec<&Rendition> = tracks
        .iter()
        .filter(|track| track.alt_group == Some(group))
        .collect();
    let mut reference: Option<&Rendition> = None;
    for track in &set {
        if track.bitrate.is_some() && pixels(track).is_some() {
            reference = match reference {
                Some(existing) if pixels(existing) >= pixels(track) => Some(existing),
                _ => Some(track),
            };
        }
    }
    let mut rungs = Vec::new();
    for track in set {
        let bitrate = match track.bitrate {
            Some(bitrate) => Some(bitrate),
            None => estimate_bitrate(track, reference),
        };
        if let Some(bitrate) = bitrate {
            rungs.push(Rung {
                name: track.name.clone(),
                bitrate,
                height: track.height,
            });
        }
    }
    if rungs.len() > 1 {
        rungs.sort_by_key(|rung| rung.bitrate);
        rungs
    } else {
        Vec::new()
    }
}

pub fn cap_ladder_to_height(ladder: &[Rung], height: Option<u32>) -> Vec<Rung> {
    let Some(height) = height else {
        return ladder.to_vec();
    };
    let fitting = ladder
        .iter()
        .position(|rung| rung.height.is_some_and(|rung_height| rung_height >= height));
    match fitting {
        Some(index) => ladder[..=index].to_vec(),
        None => ladder.to_vec(),
    }
}

pub fn rendition_above_height(
    ladder: &[Rung],
    current: &str,
    height: Option<u32>,
) -> Option<String> {
    let capped = cap_ladder_to_height(ladder, height);
    let in_ladder = ladder.iter().any(|rung| rung.name == current);
    let in_capped = capped.iter().any(|rung| rung.name == current);
    if !in_ladder || in_capped {
        return None;
    }
    capped.last().map(|rung| rung.name.clone())
}

#[derive(Clone, Debug)]
pub struct AdaptiveBitrate {
    samples: VecDeque<DeliverySample>,
    settled_at_ms: f64,
    baseline_lag_ms: Option<f64>,
    calm_since_ms: f64,
    up_hold_ms: f64,
    up_hold_changed_at_ms: f64,
    last_up_at_ms: Option<f64>,
    last_congested_at_ms: Option<f64>,
    ceiling_bitrate: Option<u64>,
}

impl Default for AdaptiveBitrate {
    fn default() -> Self {
        Self {
            samples: VecDeque::new(),
            settled_at_ms: 0.0,
            baseline_lag_ms: None,
            calm_since_ms: 0.0,
            up_hold_ms: INITIAL_UP_HOLD_MS,
            up_hold_changed_at_ms: 0.0,
            last_up_at_ms: None,
            last_congested_at_ms: None,
            ceiling_bitrate: None,
        }
    }
}

impl AdaptiveBitrate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn restart(&mut self, now: LocalTime) {
        self.samples.clear();
        self.settled_at_ms = millis(now) + SETTLE_MS;
        self.baseline_lag_ms = None;
        self.calm_since_ms = self.settled_at_ms;
    }

    pub fn observe(&mut self, sample: DeliverySample) {
        let arrived_at_ms = millis(sample.arrived_at);
        if arrived_at_ms < self.settled_at_ms {
            return;
        }
        self.samples.push_back(sample);
        let horizon = arrived_at_ms - THROUGHPUT_WINDOW_MS.max(RECENT_LAG_WINDOW_MS);
        while self
            .samples
            .front()
            .is_some_and(|oldest| millis(oldest.arrived_at) < horizon)
        {
            self.samples.pop_front();
        }
        if let Some(lag) = sample.lag_ms
            && self.baseline_lag_ms.is_none_or(|baseline| lag < baseline)
        {
            self.baseline_lag_ms = Some(lag);
        }
    }

    fn decide(&mut self, now_ms: f64, ladder: &[Rung], current: &str) -> Option<String> {
        let index = ladder.iter().position(|rung| rung.name == current)?;
        if now_ms < self.settled_at_ms {
            return None;
        }
        if self.congested(now_ms) {
            self.calm_since_ms = now_ms;
            self.last_congested_at_ms = Some(now_ms);
            return self.step_down(now_ms, ladder, index);
        }
        self.relax_up_hold(now_ms);
        if index + 1 < ladder.len() && now_ms - self.calm_since_ms >= self.up_hold_ms {
            self.last_up_at_ms = Some(now_ms);
            return Some(ladder[index + 1].name.clone());
        }
        None
    }

    pub fn decide_under_height(
        &mut self,
        now: LocalTime,
        ladder: &[Rung],
        current: &str,
        height: Option<u32>,
    ) -> Option<RenditionChoice> {
        let capped = cap_ladder_to_height(ladder, height);
        let ceiling_bitrate = capped.last().map(|rung| rung.bitrate);
        let raised = self
            .ceiling_bitrate
            .zip(ceiling_bitrate)
            .is_some_and(|(previous, ceiling)| ceiling > previous);
        self.ceiling_bitrate = ceiling_bitrate;
        let now_ms = millis(now);
        let measure = self.measure(now_ms);
        let choose = |name: String, reason: SwitchReason, measure: Measure| RenditionChoice {
            name,
            reason,
            recent_lag_ms: measure.recent_lag_ms,
            baseline_lag_ms: measure.baseline_lag_ms,
            throughput_bps: measure.throughput_bps,
        };
        if let Some(above) = rendition_above_height(ladder, current, height) {
            return Some(choose(above, SwitchReason::Height, measure));
        }
        let raised_to = if raised {
            self.raise_to(now_ms, &capped, current)
        } else {
            None
        };
        if let Some(raised_to) = raised_to {
            return Some(choose(raised_to, SwitchReason::Raise, measure));
        }
        let decided = self.decide(now_ms, &capped, current)?;
        let reason = if self.last_congested_at_ms == Some(now_ms) {
            SwitchReason::Congested
        } else {
            SwitchReason::Calm
        };
        Some(choose(decided, reason, measure))
    }

    fn measure(&self, now_ms: f64) -> Measure {
        Measure {
            recent_lag_ms: self.recent_lag_ms(now_ms),
            baseline_lag_ms: self.baseline_lag_ms,
            throughput_bps: self.throughput_bps(now_ms),
        }
    }

    fn raise_to(&mut self, now_ms: f64, ladder: &[Rung], current: &str) -> Option<String> {
        let index = ladder.iter().position(|rung| rung.name == current)?;
        let top = ladder.last()?;
        let congested_recently = self
            .last_congested_at_ms
            .is_some_and(|last| now_ms - last < RAISE_BLOCK_MS);
        if index == ladder.len() - 1 || congested_recently {
            return None;
        }
        self.last_up_at_ms = Some(now_ms);
        Some(top.name.clone())
    }

    fn relax_up_hold(&mut self, now_ms: f64) {
        let calm_from_ms = self
            .last_congested_at_ms
            .unwrap_or(0.0)
            .max(self.up_hold_changed_at_ms);
        if self.up_hold_ms > INITIAL_UP_HOLD_MS && now_ms - calm_from_ms >= UP_HOLD_DECAY_MS {
            self.up_hold_ms = (self.up_hold_ms / 2.0).max(INITIAL_UP_HOLD_MS);
            self.up_hold_changed_at_ms = now_ms;
        }
    }

    fn congested(&self, now_ms: f64) -> bool {
        let Some(baseline) = self.baseline_lag_ms else {
            return false;
        };
        self.recent_lag_ms(now_ms)
            .is_some_and(|recent| recent - baseline > EXCESS_LAG_MS)
    }

    fn recent_lag_ms(&self, now_ms: f64) -> Option<f64> {
        self.samples
            .iter()
            .filter(|sample| {
                millis(sample.arrived_at) >= now_ms - RECENT_LAG_WINDOW_MS
                    && sample.lag_ms.is_some()
            })
            .filter_map(|sample| sample.lag_ms)
            .reduce(f64::min)
    }

    fn step_down(&mut self, now_ms: f64, ladder: &[Rung], index: usize) -> Option<String> {
        if index == 0 {
            return None;
        }
        if self
            .last_up_at_ms
            .is_some_and(|last| now_ms - last < FAILED_UP_MS)
        {
            self.up_hold_ms = (self.up_hold_ms * 2.0).min(MAX_UP_HOLD_MS);
            self.up_hold_changed_at_ms = now_ms;
        }
        self.last_up_at_ms = None;
        let fits = THROUGHPUT_SAFETY * self.throughput_bps(now_ms);
        let mut target = 0;
        for candidate in (1..index).rev() {
            if ladder[candidate].bitrate as f64 <= fits {
                target = candidate;
                break;
            }
        }
        Some(ladder[target].name.clone())
    }

    fn throughput_bps(&self, now_ms: f64) -> f64 {
        let bytes: u64 = self
            .samples
            .iter()
            .filter(|sample| millis(sample.arrived_at) >= now_ms - THROUGHPUT_WINDOW_MS)
            .map(|sample| sample.bytes)
            .sum();
        (bytes as f64 * 8.0 * 1_000.0) / THROUGHPUT_WINDOW_MS
    }
}

#[derive(Clone, Copy)]
struct Measure {
    recent_lag_ms: Option<f64>,
    baseline_lag_ms: Option<f64>,
    throughput_bps: f64,
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn rung(name: &str, bitrate: u64) -> Rung {
        Rung {
            name: name.to_string(),
            bitrate,
            height: None,
        }
    }

    fn ladder() -> Vec<Rung> {
        vec![
            rung("video_360p", 700_000),
            rung("video_480p", 1_200_000),
            rung("video_720p", 2_500_000),
            rung("video", 6_000_000),
        ]
    }

    fn tall_ladder() -> Vec<Rung> {
        vec![
            Rung {
                height: Some(360),
                ..rung("video_360p", 700_000)
            },
            Rung {
                height: Some(480),
                ..rung("video_480p", 1_200_000)
            },
            Rung {
                height: Some(720),
                ..rung("video_720p", 2_500_000)
            },
            Rung {
                height: Some(1080),
                ..rung("video", 6_000_000)
            },
        ]
    }

    const FRAME_MS: f64 = 33.0;
    const SETTLE_MS: f64 = 3_000.0;

    fn track(name: &str, height: u32, bitrate: Option<u64>) -> Rendition {
        Rendition {
            name: name.to_string(),
            bitrate,
            width: Some((height * 16) / 9),
            height: Some(height),
            alt_group: Some(1),
        }
    }

    fn at(ms: f64) -> LocalTime {
        LocalTime::from_micros((ms * 1_000.0).round() as i64)
    }

    fn deliver(
        abr: &mut AdaptiveBitrate,
        from_ms: f64,
        to_ms: f64,
        bytes_per_frame: u64,
        lag_ms: impl Fn(f64) -> f64,
    ) {
        let mut at_ms = from_ms;
        while at_ms < to_ms {
            abr.observe(DeliverySample {
                arrived_at: at(at_ms),
                bytes: bytes_per_frame,
                lag_ms: Some(lag_ms(at_ms)),
            });
            at_ms += FRAME_MS;
        }
    }

    fn congest(abr: &mut AdaptiveBitrate, from_ms: f64, to_ms: f64) {
        deliver(abr, from_ms, from_ms + 1_000.0, 4_000, |_| 100.0);
        deliver(abr, from_ms + 1_000.0, to_ms, 4_000, |_| 1_100.0);
    }

    #[test]
    fn the_ladder_estimates_the_source_bitrate_from_its_pixels_and_the_largest_known_rendition() {
        // Arrange
        let source = track("video", 1080, None);
        let tracks = [
            source.clone(),
            track("video_720p", 720, Some(2_500_000)),
            track("video_360p", 360, Some(700_000)),
        ];

        // Act
        let ladder = bitrate_ladder(&tracks, &source);

        // Assert
        let names: Vec<&str> = ladder.iter().map(|rung| rung.name.as_str()).collect();
        assert_eq!(names, ["video_360p", "video_720p", "video"]);
        assert!((ladder[2].bitrate as f64 - 2_500_000.0 * 2.25).abs() < 1.0);
    }

    #[test]
    fn a_switching_set_without_any_known_bitrate_has_no_ladder() {
        // Arrange
        let source = track("video", 1080, None);

        // Act / Assert
        assert!(
            bitrate_ladder(&[source.clone(), track("video_720p", 720, None)], &source).is_empty()
        );
    }

    #[test]
    fn a_track_outside_any_switching_set_has_no_ladder() {
        // Arrange
        let lone = Rendition {
            alt_group: None,
            ..track("video", 1080, Some(6_000_000))
        };

        // Act / Assert
        assert!(
            bitrate_ladder(
                &[lone.clone(), track("video_720p", 720, Some(2_500_000))],
                &lone
            )
            .is_empty()
        );
    }

    #[test]
    fn a_rising_lag_steps_down_to_the_highest_rendition_the_measured_throughput_fits() {
        // Arrange
        let mut abr = AdaptiveBitrate::new();
        abr.restart(at(0.0));
        deliver(&mut abr, SETTLE_MS, 6_000.0, 7_000, |_| 100.0);
        deliver(&mut abr, 6_000.0, 8_000.0, 7_000, |at| {
            100.0 + (at - 6_000.0) / 2.0
        });

        // Act
        let choice = abr.decide(8_000.0, &ladder(), "video");

        // Assert
        assert_eq!(choice.as_deref(), Some("video_480p"));
    }

    #[test]
    fn a_publisher_sending_nothing_while_its_picture_stands_still_does_not_step_down() {
        // Arrange
        let mut abr = AdaptiveBitrate::new();
        abr.restart(at(0.0));
        deliver(&mut abr, SETTLE_MS, 6_000.0, 3_000, |_| 100.0);
        abr.observe(DeliverySample {
            arrived_at: at(9_000.0),
            bytes: 30_000,
            lag_ms: Some(100.0),
        });

        // Act
        let choice = abr.decide(9_000.0, &ladder(), "video_720p");

        // Assert
        assert_eq!(choice, None);
    }

    #[test]
    fn objects_held_up_on_the_path_step_down_once_they_arrive() {
        // Arrange
        let mut abr = AdaptiveBitrate::new();
        abr.restart(at(0.0));
        deliver(&mut abr, SETTLE_MS, 6_000.0, 3_000, |_| 100.0);
        deliver(&mut abr, 7_500.0, 8_600.0, 3_000, |_| 1_600.0);

        // Act
        let choice = abr.decide(8_600.0, &ladder(), "video_720p");

        // Assert
        assert_eq!(choice.as_deref(), Some("video_360p"));
    }

    #[test]
    fn a_single_late_keyframe_is_not_taken_for_congestion() {
        // Arrange
        let mut abr = AdaptiveBitrate::new();
        abr.restart(at(0.0));
        deliver(&mut abr, SETTLE_MS, 6_000.0, 6_000, |at| {
            if at > 5_500.0 && at < 5_600.0 {
                900.0
            } else {
                100.0
            }
        });

        // Act / Assert
        assert_eq!(abr.decide(6_000.0, &ladder(), "video"), None);
    }

    #[test]
    fn a_calm_spell_steps_up_one_rendition() {
        // Arrange
        let mut abr = AdaptiveBitrate::new();
        abr.restart(at(0.0));
        deliver(&mut abr, SETTLE_MS, SETTLE_MS + 10_000.0, 4_000, |_| 100.0);

        // Act
        let choice = abr.decide(SETTLE_MS + 10_000.0, &ladder(), "video_360p");

        // Assert
        assert_eq!(choice.as_deref(), Some("video_480p"));
    }

    #[test]
    fn nothing_is_decided_while_the_new_rendition_settles() {
        // Arrange
        let mut abr = AdaptiveBitrate::new();
        abr.restart(at(0.0));

        // Act / Assert
        assert_eq!(abr.decide(SETTLE_MS - 1.0, &ladder(), "video"), None);
    }

    #[test]
    fn a_step_up_that_has_to_step_down_again_doubles_the_calm_spell_before_the_next_one() {
        // Arrange
        let mut abr = AdaptiveBitrate::new();
        abr.restart(at(0.0));
        deliver(&mut abr, SETTLE_MS, 13_000.0, 4_000, |_| 100.0);
        abr.decide(13_000.0, &ladder(), "video_360p");
        abr.restart(at(13_000.0));
        congest(&mut abr, 16_000.0, 18_000.0);
        abr.decide(18_000.0, &ladder(), "video_480p");
        abr.restart(at(18_000.0));
        deliver(&mut abr, 21_000.0, 41_000.0, 4_000, |_| 100.0);

        // Act
        let early = abr.decide(31_000.0 + 1.0, &ladder(), "video_360p");
        let late = abr.decide(41_000.0, &ladder(), "video_360p");

        // Assert: the spell is 20 s from the restart's settling at 21 s
        assert_eq!(early, None);
        assert_eq!(late.as_deref(), Some("video_480p"));
    }

    #[test]
    fn a_picture_shown_500_pixels_tall_caps_the_ladder_at_the_first_rendition_that_tall() {
        // Arrange
        let tall = vec![
            Rung {
                height: Some(480),
                ..rung("camera_480p", 200_000)
            },
            Rung {
                height: Some(720),
                ..rung("camera_720p", 500_000)
            },
            Rung {
                height: Some(1080),
                ..rung("camera_1080p", 1_000_000)
            },
        ];

        // Act / Assert
        let capped = cap_ladder_to_height(&tall, Some(500));
        let names: Vec<&str> = capped.iter().map(|rung| rung.name.as_str()).collect();
        assert_eq!(names, ["camera_480p", "camera_720p"]);
        assert_eq!(cap_ladder_to_height(&tall, Some(2_000)), tall);
        assert_eq!(cap_ladder_to_height(&tall, None), tall);
    }

    #[test]
    fn a_raised_ceiling_jumps_to_the_top_rendition_at_once() {
        // Arrange
        let mut abr = AdaptiveBitrate::new();
        abr.restart(at(0.0));
        deliver(&mut abr, SETTLE_MS, 5_000.0, 4_000, |_| 100.0);

        // Act / Assert
        assert_eq!(
            abr.raise_to(5_000.0, &ladder(), "video_360p").as_deref(),
            Some("video")
        );
    }

    #[test]
    fn a_raised_ceiling_waits_while_the_path_was_congested_recently() {
        // Arrange
        let mut abr = AdaptiveBitrate::new();
        abr.restart(at(0.0));
        congest(&mut abr, SETTLE_MS, 5_000.0);
        abr.decide(5_000.0, &ladder(), "video_480p");

        // Act / Assert
        assert_eq!(abr.raise_to(6_000.0, &ladder(), "video_360p"), None);
        assert_eq!(
            abr.raise_to(15_000.0, &ladder(), "video_360p").as_deref(),
            Some("video")
        );
    }

    #[test]
    fn a_minute_without_congestion_halves_a_lengthened_calm_spell_again() {
        // Arrange
        let mut abr = AdaptiveBitrate::new();
        abr.restart(at(0.0));
        deliver(&mut abr, SETTLE_MS, 13_000.0, 4_000, |_| 100.0);
        abr.decide(13_000.0, &ladder(), "video_360p");
        abr.restart(at(13_000.0));
        congest(&mut abr, 16_000.0, 18_000.0);
        abr.decide(18_000.0, &ladder(), "video_480p");
        abr.decide(78_000.0, &ladder(), "video");
        abr.restart(at(78_000.0));

        // Act
        let choice = abr.decide(91_000.0, &ladder(), "video_720p");

        // Assert
        assert_eq!(choice.as_deref(), Some("video"));
    }

    #[test]
    fn a_rendition_taller_than_the_picture_needs_gives_way_to_the_top_of_the_capped_ladder() {
        // Arrange
        let tall = tall_ladder();

        // Act / Assert
        assert_eq!(
            rendition_above_height(&tall, "video", Some(400)).as_deref(),
            Some("video_480p")
        );
        assert_eq!(rendition_above_height(&tall, "video_480p", Some(400)), None);
        assert_eq!(rendition_above_height(&tall, "video", None), None);
        assert_eq!(rendition_above_height(&tall, "other", Some(400)), None);
    }

    #[test]
    fn a_picture_shrunk_below_the_playing_rendition_steps_down_at_once() {
        // Arrange
        let mut abr = AdaptiveBitrate::new();
        abr.restart(at(0.0));

        // Act
        let choice = abr.decide_under_height(at(1_000.0), &tall_ladder(), "video", Some(400));

        // Assert
        let choice = choice.expect("height choice");
        assert_eq!(choice.name, "video_480p");
        assert_eq!(choice.reason, SwitchReason::Height);
    }

    #[test]
    fn a_calm_path_steps_up_no_higher_than_the_picture_needs() {
        // Arrange
        let mut abr = AdaptiveBitrate::new();
        abr.restart(at(0.0));
        deliver(&mut abr, SETTLE_MS, 13_000.0, 4_000, |_| 100.0);

        // Act
        let from_below =
            abr.decide_under_height(at(13_000.0), &tall_ladder(), "video_360p", Some(400));
        let at_cap = abr.decide_under_height(at(13_000.0), &tall_ladder(), "video_480p", Some(400));

        // Assert
        let from_below = from_below.expect("calm step up");
        assert_eq!(from_below.name, "video_480p");
        assert_eq!(from_below.reason, SwitchReason::Calm);
        assert_eq!(at_cap, None);
    }

    #[test]
    fn a_picture_grown_taller_raises_to_the_top_of_the_new_cap_at_once() {
        // Arrange
        let mut abr = AdaptiveBitrate::new();
        abr.restart(at(0.0));
        deliver(&mut abr, SETTLE_MS, 5_000.0, 4_000, |_| 100.0);
        abr.decide_under_height(at(5_000.0), &tall_ladder(), "video_480p", Some(400));

        // Act
        let choice =
            abr.decide_under_height(at(5_500.0), &tall_ladder(), "video_480p", Some(1_000));

        // Assert
        let choice = choice.expect("raise choice");
        assert_eq!(choice.name, "video");
        assert_eq!(choice.reason, SwitchReason::Raise);
    }

    #[test]
    fn a_step_down_for_congestion_carries_the_lag_and_throughput_it_was_decided_on() {
        // Arrange
        let mut abr = AdaptiveBitrate::new();
        abr.restart(at(0.0));
        congest(&mut abr, SETTLE_MS, 5_000.0);

        // Act
        let choice = abr
            .decide_under_height(at(5_000.0), &tall_ladder(), "video_720p", None)
            .expect("congested choice");

        // Assert
        assert_eq!(choice.name, "video_360p");
        assert_eq!(choice.reason, SwitchReason::Congested);
        assert_eq!(choice.recent_lag_ms, Some(1_100.0));
        assert_eq!(choice.baseline_lag_ms, Some(100.0));
        let expected = 4_000.0 * 8.0 * (1_000.0 / FRAME_MS);
        assert!((choice.throughput_bps - expected).abs() < 50_000.0);
    }

    fn ladder_strategy() -> impl Strategy<Value = Vec<Rung>> {
        (1usize..6).prop_flat_map(|len| {
            proptest::collection::vec(1u64..10_000_000u64, len).prop_map(|bitrates| {
                let mut sorted = bitrates;
                sorted.sort_unstable();
                sorted
                    .into_iter()
                    .enumerate()
                    .map(|(index, bitrate)| Rung {
                        name: format!("rung_{index}"),
                        bitrate: bitrate + index as u64,
                        height: Some(240 + index as u32 * 120),
                    })
                    .collect()
            })
        })
    }

    fn action_strategy() -> impl Strategy<Value = Action> {
        prop_oneof![
            (
                0.0f64..3_000.0,
                0u64..20_000,
                prop::option::of(-100.0f64..3_000.0)
            )
                .prop_map(|(gap, bytes, lag_ms)| Action::Observe {
                    gap_ms: gap,
                    bytes,
                    lag_ms,
                }),
            (0.0f64..5_000.0, 0usize..6).prop_map(|(gap, current)| Action::Decide {
                gap_ms: gap,
                current
            }),
            (0.0f64..5_000.0, 0usize..6, prop::option::of(200u32..1_200)).prop_map(
                |(gap, current, height)| Action::DecideUnderHeight {
                    gap_ms: gap,
                    current,
                    height,
                }
            ),
            (0.0f64..5_000.0, 0usize..6).prop_map(|(gap, current)| Action::RaiseTo {
                gap_ms: gap,
                current
            }),
            (0.0f64..1_000.0).prop_map(|gap_ms| Action::Restart { gap_ms }),
        ]
    }

    #[derive(Clone, Debug)]
    enum Action {
        Observe {
            gap_ms: f64,
            bytes: u64,
            lag_ms: Option<f64>,
        },
        Decide {
            gap_ms: f64,
            current: usize,
        },
        DecideUnderHeight {
            gap_ms: f64,
            current: usize,
            height: Option<u32>,
        },
        RaiseTo {
            gap_ms: f64,
            current: usize,
        },
        Restart {
            gap_ms: f64,
        },
    }

    proptest! {
        #[test]
        fn adaptive_bitrate_only_ever_names_a_rung_of_the_ladder(
            ladder in ladder_strategy(),
            actions in proptest::collection::vec(action_strategy(), 1..80),
        ) {
            // Arrange
            let mut abr = AdaptiveBitrate::new();
            abr.restart(at(0.0));
            let mut now_ms = 0.0f64;
            let names: Vec<String> = ladder.iter().map(|rung| rung.name.clone()).collect();

            for action in actions {
                // Act
                match action {
                    Action::Observe { gap_ms, bytes, lag_ms } => {
                        now_ms += gap_ms;
                        abr.observe(DeliverySample { arrived_at: at(now_ms), bytes, lag_ms });
                    }
                    Action::Decide { gap_ms, current } => {
                        now_ms += gap_ms;
                        if let Some(name) = abr.decide(now_ms, &ladder, &names[current % names.len()]) {
                            prop_assert!(names.contains(&name));
                        }
                    }
                    Action::DecideUnderHeight { gap_ms, current, height } => {
                        now_ms += gap_ms;
                        if let Some(choice) = abr.decide_under_height(
                            at(now_ms),
                            &ladder,
                            &names[current % names.len()],
                            height,
                        ) {
                            prop_assert!(names.contains(&choice.name));
                        }
                    }
                    Action::RaiseTo { gap_ms, current } => {
                        now_ms += gap_ms;
                        if let Some(name) = abr.raise_to(now_ms, &ladder, &names[current % names.len()]) {
                            prop_assert!(names.contains(&name));
                        }
                    }
                    Action::Restart { gap_ms } => {
                        now_ms += gap_ms;
                        abr.restart(at(now_ms));
                    }
                }
            }
        }
    }
}

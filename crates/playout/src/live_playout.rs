use std::time::Duration;

use crate::audio_buffer::{
    AudioBuffer, AudioChunk, AudioFormat, CheckedChunk, MAX_CATCH_UP_MICROS,
};
use crate::clock::Clock;
use crate::jitter_buffer::{BufferPolicy, JitterBuffer, MediaKind};
use crate::stats::PlayoutStats;
use crate::time::{CaptureTime, LocalTime};

const WARMUP_MICROS: i64 = 400_000;
const CATCH_UP_RATE: f64 = 1.1;
const CATCH_UP_EXCESS_MICROS: i64 = 20_000;
const OPENING_AUDIO_SPREAD_MICROS: i64 = 150_000;

/// When a video frame should be shown, or that it has no clock yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoDue {
    At(LocalTime),
    /// Decode it, do not show it: its time passed and a newer frame was shown,
    /// or playback is paused.
    Late,
    /// No clock yet: ask again once `warm_at` passed.
    WarmingUp {
        warm_at: LocalTime,
    },
}

/// What warm-up keeps of the video that arrived. Arrivals come in local time
/// order.
#[derive(Clone, Copy)]
struct HeldVideo {
    newest_capture: CaptureTime,
    last_arrival: LocalTime,
    longest_gap_micros: i64,
}

impl HeldVideo {
    fn with(held: Option<Self>, capture: CaptureTime, arrived_at: LocalTime) -> Self {
        match held {
            Some(held) => Self {
                newest_capture: held.newest_capture.max(capture),
                last_arrival: arrived_at,
                longest_gap_micros: held.longest_gap_micros.max(arrived_at - held.last_arrival),
            },
            None => Self {
                newest_capture: capture,
                last_arrival: arrived_at,
                longest_gap_micros: 0,
            },
        }
    }
}

enum Phase {
    WarmingUp {
        started_at: Option<LocalTime>,
        video: Option<HeldVideo>,
    },
    Running {
        clock: Clock,
    },
    Paused {
        clock: Option<Clock>,
        had_audio: bool,
    },
}

impl Default for Phase {
    /// A warm-up that has not started.
    fn default() -> Self {
        Phase::WarmingUp {
            started_at: None,
            video: None,
        }
    }
}

/// The shared live player's timing decisions: one clock offset, a jitter
/// buffer, and the pulled audio buffer.
///
/// The caller renders audio at the current chunk's sample rate and channel
/// count (see [`LivePlayout::audio_format`]); a chunk with a different format
/// restarts the audio buffer.
pub struct LivePlayout {
    jitter: JitterBuffer,
    state: Phase,
    audio: AudioBuffer,
    newest_video: Option<CaptureTime>,
    audio_chunk_micros: i64,
    audio_silent: bool,
    soundless: bool,
    output_latency_micros: i64,
    video_position: Option<(CaptureTime, LocalTime)>,
    newest_shown_video: Option<CaptureTime>,
    last_now: LocalTime,
    clock_shed_micros: i64,
    late_video: u32,
    dropped_video: u32,
}

impl Default for LivePlayout {
    fn default() -> Self {
        Self::new(BufferPolicy::default())
    }
}

impl LivePlayout {
    pub fn new(policy: BufferPolicy) -> Self {
        Self {
            jitter: JitterBuffer::new(policy),
            state: Phase::default(),
            audio: AudioBuffer::new(i64::try_from(policy.minimum.as_micros()).unwrap_or(i64::MAX)),
            newest_video: None,
            audio_chunk_micros: 0,
            audio_silent: false,
            soundless: true,
            output_latency_micros: 0,
            video_position: None,
            newest_shown_video: None,
            last_now: LocalTime::default(),
            clock_shed_micros: 0,
            late_video: 0,
            dropped_video: 0,
        }
    }

    /// The device's output latency, the time between rendering a sample and
    /// hearing it.
    pub fn set_output_latency(&mut self, latency: Duration) {
        self.output_latency_micros = i64::try_from(latency.as_micros()).unwrap_or(i64::MAX);
    }

    /// The format the next `render_audio` call must use.
    pub fn audio_format(&self) -> Option<AudioFormat> {
        self.audio.format()
    }

    /// Records a video frame arriving at `now` for the jitter buffer and clock.
    pub fn video_arrived(&mut self, capture: CaptureTime, now: LocalTime) {
        self.last_now = now;
        if matches!(&self.state, Phase::Paused { .. }) {
            return;
        }
        if let Some(warm_at) = self.warm_at()
            && now >= warm_at
        {
            self.open_clock(None, warm_at);
        }
        if let Phase::WarmingUp { started_at, video } = &mut self.state {
            started_at.get_or_insert(now);
            *video = Some(HeldVideo::with(*video, capture, now));
            return;
        }
        self.arrived_video_running(capture, now);
    }

    /// Records an audio chunk and its arrival at `now`; this is the only call
    /// that records audio arrivals.
    pub fn push_audio(&mut self, capture: CaptureTime, chunk: AudioChunk, now: LocalTime) {
        self.last_now = now;
        if matches!(&self.state, Phase::Paused { .. }) {
            return;
        }
        let Some(chunk) = CheckedChunk::new(chunk) else {
            return;
        };
        self.audio_chunk_micros = chunk.duration_micros;
        if let Some(warm_at) = self.warm_at()
            && now >= warm_at
        {
            // Without held video this leaves the clock closed.
            self.open_clock(None, warm_at);
        }
        if matches!(&self.state, Phase::Running { .. }) {
            self.push_audio_running(capture, chunk, now);
        } else {
            self.open_clock(Some((capture, chunk)), now);
        }
    }

    /// Fills all of `out` (interleaved). `heard_at` is when its first sample
    /// reaches the speaker.
    pub fn render_audio(&mut self, out: &mut [f32], heard_at: LocalTime) {
        let Some(mut clock) = self.running_clock() else {
            out.fill(0.0);
            return;
        };
        self.audio.render(out, heard_at, &mut clock);
        self.set_running_clock(clock);
    }

    pub fn video_due(&mut self, capture: CaptureTime, now: LocalTime) -> VideoDue {
        self.last_now = now;
        if matches!(&self.state, Phase::Paused { .. }) {
            return VideoDue::Late;
        }
        if matches!(&self.state, Phase::WarmingUp { .. }) {
            if let Some(warm_at) = self.warm_at() {
                if now < warm_at {
                    return VideoDue::WarmingUp { warm_at };
                }
                self.open_clock(None, warm_at);
            } else {
                if let Phase::WarmingUp { started_at, .. } = &mut self.state {
                    started_at.get_or_insert(now);
                }
                return VideoDue::WarmingUp {
                    warm_at: now.plus_micros(WARMUP_MICROS),
                };
            }
            if matches!(&self.state, Phase::WarmingUp { .. }) {
                return VideoDue::WarmingUp {
                    warm_at: now.plus_micros(WARMUP_MICROS),
                };
            }
        }
        let Some(mut clock) = self.running_clock() else {
            return VideoDue::Late;
        };
        let due = clock.due_at(capture);
        if due >= now {
            return self.show_video(capture, due);
        }
        if self.audio.audio_active(now) {
            self.late_video = self.late_video.saturating_add(1);
            if self
                .newest_shown_video
                .is_some_and(|shown| capture <= shown)
            {
                self.dropped_video = self.dropped_video.saturating_add(1);
                return VideoDue::Late;
            }
            return self.show_video(capture, now);
        }
        let drift = now.micros().saturating_sub(due.micros());
        if drift > 0 {
            clock.shift_micros(drift);
            self.set_running_clock(clock);
        }
        self.show_video(capture, now)
    }

    fn show_video(&mut self, capture: CaptureTime, at: LocalTime) -> VideoDue {
        self.newest_shown_video = self.newest_shown_video.max(Some(capture));
        self.video_position = Some((capture, at));
        VideoDue::At(at)
    }

    pub fn set_paused(&mut self, paused: bool) {
        let paused_now = matches!(&self.state, Phase::Paused { .. });
        if paused_now == paused {
            return;
        }
        if paused {
            let (clock, had_audio) = match std::mem::take(&mut self.state) {
                Phase::Running { clock } => (Some(clock), self.audio.newest_capture().is_some()),
                Phase::WarmingUp { .. } | Phase::Paused { .. } => (None, false),
            };
            self.audio.flush();
            self.state = Phase::Paused { clock, had_audio };
        } else if let Phase::Paused { clock, had_audio } = std::mem::take(&mut self.state) {
            if had_audio {
                self.forget_audio();
            } else if let Some(clock) = clock {
                self.state = Phase::Running { clock };
            }
        }
    }

    pub fn reset(&mut self) {
        self.audio.flush();
        self.jitter.reset();
        self.newest_video = None;
        self.audio_silent = false;
        self.soundless = true;
        self.video_position = None;
        self.newest_shown_video = None;
        self.state = if matches!(&self.state, Phase::Paused { .. }) {
            Phase::Paused {
                clock: None,
                had_audio: false,
            }
        } else {
            Phase::default()
        };
    }

    pub fn stats(&self) -> PlayoutStats {
        let buffer = self
            .running_clock()
            .zip(self.jitter.fastest_delay_micros(None))
            .map(|(clock, fastest)| {
                Duration::from_micros(clock.offset_micros().saturating_sub(fastest).max(0) as u64)
            });
        let target_buffer = Duration::from_micros(
            self.target_micros_for(self.audio.audio_active(self.last_now), None)
                .max(0) as u64,
        );
        let av_offset = match (self.video_position, self.audio.position()) {
            (Some((video_capture, video_at)), Some((audio_capture, audio_at))) => {
                let video_position = video_capture
                    .micros()
                    .saturating_add(self.last_now - video_at);
                let audio_position = audio_capture
                    .micros()
                    .saturating_add(self.last_now - audio_at);
                Some(video_position.saturating_sub(audio_position))
            }
            _ => None,
        };
        PlayoutStats {
            buffer,
            target_buffer,
            av_offset,
            audio_breaks: self.audio.breaks(),
            concealed: Duration::from_micros(self.audio.concealed_micros().max(0) as u64),
            late_video: self.late_video,
            dropped_video: self.dropped_video,
            shed: Duration::from_micros(
                (self
                    .clock_shed_micros
                    .saturating_add(self.audio.shed_micros()))
                .max(0) as u64,
            ),
        }
    }

    fn warm_at(&self) -> Option<LocalTime> {
        match &self.state {
            Phase::WarmingUp {
                started_at: Some(start),
                ..
            } => Some(start.plus_micros(WARMUP_MICROS)),
            _ => None,
        }
    }

    fn running_clock(&self) -> Option<Clock> {
        match &self.state {
            Phase::Running { clock } => Some(*clock),
            _ => None,
        }
    }

    fn set_running_clock(&mut self, clock: Clock) {
        if let Phase::Running { clock: slot } = &mut self.state {
            *slot = clock;
        }
    }

    fn forget_audio(&mut self) {
        self.audio_silent = false;
        self.soundless = true;
    }

    /// Ends a warm-up: opens the clock on the newest of the held video and
    /// `audio`, which arrives at `now`. With neither, the warm-up starts over.
    fn open_clock(&mut self, audio: Option<(CaptureTime, CheckedChunk)>, now: LocalTime) {
        let phase = std::mem::take(&mut self.state);
        let Phase::WarmingUp { video, .. } = phase else {
            self.state = phase;
            return;
        };
        let audio_live_edge = audio.as_ref().map(|(capture, chunk)| {
            if chunk.silent {
                CaptureTime::from_micros(capture.micros().saturating_add(chunk.duration_micros))
            } else {
                *capture
            }
        });
        let Some(live_edge) = video.map(|video| video.newest_capture).max(audio_live_edge) else {
            return;
        };
        let held_spread = opening_spread_micros(video, audio.as_ref().map(|(_, chunk)| chunk), now);
        // Audio alone opens with a margin for the arrival jitter still unknown.
        let spread = if video.is_none() {
            held_spread.max(OPENING_AUDIO_SPREAD_MICROS)
        } else {
            held_spread
        };
        let target = self.target_micros_for(audio.is_some(), Some(spread));
        let mut clock = Clock::from_origin(live_edge, now.plus_micros(target));
        if let Some((capture, chunk)) = audio {
            let heard_from = now.plus_micros(self.output_latency_micros);
            if clock.due_at(capture) >= heard_from {
                if chunk.silent {
                    self.handle_silent_running(capture, &chunk, now, &mut clock);
                } else {
                    self.handle_decoded_running(capture, &chunk, now, false, &mut clock);
                }
            }
        }
        self.state = Phase::Running { clock };
    }

    fn push_audio_running(&mut self, capture: CaptureTime, chunk: CheckedChunk, now: LocalTime) {
        let Some(mut clock) = self.running_clock() else {
            return;
        };
        if chunk.silent {
            self.handle_silent_running(capture, &chunk, now, &mut clock);
        } else {
            self.handle_decoded_running(capture, &chunk, now, true, &mut clock);
        }
        self.set_running_clock(clock);
    }

    fn handle_decoded_running(
        &mut self,
        capture: CaptureTime,
        chunk: &CheckedChunk,
        now: LocalTime,
        observe: bool,
        clock: &mut Clock,
    ) {
        if !self.audio.accept(capture, chunk.format) {
            return;
        }
        let held_back = self.audio_silent;
        self.audio_silent = false;
        self.soundless = false;
        let excess = self.excess_micros(now, clock).unwrap_or(0);
        if excess > MAX_CATCH_UP_MICROS {
            let dropped = self.audio.shed_front(excess);
            if dropped > 0 {
                clock.shift_micros(-dropped);
            }
        }
        let excess = self.excess_micros(now, clock).unwrap_or(0);
        let rate = if excess > CATCH_UP_EXCESS_MICROS {
            CATCH_UP_RATE
        } else if excess < -CATCH_UP_EXCESS_MICROS {
            1.0 / CATCH_UP_RATE
        } else {
            1.0
        };
        self.audio.set_compression_rate(rate);
        self.audio.push_decoded(capture, chunk, held_back, clock);
        if observe && !held_back {
            self.jitter.observe(MediaKind::Audio, capture, now);
        }
    }

    fn handle_silent_running(
        &mut self,
        capture: CaptureTime,
        chunk: &CheckedChunk,
        now: LocalTime,
        clock: &mut Clock,
    ) {
        let previous = self.audio.newest_capture();
        if !self.audio.accept(capture, chunk.format) {
            return;
        }
        if self.soundless {
            let due = clock.due_at(capture);
            let short = now
                .micros()
                .saturating_add(self.output_latency_micros)
                .saturating_sub(due.micros());
            if short > 0 {
                clock.shift_micros(short);
            }
        }
        self.jitter.observe(
            MediaKind::Audio,
            capture,
            now.plus_micros(-self.audio_chunk_micros),
        );
        if let Some(previous) = previous {
            let silent_micros = capture - previous;
            let excess = self.excess_micros(now, clock).unwrap_or(0);
            let shed = silent_micros.min(self.clock_catch_up_micros(excess, silent_micros));
            self.shed_clock(shed, clock);
        }
        self.audio_silent = true;
        // Once silence plays, a buffer short of its target grows without a sound.
        if self.audio.is_silent() {
            let excess = self.excess_micros(now, clock).unwrap_or(0);
            if excess < -CATCH_UP_EXCESS_MICROS {
                clock.shift_micros(-excess);
            }
        }
        self.audio.push_silence(capture, clock);
    }

    fn arrived_video_running(&mut self, capture: CaptureTime, now: LocalTime) {
        let Some(mut clock) = self.running_clock() else {
            return;
        };
        self.jitter.observe(MediaKind::Video, capture, now);
        let previous = self.newest_video;
        // Reordered frames are still shown, so `video_due` counts the dropped ones.
        if previous.is_some_and(|newest| capture <= newest) {
            return;
        }
        self.newest_video = Some(capture);
        let advanced = previous
            .map(|previous| capture - previous)
            .unwrap_or(0)
            .max(0);
        if !self.audio.audio_active(now) {
            let excess = self.excess_micros(now, &clock).unwrap_or(0);
            let shed = self.clock_catch_up_micros(excess, advanced);
            self.shed_clock(shed, &mut clock);
        }
        self.set_running_clock(clock);
    }

    fn shed_clock(&mut self, shed_micros: i64, clock: &mut Clock) {
        if shed_micros > 0 {
            clock.shift_micros(-shed_micros);
            self.clock_shed_micros = self.clock_shed_micros.saturating_add(shed_micros);
        }
    }

    fn buffer_micros(&self, clock: &Clock) -> Option<i64> {
        let fastest = self.jitter.fastest_delay_micros(None)?;
        Some(clock.offset_micros().saturating_sub(fastest))
    }

    /// How far playback is heading past the target: the clock's buffer, plus
    /// the stretch or compression of sound that the clock has yet to take,
    /// minus the target. Without that second term a deep queue is stretched
    /// chunk after chunk until it holds far more than it was short of.
    fn excess_micros(&self, now: LocalTime, clock: &Clock) -> Option<i64> {
        if !self.jitter.settled() {
            return None;
        }
        let buffer = self
            .buffer_micros(clock)?
            .saturating_add(self.audio.unclocked_micros());
        let target = self.target_micros_for(self.audio.audio_active(now), None);
        Some(buffer.saturating_sub(target))
    }

    fn target_micros_for(&self, audio_active: bool, spread_override_micros: Option<i64>) -> i64 {
        let output_latency = if audio_active {
            self.output_latency_micros
        } else {
            0
        };
        let output_floor = if audio_active {
            self.audio_floor_micros()
        } else {
            0
        };
        self.jitter
            .target_micros(output_latency, output_floor, spread_override_micros)
    }

    fn audio_floor_micros(&self) -> i64 {
        let behind = match (
            self.jitter.fastest_delay_micros(Some(MediaKind::Audio)),
            self.jitter.fastest_delay_micros(None),
        ) {
            (Some(audio), Some(all)) => audio.saturating_sub(all),
            _ => 0,
        };
        behind
            .saturating_add(self.output_latency_micros)
            .saturating_add(self.audio_chunk_micros)
    }

    fn clock_catch_up_micros(&self, excess_micros: i64, advanced_micros: i64) -> i64 {
        if excess_micros > MAX_CATCH_UP_MICROS {
            return excess_micros;
        }
        if excess_micros > CATCH_UP_EXCESS_MICROS && advanced_micros > 0 {
            let saved = (advanced_micros as f64 * (1.0 - 1.0 / CATCH_UP_RATE)).round() as i64;
            return saved.min(excess_micros).max(0);
        }
        0
    }
}

/// The longest of the opening audio chunk and the gaps between the arrivals
/// held at `now`. Silent audio does not count as an arrival.
fn opening_spread_micros(
    video: Option<HeldVideo>,
    audio: Option<&CheckedChunk>,
    now: LocalTime,
) -> i64 {
    let mut longest = audio.map_or(0, |chunk| chunk.duration_micros);
    if let Some(video) = video {
        longest = longest.max(video.longest_gap_micros);
        if audio.is_some_and(|chunk| !chunk.silent) {
            longest = longest.max(now - video.last_arrival);
        }
    }
    longest.max(0)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::test_support::{CHUNK_FRAMES, SAMPLE_RATE, sine_chunk};

    const AUDIO_CHUNK_MICROS: i64 = 20_000;
    const VIDEO_FRAME_MICROS: i64 = 40_000;
    const AUDIO_DELAY_MICROS: i64 = 100_000;
    const OUTPUT_LATENCY_MS: u64 = 40;
    const START: i64 = 1_000_000_000;

    fn playout(latency_ms: u64, policy: BufferPolicy) -> LivePlayout {
        let mut playout = LivePlayout::new(policy);
        playout.set_output_latency(Duration::from_millis(latency_ms));
        playout
    }

    fn default_playout() -> LivePlayout {
        playout(OUTPUT_LATENCY_MS, BufferPolicy::default())
    }

    fn stream_live(
        playout: &mut LivePlayout,
        start: i64,
        duration_micros: i64,
        video_delay_micros: Option<i64>,
    ) {
        let mut elapsed = 0i64;
        while elapsed < duration_micros {
            let now = LocalTime::from_micros(start + elapsed);
            let capture = CaptureTime::from_micros(now.micros() - AUDIO_DELAY_MICROS);
            playout.push_audio(capture, sine_chunk(), now);
            if let Some(video_delay) = video_delay_micros
                && elapsed % VIDEO_FRAME_MICROS == 0
            {
                let video_capture = CaptureTime::from_micros(now.micros() - video_delay);
                playout.video_arrived(video_capture, now);
                let _ = playout.video_due(video_capture, now);
            }
            elapsed += AUDIO_CHUNK_MICROS;
        }
    }

    fn ms(duration: Duration) -> f64 {
        duration.as_micros() as f64 / 1_000.0
    }

    #[test]
    fn render_fills_all_of_out_with_zeros_before_the_clock_opens() {
        // Arrange
        let mut playout = default_playout();
        let mut out = vec![f32::NAN; 37];

        // Act
        playout.render_audio(&mut out, LocalTime::from_micros(START));

        // Assert
        assert!(out.iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn video_arriving_later_than_the_audio_raises_the_buffer_target() {
        // Arrange
        let mut with_video = default_playout();

        // Act
        stream_live(&mut with_video, START, 12_000_000, Some(300_000));

        // Assert: 200 ms of arrival spread plus 40 ms of device latency
        assert!((ms(with_video.stats().target_buffer) - 240.0).abs() < 1.0);
    }

    #[test]
    fn audio_only_keeps_the_opening_margin_and_adds_device_latency() {
        // Arrange
        let mut playout = default_playout();

        // Act
        stream_live(&mut playout, START, 1_000_000, None);

        // Assert
        assert!((ms(playout.stats().buffer.expect("clock opened")) - 190.0).abs() < 1.0);
        assert!(playout.audio_format().is_some());
    }

    #[test]
    fn a_stale_audio_only_playout_has_no_device_latency_in_its_target() {
        // Arrange
        let mut playout = default_playout();
        stream_live(&mut playout, START, 2_000_000, None);

        // Act: query far ahead, where no audio plays any longer
        let future = CaptureTime::from_micros(START + 2_000_000_000);
        let _ = playout.video_due(future, LocalTime::from_micros(START + 4_000_000));

        // Assert
        assert!((ms(playout.stats().target_buffer)).abs() < 1.0);
    }

    #[test]
    fn a_maximum_below_the_output_latency_gives_way_to_the_latency() {
        // Arrange
        let mut playout = playout(
            OUTPUT_LATENCY_MS,
            BufferPolicy {
                minimum: Duration::ZERO,
                maximum: Duration::from_millis(OUTPUT_LATENCY_MS / 2),
            },
        );

        // Act
        stream_live(&mut playout, START, 12_000_000, None);

        // Assert: the stream neither breaks nor conceals, and the queue, which
        // fills because this test does not render, stays within its limit.
        let stats = playout.stats();
        assert_eq!(stats.audio_breaks, 0);
        assert_eq!(stats.concealed, Duration::ZERO);
        assert_eq!(stats.shed, Duration::ZERO);
    }

    #[test]
    fn a_picture_without_sound_opens_after_the_warmup_limit() {
        // Arrange
        let mut playout = default_playout();
        let first_capture = CaptureTime::from_micros(START - 50_000);
        for elapsed in (0..360_000).step_by(VIDEO_FRAME_MICROS as usize) {
            let now = LocalTime::from_micros(START + elapsed as i64);
            playout.video_arrived(CaptureTime::from_micros(now.micros() - 50_000), now);
        }

        // Act
        let before = playout.video_due(first_capture, LocalTime::from_micros(START + 360_000));
        for elapsed in [400_000i64, 440_000] {
            let now = LocalTime::from_micros(START + elapsed);
            playout.video_arrived(CaptureTime::from_micros(now.micros() - 50_000), now);
        }
        let after = playout.video_due(first_capture, LocalTime::from_micros(START + 440_000));

        // Assert
        assert!(matches!(before, VideoDue::WarmingUp { .. }));
        assert!(!matches!(after, VideoDue::WarmingUp { .. }));
    }

    #[test]
    fn audio_arriving_long_after_an_empty_warmup_opens_the_clock() {
        // Arrange: a frame was asked for before anything had arrived
        let mut playout = default_playout();
        let _ = playout.video_due(
            CaptureTime::from_micros(START),
            LocalTime::from_micros(START),
        );

        // Act
        playout.push_audio(
            CaptureTime::from_micros(START + 500_000),
            sine_chunk(),
            LocalTime::from_micros(START + 500_000),
        );

        // Assert
        assert!(playout.audio_format().is_some());
    }

    #[test]
    fn a_picture_resumed_from_a_pause_does_not_warm_up_again() {
        // Arrange
        let mut playout = default_playout();
        for elapsed in (0..600_000).step_by(VIDEO_FRAME_MICROS as usize) {
            let now = LocalTime::from_micros(START + elapsed as i64);
            playout.video_arrived(CaptureTime::from_micros(now.micros() - 50_000), now);
            let _ = playout.video_due(CaptureTime::from_micros(now.micros() - 50_000), now);
        }
        playout.set_paused(true);
        let now = LocalTime::from_micros(START + 700_000);
        playout.video_arrived(CaptureTime::from_micros(now.micros() - 50_000), now);

        // Act
        playout.set_paused(false);
        let future = CaptureTime::from_micros(START + 2_000_000);
        let due = playout.video_due(future, LocalTime::from_micros(START + 800_000));

        // Assert
        assert!(matches!(due, VideoDue::At(_)));
    }

    #[test]
    fn late_video_while_audio_is_master_is_shown_only_if_newer_and_keeps_the_clock() {
        // Arrange
        let mut playout = default_playout();
        stream_live(&mut playout, START, 12_000_000, Some(100_000));
        let now = LocalTime::from_micros(START + 12_500_000);
        let older = CaptureTime::from_micros(START + 7_000_000);
        let newer = CaptureTime::from_micros(START + 11_950_000);
        let before = playout.stats();

        // Act
        let older_due = playout.video_due(older, now);
        let newer_due = playout.video_due(newer, now);

        // Assert
        assert_eq!(older_due, VideoDue::Late);
        assert_eq!(newer_due, VideoDue::At(now));
        assert_eq!(playout.stats().buffer, before.buffer);
        assert_eq!(playout.stats().late_video, before.late_video + 2);
        assert_eq!(playout.stats().dropped_video, before.dropped_video + 1);
    }

    #[test]
    fn frames_shown_out_of_arrival_order_are_not_counted_as_dropped() {
        // Arrange
        let mut playout = default_playout();
        stream_live(&mut playout, START, 1_000_000, None);
        let now = LocalTime::from_micros(START + 1_000_000);

        // Act: B-frames arrive in decode order
        let shown = [0, 120_000, 40_000, 80_000]
            .map(|offset| {
                let capture = CaptureTime::from_micros(now.micros() + offset);
                playout.video_arrived(capture, now);
                playout.video_due(capture, now)
            })
            .iter()
            .filter(|due| matches!(due, VideoDue::At(_)))
            .count();

        // Assert
        assert_eq!(shown, 4);
        assert_eq!(playout.stats().dropped_video, 0);
    }

    #[test]
    fn a_silent_mark_neither_conceals_nor_breaks_and_keeps_the_clock() {
        // Arrange
        let policy = BufferPolicy {
            minimum: Duration::from_millis(250),
            maximum: Duration::from_millis(250),
        };
        let mut playout = playout(OUTPUT_LATENCY_MS, policy);
        type Deliver = Box<dyn FnOnce(&mut LivePlayout)>;
        let mut events: Vec<(i64, u8, Deliver)> = Vec::new();
        for index in 0..100 {
            let capture = START + index * AUDIO_CHUNK_MICROS;
            let arrival = capture + AUDIO_DELAY_MICROS;
            events.push((
                arrival,
                0,
                Box::new(move |p: &mut LivePlayout| {
                    p.push_audio(
                        CaptureTime::from_micros(capture),
                        sine_chunk(),
                        LocalTime::from_micros(arrival),
                    );
                }),
            ));
        }
        let silence_start = START + 100 * AUDIO_CHUNK_MICROS;
        for index in 0..3 {
            let capture = silence_start + index * 400_000;
            let arrival = capture + 120_000;
            let format = AudioFormat {
                sample_rate: SAMPLE_RATE,
                channels: 1,
            };
            events.push((
                arrival,
                0,
                Box::new(move |p: &mut LivePlayout| {
                    p.push_audio(
                        CaptureTime::from_micros(capture),
                        AudioChunk::silent(format.sample_rate, format.channels, CHUNK_FRAMES),
                        LocalTime::from_micros(arrival),
                    );
                }),
            ));
        }
        let resume_start = silence_start + 3 * 400_000 + 20_000;
        for index in 0..50 {
            let capture = resume_start + index * AUDIO_CHUNK_MICROS;
            let arrival = capture + AUDIO_DELAY_MICROS;
            events.push((
                arrival,
                0,
                Box::new(move |p: &mut LivePlayout| {
                    p.push_audio(
                        CaptureTime::from_micros(capture),
                        sine_chunk(),
                        LocalTime::from_micros(arrival),
                    );
                }),
            ));
        }
        let mut render_at = START;
        let end = START + 4_500_000;
        while render_at < end {
            let heard = render_at + OUTPUT_LATENCY_MS as i64 * 1_000;
            events.push((
                render_at,
                1,
                Box::new(move |p: &mut LivePlayout| {
                    let mut out = vec![0.0f32; 480];
                    p.render_audio(&mut out, LocalTime::from_micros(heard));
                }),
            ));
            render_at += 10_000;
        }
        events.sort_by_key(|(at, order, _)| (*at, *order));

        // Act
        for (_, _, deliver) in events {
            deliver(&mut playout);
        }

        // Assert
        let stats = playout.stats();
        assert_eq!(stats.audio_breaks, 0);
        assert_eq!(stats.concealed, Duration::ZERO);
        assert_eq!(stats.shed, Duration::ZERO);
        assert!((ms(stats.buffer.expect("buffer")) - 250.0).abs() < 1.0);
    }

    fn steady_events(
        playout: &mut LivePlayout,
        jitter_micros: &[i64],
        samples: &[f32],
        stream_micros: i64,
        render_micros: i64,
    ) -> bool {
        let mut events: Vec<(i64, u8, bool, i64)> = Vec::new();
        let count = (stream_micros / AUDIO_CHUNK_MICROS) as usize;
        let mut previous_arrival = START;
        for index in 0..count {
            let capture = START + index as i64 * AUDIO_CHUNK_MICROS;
            let jitter = jitter_micros[index % jitter_micros.len()].max(0);
            let arrival = (capture + AUDIO_DELAY_MICROS + jitter).max(previous_arrival);
            previous_arrival = arrival;
            events.push((arrival, 0, true, capture));
        }
        let mut render_at = START;
        while render_at < START + render_micros {
            events.push((
                render_at,
                1,
                false,
                render_at + OUTPUT_LATENCY_MS as i64 * 1_000,
            ));
            render_at += 10_000;
        }
        events.sort_by_key(|(at, order, _, _)| (*at, *order));
        let mut all_ok = true;
        for (at, _, is_push, value) in events {
            if is_push {
                playout.push_audio(
                    CaptureTime::from_micros(value),
                    AudioChunk::new(samples.to_vec(), SAMPLE_RATE, 1),
                    LocalTime::from_micros(at),
                );
            } else {
                let mut out = vec![f32::NAN; 480];
                playout.render_audio(&mut out, LocalTime::from_micros(value));
                all_ok &= out
                    .iter()
                    .all(|sample| sample.is_finite() && sample.abs() <= 1.0 + 1e-5);
            }
        }
        all_ok
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn steady_arrival_with_jitter_below_target_does_not_conceal_after_warmup(
            jitter in proptest::collection::vec(0i64..10_000i64, 1..90),
        ) {
            // Arrange
            let mut playout = default_playout();
            let samples = sine_chunk().samples;

            // Act
            let _ = steady_events(&mut playout, &jitter, &samples, 1_800_000, 1_200_000);

            // Assert
            let stats = playout.stats();
            prop_assert_eq!(stats.audio_breaks, 0);
            prop_assert_eq!(stats.concealed, Duration::ZERO);
        }
    }

    /// Pushes 20 ms chunks that arrive `delay_micros(capture)` after their
    /// capture time, in capture order, renders every 10 ms, and returns the
    /// stats after each render. `silent(capture)` is `None` when nothing is sent
    /// and `Some(true)` for a silent mark, otherwise a sine. Times are
    /// microseconds from the start.
    fn stream_delayed(
        playout: &mut LivePlayout,
        duration_micros: i64,
        delay_micros: impl Fn(i64) -> i64,
        silent: impl Fn(i64) -> Option<bool>,
    ) -> Vec<(i64, PlayoutStats)> {
        // 8 kHz keeps minutes of simulated sound cheap; its period is 5 ms.
        let samples: Vec<f32> = (0..160)
            .map(|index| (std::f32::consts::TAU * index as f32 / 40.0).sin())
            .collect();
        let mut capture = 0;
        let mut ticks = Vec::new();
        for tick in (0..duration_micros).step_by(10_000) {
            while capture + delay_micros(capture) <= tick {
                if let Some(silent) = silent(capture) {
                    let mut chunk = AudioChunk::new(samples.clone(), 8_000, 1);
                    chunk.silent = silent;
                    playout.push_audio(
                        CaptureTime::from_micros(START + capture),
                        chunk,
                        LocalTime::from_micros(START + tick),
                    );
                }
                capture += AUDIO_CHUNK_MICROS;
            }
            let heard_at = START + tick + OUTPUT_LATENCY_MS as i64 * 1_000;
            playout.render_audio(&mut [0.0; 80], LocalTime::from_micros(heard_at));
            ticks.push((tick, playout.stats()));
        }
        ticks
    }

    /// The smallest and largest buffer of `ticks`, in milliseconds.
    fn buffer_band_ms(ticks: &[(i64, PlayoutStats)]) -> (f64, f64) {
        ticks
            .iter()
            .filter_map(|(_, stats)| stats.buffer)
            .map(ms)
            .fold((f64::MAX, f64::MIN), |(low, high), buffer| {
                (low.min(buffer), high.max(buffer))
            })
    }

    #[test]
    fn a_deep_buffer_behind_periodic_delays_settles_without_concealment() {
        // Arrange: every 2 s, ten chunks arrive 500 ms down to 50 ms late
        let mut playout = default_playout();
        let delay = |capture: i64| {
            let index = capture / AUDIO_CHUNK_MICROS % 100;
            AUDIO_DELAY_MICROS + (10 - index).max(0) * 50_000
        };

        // Act
        let ticks = stream_delayed(&mut playout, 300_000_000, delay, |_| Some(false));

        // Assert
        let half = &ticks[ticks.len() / 2..];
        let (low, high) = buffer_band_ms(half);
        assert!(
            high - low <= 20.0,
            "buffer moved between {low} and {high} ms"
        );
        assert_eq!(half[0].1.concealed, playout.stats().concealed);
    }

    #[test]
    fn a_long_buffer_settles_near_its_target_after_a_stall() {
        // Arrange: nothing arrives from 3 s to 9 s
        let policy = BufferPolicy {
            minimum: Duration::from_secs(5),
            maximum: Duration::MAX,
        };
        let mut playout = playout(OUTPUT_LATENCY_MS, policy);
        let delay = |capture: i64| {
            let arrival = capture + AUDIO_DELAY_MICROS;
            if (3_000_000..9_000_000).contains(&arrival) {
                9_000_000 - capture
            } else {
                AUDIO_DELAY_MICROS
            }
        };

        // Act
        let ticks = stream_delayed(&mut playout, 300_000_000, delay, |_| Some(false));

        // Assert
        let half = &ticks[ticks.len() / 2..];
        let (low, high) = buffer_band_ms(half);
        assert!(
            (low - 5_000.0).abs() <= 50.0 && (high - 5_000.0).abs() <= 50.0,
            "buffer moved between {low} and {high} ms"
        );
        assert_eq!(half[0].1.audio_breaks, playout.stats().audio_breaks);
        assert_eq!(half[0].1.concealed, playout.stats().concealed);
    }

    #[test]
    fn a_pause_stays_silent_when_dropping_old_sound_passes_its_mark() {
        // Arrange: 600 ms of talk, a mark and 200 ms of pause; nothing arrives
        // from 5 s to 6 s
        let mut playout = default_playout();
        let delay = |capture: i64| {
            let arrival = capture + 50_000;
            if (5_000_000..6_000_000).contains(&arrival) {
                6_000_000 - capture
            } else {
                50_000
            }
        };
        let talk = |capture: i64| match capture / AUDIO_CHUNK_MICROS % 40 {
            0..30 => Some(false),
            30 => Some(true),
            _ => None,
        };

        // Act
        let ticks = stream_delayed(&mut playout, 30_000_000, delay, talk);

        // Assert: only the stall itself may be concealed
        let after_stall = ticks.iter().find(|(tick, _)| *tick >= 8_000_000);
        assert_eq!(
            after_stall.map(|(_, stats)| stats.concealed),
            Some(playout.stats().concealed)
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn the_playback_rate_returns_to_one_once_the_stream_is_steady_again(
            minimum_ms in 0u64..3_000,
            late in proptest::collection::vec(0i64..900_000, 1..100),
            stall_micros in 0i64..3_000_000,
        ) {
            // Arrange: 10 s of late chunks and one stall, then a steady stream
            let policy = BufferPolicy {
                minimum: Duration::from_millis(minimum_ms),
                maximum: Duration::MAX,
            };
            let mut playout = playout(OUTPUT_LATENCY_MS, policy);
            let delay = |capture: i64| {
                if capture >= 10_000_000 {
                    return AUDIO_DELAY_MICROS;
                }
                let stalled = (3_000_000 + stall_micros - capture).max(0);
                let index = (capture / AUDIO_CHUNK_MICROS) as usize % late.len();
                let held = if capture >= 3_000_000 { stalled } else { 0 };
                AUDIO_DELAY_MICROS + late[index].max(held)
            };

            // Act
            let ticks = stream_delayed(&mut playout, 90_000_000, delay, |_| Some(false));

            // Assert: at rate 1 nothing is stretched, so `shed` stays
            let last = playout.stats().shed;
            for (tick, stats) in ticks.iter().filter(|(tick, _)| *tick >= 60_000_000) {
                prop_assert_eq!(stats.shed, last, "still changing at {} us", tick);
            }
        }
    }

    #[derive(Clone, Debug)]
    enum Action {
        Audio {
            gap_ms: i64,
            capture: i64,
            frames: usize,
            channels: u16,
            silent: bool,
            value: f32,
        },
        Render {
            gap_ms: i64,
            samples: usize,
        },
        Video {
            gap_ms: i64,
            capture: i64,
        },
        Pause {
            gap_ms: i64,
            paused: bool,
        },
        Reset {
            gap_ms: i64,
        },
    }

    fn action_strategy() -> impl Strategy<Value = Action> {
        prop_oneof![
            (
                0i64..50,
                0i64..200_000_000,
                1usize..=400,
                1u16..=2,
                any::<bool>(),
                -1.0f32..=1.0f32
            )
                .prop_map(|(gap_ms, capture, frames, channels, silent, value)| {
                    Action::Audio {
                        gap_ms,
                        capture,
                        frames,
                        channels,
                        silent,
                        value,
                    }
                }),
            (0i64..50, 1usize..=2_000)
                .prop_map(|(gap_ms, samples)| Action::Render { gap_ms, samples }),
            (0i64..50, 0i64..200_000_000)
                .prop_map(|(gap_ms, capture)| Action::Video { gap_ms, capture }),
            (0i64..50, any::<bool>()).prop_map(|(gap_ms, paused)| Action::Pause { gap_ms, paused }),
            (0i64..50).prop_map(|gap_ms| Action::Reset { gap_ms }),
        ]
    }

    proptest! {
        #[test]
        fn render_fills_all_of_out_with_finite_samples_in_range(
            actions in proptest::collection::vec(action_strategy(), 1..40),
            fixed_ms in 0u64..200,
        ) {
            // Arrange
            let policy = BufferPolicy {
                minimum: Duration::from_millis(fixed_ms),
                maximum: Duration::from_millis(fixed_ms),
            };
            let mut playout = playout(OUTPUT_LATENCY_MS, policy);
            let mut now = START;
            let mut heard = START + OUTPUT_LATENCY_MS as i64 * 1_000;

            for action in actions {
                // Act
                match action {
                    Action::Audio { gap_ms, capture, frames, channels, silent, value } => {
                        now += gap_ms * 1_000;
                        let samples = vec![value; frames * channels as usize];
                        let chunk = if silent {
                            AudioChunk {
                                silent: true,
                                ..AudioChunk::new(samples, SAMPLE_RATE, channels)
                            }
                        } else {
                            AudioChunk::new(samples, SAMPLE_RATE, channels)
                        };
                        playout.push_audio(
                            CaptureTime::from_micros(capture),
                            chunk,
                            LocalTime::from_micros(now),
                        );
                    }
                    Action::Render { gap_ms, samples } => {
                        heard += gap_ms * 1_000;
                        let mut out = vec![f32::NAN; samples];
                        playout.render_audio(&mut out, LocalTime::from_micros(heard));

                        // Assert
                        for sample in out {
                            prop_assert!(sample.is_finite());
                            prop_assert!(sample.abs() <= 1.0 + 1e-5);
                        }
                    }
                    Action::Video { gap_ms, capture } => {
                        now += gap_ms * 1_000;
                        playout.video_arrived(
                            CaptureTime::from_micros(capture),
                            LocalTime::from_micros(now),
                        );
                        let _ = playout.video_due(CaptureTime::from_micros(capture), LocalTime::from_micros(now));
                    }
                    Action::Pause { gap_ms, paused } => {
                        now += gap_ms * 1_000;
                        playout.set_paused(paused);
                    }
                    Action::Reset { gap_ms } => {
                        now += gap_ms * 1_000;
                        playout.reset();
                    }
                }
            }
        }
    }

    proptest! {
        #[test]
        fn video_due_times_do_not_decrease_for_increasing_capture_times_between_clock_shifts(
            first_gaps in proptest::collection::vec(1i64..5_000, 1..10),
            second_gaps in proptest::collection::vec(1i64..5_000, 1..10),
        ) {
            // Arrange
            let mut playout = default_playout();
            playout.push_audio(
                CaptureTime::from_micros(START),
                sine_chunk(),
                LocalTime::from_micros(START),
            );
            let mut previous: Option<LocalTime> = None;
            let mut capture = START + 300_000;
            for gap in first_gaps {
                capture += gap;
                let due = playout.video_due(
                    CaptureTime::from_micros(capture),
                    LocalTime::from_micros(START),
                );

                // Act / Assert
                let VideoDue::At(at) = due else {
                    prop_assert!(false, "expected a clocked due time");
                    continue;
                };
                if let Some(previous) = previous {
                    prop_assert!(at >= previous);
                }
                previous = Some(at);
            }

            // A clock shift: audio is stale, so a late frame moves the clock.
            let shift_now = LocalTime::from_micros(START + 2_000_000);
            let _ = playout.video_due(CaptureTime::from_micros(START), shift_now);
            let mut previous: Option<LocalTime> = None;
            let mut capture = START + 10_000_000;
            for gap in second_gaps {
                capture += gap;
                let due = playout.video_due(CaptureTime::from_micros(capture), shift_now);

                // Act / Assert
                let VideoDue::At(at) = due else {
                    prop_assert!(false, "expected a clocked due time");
                    continue;
                };
                if let Some(previous) = previous {
                    prop_assert!(at >= previous);
                }
                previous = Some(at);
            }
        }
    }
}

mod prepare;

use std::collections::VecDeque;

use self::prepare::prepare;
use crate::clock::Clock;
use crate::splice::{
    MAX_PERIOD_MS, crossfade_samples, crossfade_weight, faded_period_sample, samples_for,
};
use crate::time::{CaptureTime, LocalTime};

pub(crate) const MAX_CATCH_UP_MICROS: i64 = 400_000;
/// 15 s of 2.5 ms chunks, the shortest Opus makes. It bounds the memory of
/// shorter ones.
const MAX_QUEUED: usize = 6_000;
const MIN_QUEUE_LIMIT_MICROS: i64 = 10_000_000;
/// What the queue holds beyond the largest buffer asked for.
const QUEUE_HEADROOM_MICROS: i64 = 5_000_000;
const CONTIGUOUS_TOLERANCE_MICROS: i64 = 100_000;
const CONCEALMENT_FADE_MS: f64 = 300.0;
const POSITION_STALE_MICROS: i64 = 1_000_000;
const FRAME_STEP: i128 = 1_000_000;

/// Sample rate and channel count of the audio currently rendered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

/// Interleaved f32 PCM. A silent chunk marks the source silent from its capture
/// time until the next chunk (Opus DTX); its samples are not played.
#[derive(Clone, Debug)]
pub struct AudioChunk {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
    pub channels: u16,
    pub silent: bool,
}

impl AudioChunk {
    pub fn new(samples: Vec<f32>, sample_rate: u32, channels: u16) -> Self {
        Self {
            samples,
            sample_rate,
            channels,
            silent: false,
        }
    }

    pub fn silent(sample_rate: u32, channels: u16, frames: usize) -> Self {
        Self {
            samples: vec![0.0; frames * channels as usize],
            sample_rate,
            channels,
            silent: true,
        }
    }

    pub fn format(&self) -> AudioFormat {
        AudioFormat {
            sample_rate: self.sample_rate,
            channels: self.channels,
        }
    }
}

/// An [`AudioChunk`] that has a known format and at least one frame.
pub(crate) struct CheckedChunk {
    pub(crate) samples: Vec<f32>,
    pub(crate) format: AudioFormat,
    pub(crate) frames: usize,
    pub(crate) duration_micros: i64,
    pub(crate) silent: bool,
}

impl CheckedChunk {
    pub(crate) fn new(chunk: AudioChunk) -> Option<Self> {
        let format = chunk.format();
        if format.sample_rate == 0 || format.channels == 0 {
            return None;
        }
        let frames = chunk.samples.len() / format.channels as usize;
        if frames == 0 {
            return None;
        }
        Some(Self {
            format,
            frames,
            duration_micros: (frames as i64).saturating_mul(1_000_000)
                / i64::from(format.sample_rate),
            silent: chunk.silent,
            samples: chunk.samples,
        })
    }
}

/// What waits to be rendered, in capture order.
enum Queued {
    /// The source is silent from `capture` until the next chunk.
    Silence {
        capture: CaptureTime,
    },
    Sound(PreparedChunk),
}

impl Queued {
    fn capture(&self) -> CaptureTime {
        match self {
            Queued::Silence { capture } => *capture,
            Queued::Sound(chunk) => chunk.capture,
        }
    }
}

#[derive(Default)]
struct PreparedChunk {
    capture: CaptureTime,
    source_micros: i64,
    pcm: Vec<f32>,
    period: Vec<f32>,
    held_back: bool,
}

impl PreparedChunk {
    /// `channels` is the channel count of the current format, which is never 0.
    fn frames(&self, channels: usize) -> usize {
        self.pcm.len() / channels
    }

    /// How long the chunk plays, after compression or stretch.
    fn output_micros(&self, format: AudioFormat) -> i64 {
        let frames = self.frames(format.channels as usize) as i64;
        frames.saturating_mul(1_000_000) / i64::from(format.sample_rate)
    }
}

struct ActiveChunk {
    chunk: PreparedChunk,
    frame_pos: usize,
    blend_len: usize,
    blend_pos: usize,
    /// A silent mark was shed while this chunk played: silence follows it.
    silent_after: bool,
}

/// What the render loop is doing. The next frame is chosen from it.
enum Output {
    /// Nothing to continue from.
    Idle,
    /// A chunk just ran out; one that is due soon continues it.
    Ended,
    Playing(ActiveChunk),
    /// Repeating the last period, `played` frames into the fade.
    Concealing {
        played: usize,
    },
    /// The repetition faded out and no chunk has come.
    Faded,
    /// A silent mark took effect: no concealment and no join from here.
    Silence,
}

/// How the chunk at the front of the queue starts.
struct Start {
    due: LocalTime,
    /// Frames cut from its head.
    skip: usize,
    /// How far the clock moves to meet it.
    drift_micros: i64,
    /// The first rendered frame's capture time, in frames times a million.
    capture_numer: i128,
    /// It does not continue the sound before it.
    is_break: bool,
}

/// Queued PCM ordered by capture time, pulled by `render`.
///
/// `render` never allocates or panics: buffers and scratch space are
/// preallocated when the format is set.
pub(crate) struct AudioBuffer {
    format: Option<AudioFormat>,
    queue: VecDeque<Queued>,
    queue_limit_micros: i64,
    output: Output,
    recycled: Vec<PreparedChunk>,
    blend_from: Vec<f32>,
    tail: Vec<f32>,
    join_next: bool,
    last_period: Vec<f32>,
    compression_rate: f64,
    compression_debt: f64,
    newest_capture: Option<CaptureTime>,
    has_audio_history: bool,
    position: Option<(CaptureTime, LocalTime)>,
    rendered_capture_numer: Option<i128>,
    breaks: u32,
    shed_micros: i64,
    concealed_micros: i64,
}

impl AudioBuffer {
    /// Holds at least `minimum_buffer_micros` of queued audio.
    pub(crate) fn new(minimum_buffer_micros: i64) -> Self {
        Self {
            queue_limit_micros: minimum_buffer_micros
                .max(MIN_QUEUE_LIMIT_MICROS)
                .saturating_add(QUEUE_HEADROOM_MICROS),
            format: None,
            queue: VecDeque::with_capacity(MAX_QUEUED),
            output: Output::Idle,
            recycled: Vec::with_capacity(MAX_QUEUED + 2),
            blend_from: Vec::new(),
            tail: Vec::new(),
            join_next: false,
            last_period: Vec::new(),
            compression_rate: 1.0,
            compression_debt: 0.0,
            newest_capture: None,
            has_audio_history: false,
            position: None,
            rendered_capture_numer: None,
            breaks: 0,
            shed_micros: 0,
            concealed_micros: 0,
        }
    }

    pub(crate) fn format(&self) -> Option<AudioFormat> {
        self.format
    }

    /// The capture time of the newest chunk accepted since the last flush.
    pub(crate) fn newest_capture(&self) -> Option<CaptureTime> {
        self.newest_capture
    }

    /// Takes on the format of an arriving chunk, restarting on a new one, then
    /// refuses a capture time that is not newer than the newest accepted. Call
    /// it before `push_decoded` or `push_silence`.
    pub(crate) fn accept(&mut self, capture: CaptureTime, format: AudioFormat) -> bool {
        self.set_format(format);
        if self.newest_capture.is_some_and(|newest| capture <= newest) {
            return false;
        }
        self.newest_capture = Some(capture);
        true
    }

    fn set_format(&mut self, format: AudioFormat) {
        if self.format == Some(format) {
            return;
        }
        self.reset_stream();
        self.format = Some(format);
        let rate = format.sample_rate;
        let channels = format.channels as usize;
        let max_period_frames = samples_for(MAX_PERIOD_MS, rate);
        let crossfade_frames = crossfade_samples(rate);
        self.last_period.reserve(max_period_frames * channels);
        self.blend_from.reserve(crossfade_frames * channels);
        self.tail.reserve(crossfade_frames * channels);
    }

    pub(crate) fn set_compression_rate(&mut self, rate: f64) {
        let rate = if rate.is_finite() && rate > 0.0 {
            rate
        } else {
            1.0
        };
        self.compression_rate = rate;
        if rate == 1.0 {
            self.compression_debt = 0.0;
        }
    }

    pub(crate) fn flush(&mut self) {
        self.reset_stream();
        self.newest_capture = None;
    }

    fn reset_stream(&mut self) {
        self.count_concealed();
        self.queue.clear();
        if let Output::Playing(active) = std::mem::replace(&mut self.output, Output::Idle) {
            self.recycle_chunk(active.chunk);
        }
        self.has_audio_history = false;
        self.position = None;
        self.rendered_capture_numer = None;
        self.last_period.clear();
        self.blend_from.clear();
        self.tail.clear();
        self.join_next = false;
        self.compression_debt = 0.0;
    }

    pub(crate) fn push_decoded(
        &mut self,
        capture: CaptureTime,
        chunk: &CheckedChunk,
        held_back: bool,
        clock: &Clock,
    ) {
        let mut prepared = self.take_chunk();
        prepare(
            chunk,
            self.compression_rate,
            &mut self.compression_debt,
            &mut prepared.pcm,
            &mut prepared.period,
        );
        let output_frames = prepared.frames(chunk.format.channels as usize);
        let shed = (chunk.frames as i64 - output_frames as i64) as f64 * 1_000_000.0
            / chunk.format.sample_rate as f64;
        self.shed_micros = self.shed_micros.saturating_add(shed.round() as i64);
        prepared.capture = capture;
        prepared.source_micros = chunk.duration_micros;
        prepared.held_back = held_back;
        self.position = Some((capture, clock.due_at(capture)));
        self.enqueue(Queued::Sound(prepared));
    }

    pub(crate) fn push_silence(&mut self, capture: CaptureTime, clock: &Clock) {
        self.position = Some((capture, clock.due_at(capture)));
        self.enqueue(Queued::Silence { capture });
    }

    fn enqueue(&mut self, queued: Queued) {
        let capture = queued.capture();
        let limit = self.queue_limit_micros;
        self.drop_front_while(|front, len| len >= MAX_QUEUED || capture - front.capture() > limit);
        self.queue.push_back(queued);
    }

    /// Drops queued audio from the front, at most `amount_micros` of the time
    /// it would play, and returns the source time dropped.
    pub(crate) fn shed_front(&mut self, amount_micros: i64) -> i64 {
        let Some(format) = self.format else {
            return 0;
        };
        let mut left = amount_micros;
        let mut source = 0i64;
        self.drop_front_while(|front, _| match front {
            Queued::Silence { .. } => left > 0,
            Queued::Sound(chunk) => {
                let output = chunk.output_micros(format);
                if output > left {
                    return false;
                }
                left -= output;
                source = source.saturating_add(chunk.source_micros);
                true
            }
        });
        source
    }

    /// Drops from the front of the queue while `drop` says so, given the front
    /// and the queue's length. The active chunk keeps playing and the next one
    /// crossfades from its tail, or starts after silence when a silent mark was
    /// among what was dropped.
    fn drop_front_while(&mut self, mut drop: impl FnMut(&Queued, usize) -> bool) {
        let mut passed_mark = false;
        while let Some(front) = self.queue.front()
            && drop(front, self.queue.len())
            && let Some(dropped) = self.queue.pop_front()
        {
            match dropped {
                Queued::Silence { .. } => passed_mark = true,
                Queued::Sound(chunk) => {
                    self.count_dropped(&chunk);
                    self.recycle_chunk(chunk);
                }
            }
        }
        if passed_mark {
            self.fall_silent();
        }
    }

    fn count_dropped(&mut self, chunk: &PreparedChunk) {
        if let Some(format) = self.format {
            let remaining = chunk.output_micros(format);
            self.shed_micros = self.shed_micros.saturating_add(remaining);
        }
        if !chunk.pcm.is_empty() {
            self.join_next = true;
        }
    }

    fn take_chunk(&mut self) -> PreparedChunk {
        let mut chunk = self.recycled.pop().unwrap_or_default();
        chunk.pcm.clear();
        chunk.period.clear();
        chunk
    }

    fn recycle_chunk(&mut self, chunk: PreparedChunk) {
        if self.recycled.len() < self.recycled.capacity() {
            self.recycled.push(chunk);
        }
    }

    /// Adds the concealment under way to the total. The caller then leaves it.
    fn count_concealed(&mut self) {
        let Some(format) = self.format else {
            return;
        };
        let played = match self.output {
            Output::Concealing { played } => played,
            Output::Faded => samples_for(CONCEALMENT_FADE_MS, format.sample_rate),
            _ => return,
        };
        self.concealed_micros = self.concealed_micros.saturating_add(
            (played as i64).saturating_mul(1_000_000) / i64::from(format.sample_rate),
        );
    }

    pub(crate) fn render(&mut self, out: &mut [f32], heard_at: LocalTime, clock: &mut Clock) {
        let Some(format) = self.format else {
            out.fill(0.0);
            return;
        };
        let channels = format.channels as usize;
        let rate = format.sample_rate as i64;
        if channels == 0 || rate <= 0 {
            out.fill(0.0);
            return;
        }
        out.fill(0.0);
        let frames = out.len() / channels;
        for frame_index in 0..frames {
            let t = heard_at.plus_micros((frame_index as i64).saturating_mul(1_000_000) / rate);
            if !matches!(self.output, Output::Playing(_)) {
                self.try_start_next(t, rate, channels, clock);
            }
            if matches!(self.output, Output::Playing(_)) {
                self.emit_active_frame(out, frame_index, channels, rate);
            } else {
                self.emit_gap_frame(out, frame_index, channels, rate);
            }
        }
    }

    fn try_start_next(&mut self, t: LocalTime, rate: i64, channels: usize, clock: &mut Clock) {
        let mut dropped_stale = false;
        loop {
            self.drop_stale(t, rate, clock, &mut dropped_stale);
            let Some(Queued::Sound(front)) = self.queue.front() else {
                return;
            };
            let Some(start) = self.start_decision(front, t, rate, clock) else {
                return;
            };
            let Some(Queued::Sound(chunk)) = self.queue.pop_front() else {
                return;
            };
            if start.skip < chunk.frames(channels) {
                self.start(chunk, start, rate, channels, clock);
                return;
            }
            self.recycle_chunk(chunk);
        }
    }

    /// Takes the silent marks that are due, and drops sound whose due time
    /// passed by more than the maximum catch-up while newer audio is queued.
    /// Once one is dropped, so is every past-due sound behind it.
    fn drop_stale(&mut self, t: LocalTime, rate: i64, clock: &Clock, dropped_stale: &mut bool) {
        while let Some(front) = self.queue.front() {
            let due = clock.due_at(front.capture());
            match front {
                Queued::Silence { capture } => {
                    if due > t {
                        return;
                    }
                    let capture = *capture;
                    self.queue.pop_front();
                    self.enter_silence(capture, due, rate);
                }
                Queued::Sound(_) => {
                    let late = t - due;
                    let stale = late > MAX_CATCH_UP_MICROS || (*dropped_stale && late > 0);
                    if !stale || self.queue.len() == 1 {
                        return;
                    }
                    if let Some(Queued::Sound(chunk)) = self.queue.pop_front() {
                        self.count_dropped(&chunk);
                        self.recycle_chunk(chunk);
                        *dropped_stale = true;
                    }
                }
            }
        }
    }

    /// Whether `front` starts at `t`, and how. `None` waits.
    fn start_decision(
        &self,
        front: &PreparedChunk,
        t: LocalTime,
        rate: i64,
        clock: &Clock,
    ) -> Option<Start> {
        let due = clock.due_at(front.capture);
        let early_allowed =
            matches!(self.output, Output::Ended) && due - t <= CONTIGUOUS_TOLERANCE_MICROS;
        if due > t && !early_allowed {
            return None;
        }
        let was_silent = matches!(self.output, Output::Silence);
        let continues = match self.output {
            Output::Concealing { .. } => true,
            Output::Ended => (t - due).abs() <= CONTIGUOUS_TOLERANCE_MICROS,
            _ => false,
        };
        let capture_numer = front.capture.micros() as i128 * rate as i128;
        let mut skip = 0usize;
        if was_silent && front.held_back && t > due {
            skip = frames_between(t, due, rate);
        }
        if let Some(rendered) = self.rendered_capture_numer
            && rendered > capture_numer
        {
            // A chunk that continues the last one plays whole; the clock takes the difference.
            let overlap_micros = (rendered - capture_numer) / rate as i128;
            if !continues || overlap_micros > CONTIGUOUS_TOLERANCE_MICROS as i128 {
                let needed = (rendered - capture_numer + FRAME_STEP - 1) / FRAME_STEP;
                skip = skip.max(usize::try_from(needed).unwrap_or(usize::MAX));
            }
        }
        let capture_numer = capture_numer + skip as i128 * FRAME_STEP;
        let drift_micros = if !was_silent {
            let capture = CaptureTime::from_micros((capture_numer / rate as i128) as i64);
            t - clock.due_at(capture)
        } else if front.held_back {
            0
        } else {
            (t - due).max(0)
        };
        Some(Start {
            due,
            skip,
            drift_micros,
            capture_numer,
            is_break: !was_silent && !continues && self.has_audio_history,
        })
    }

    fn start(
        &mut self,
        chunk: PreparedChunk,
        start: Start,
        rate: i64,
        channels: usize,
        clock: &mut Clock,
    ) {
        if start.drift_micros != 0 {
            clock.shift_micros(start.drift_micros);
        }
        let length =
            crossfade_samples(rate as u32).min(chunk.frames(channels).saturating_sub(start.skip));
        let join_next = std::mem::take(&mut self.join_next);
        let blend_len = match self.output {
            Output::Concealing { played } => {
                self.blend_from_repetition(played, length, channels, rate);
                length
            }
            _ if join_next => self.blend_from_tail(length, channels),
            _ => 0,
        };
        self.count_concealed();
        debug_assert!(
            self.rendered_capture_numer.is_none_or(|rendered| {
                (rendered - start.capture_numer) / rate as i128
                    <= CONTIGUOUS_TOLERANCE_MICROS as i128
            }),
            "capture time went back past the contiguous tolerance"
        );
        self.rendered_capture_numer = Some(start.capture_numer);
        if start.is_break {
            self.breaks = self.breaks.saturating_add(1);
        }
        self.last_period.clear();
        self.last_period.extend_from_slice(&chunk.period);
        self.has_audio_history = true;
        self.position = Some((chunk.capture, start.due));
        self.output = Output::Playing(ActiveChunk {
            chunk,
            frame_pos: start.skip,
            blend_len,
            blend_pos: 0,
            silent_after: false,
        });
    }

    /// Fills `blend_from` with the next `length` frames of the concealment.
    fn blend_from_repetition(&mut self, played: usize, length: usize, channels: usize, rate: i64) {
        let fade_frames = samples_for(CONCEALMENT_FADE_MS, rate as u32);
        self.blend_from.clear();
        self.blend_from.resize(length * channels, 0.0);
        for i in 0..length {
            for channel in 0..channels {
                let (sample, gain) = faded_period_sample(
                    &self.last_period,
                    channels,
                    channel,
                    played + i,
                    fade_frames,
                );
                self.blend_from[i * channels + channel] = sample * gain as f32;
            }
        }
    }

    /// Fills `blend_from` with the end of the tail, at most `length` frames of
    /// it, and returns how many.
    fn blend_from_tail(&mut self, length: usize, channels: usize) -> usize {
        let length = length.min(self.tail.len() / channels);
        let start = self.tail.len() - length * channels;
        self.blend_from.clear();
        self.blend_from
            .extend_from_slice(self.tail.get(start..).unwrap_or_default());
        length
    }

    /// No concealment and no join from here to the next chunk.
    fn fall_silent(&mut self) {
        match &mut self.output {
            Output::Playing(active) => active.silent_after = true,
            output => *output = Output::Silence,
        }
        self.last_period.clear();
        self.join_next = false;
    }

    fn enter_silence(&mut self, capture: CaptureTime, due: LocalTime, rate: i64) {
        self.fall_silent();
        self.position = Some((capture, due));
        if self.has_audio_history {
            let marker_numer = capture.micros() as i128 * rate as i128;
            self.rendered_capture_numer = Some(
                self.rendered_capture_numer
                    .map_or(marker_numer, |rendered| rendered.max(marker_numer)),
            );
        }
    }

    fn emit_active_frame(
        &mut self,
        out: &mut [f32],
        frame_index: usize,
        channels: usize,
        rate: i64,
    ) {
        let base = frame_index * channels;
        let Some(slice) = out.get_mut(base..base.saturating_add(channels)) else {
            return;
        };
        let finished = {
            let Output::Playing(active) = &mut self.output else {
                return;
            };
            let blending = active.blend_pos < active.blend_len;
            let weight = if blending {
                crossfade_weight(active.blend_pos, active.blend_len)
            } else {
                0.0
            };
            let offset = active.frame_pos * channels;
            for (channel, slot) in slice.iter_mut().enumerate() {
                let dry = active
                    .chunk
                    .pcm
                    .get(offset + channel)
                    .copied()
                    .unwrap_or(0.0);
                *slot = if blending {
                    let from = self
                        .blend_from
                        .get(active.blend_pos * channels + channel)
                        .copied()
                        .unwrap_or(0.0);
                    (from as f64 * (1.0 - weight) + dry as f64 * weight) as f32
                } else {
                    dry
                };
            }
            active.frame_pos += 1;
            if blending {
                active.blend_pos += 1;
            }
            active.frame_pos >= active.chunk.frames(channels)
        };
        self.advance_rendered_capture();
        if finished
            && let Output::Playing(done) = std::mem::replace(&mut self.output, Output::Ended)
        {
            if done.silent_after {
                self.output = Output::Silence;
            }
            self.capture_tail(&done.chunk, channels, rate as u32);
            self.recycle_chunk(done.chunk);
        }
    }

    fn capture_tail(&mut self, chunk: &PreparedChunk, channels: usize, sample_rate: u32) {
        let frames = chunk.frames(channels);
        let length = crossfade_samples(sample_rate).min(frames);
        self.tail.clear();
        for frame in frames - length..frames {
            for channel in 0..channels {
                self.tail.push(
                    chunk
                        .pcm
                        .get(frame * channels + channel)
                        .copied()
                        .unwrap_or(0.0),
                );
            }
        }
    }

    fn emit_gap_frame(&mut self, out: &mut [f32], frame_index: usize, channels: usize, rate: i64) {
        let fade_frames = samples_for(CONCEALMENT_FADE_MS, rate as u32);
        if matches!(self.output, Output::Ended) {
            self.output = if self.last_period.is_empty() || fade_frames == 0 {
                Output::Idle
            } else {
                Output::Concealing { played: 0 }
            };
        }
        let Output::Concealing { played } = self.output else {
            return;
        };
        let base = frame_index * channels;
        if let Some(slice) = out.get_mut(base..base.saturating_add(channels)) {
            for (channel, slot) in slice.iter_mut().enumerate() {
                let (sample, gain) =
                    faded_period_sample(&self.last_period, channels, channel, played, fade_frames);
                *slot = (f64::from(sample) * gain) as f32;
            }
        }
        self.output = if played + 1 < fade_frames {
            Output::Concealing { played: played + 1 }
        } else {
            Output::Faded
        };
    }

    fn advance_rendered_capture(&mut self) {
        if let Some(numer) = self.rendered_capture_numer.as_mut() {
            *numer += FRAME_STEP;
        }
    }

    /// Whether a silent mark has taken effect and no sound is queued behind it.
    pub(crate) fn is_silent(&self) -> bool {
        let silence = matches!(
            &self.output,
            Output::Silence
                | Output::Playing(ActiveChunk {
                    silent_after: true,
                    ..
                })
        );
        silence
            && self
                .queue
                .iter()
                .all(|queued| matches!(queued, Queued::Silence { .. }))
    }

    /// Output minus source time of the playing and queued sound that the clock
    /// has yet to take. The clock takes a chunk's difference when the next one
    /// starts, so the playing chunk counts whole. A silent mark absorbs the
    /// difference of the sound before it.
    pub(crate) fn unclocked_micros(&self) -> i64 {
        let Some(format) = self.format else {
            return 0;
        };
        let difference = |chunk: &PreparedChunk| chunk.output_micros(format) - chunk.source_micros;
        let playing = match &self.output {
            Output::Playing(active) if !active.silent_after => difference(&active.chunk),
            _ => 0,
        };
        self.queue
            .iter()
            .fold(playing, |total, queued| match queued {
                Queued::Sound(chunk) => total.saturating_add(difference(chunk)),
                Queued::Silence { .. } => 0,
            })
    }

    pub(crate) fn position(&self) -> Option<(CaptureTime, LocalTime)> {
        self.position
    }

    pub(crate) fn audio_active(&self, now: LocalTime) -> bool {
        self.position
            .is_some_and(|(_, at)| now - at <= POSITION_STALE_MICROS)
    }

    pub(crate) fn breaks(&self) -> u32 {
        self.breaks
    }

    pub(crate) fn shed_micros(&self) -> i64 {
        self.shed_micros
    }

    pub(crate) fn concealed_micros(&self) -> i64 {
        self.concealed_micros
    }
}

fn frames_between(later: LocalTime, earlier: LocalTime, rate: i64) -> usize {
    let delta = later.micros().saturating_sub(earlier.micros()).max(0);
    let frames = (delta as i128 * rate as i128 + 999_999) / 1_000_000;
    usize::try_from(frames.max(0)).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::test_support::{CHUNK_FRAMES, SAMPLE_RATE as RATE, sine_chunk};

    fn mono_chunk(value: f32) -> AudioChunk {
        AudioChunk::new(vec![value; CHUNK_FRAMES], RATE, 1)
    }

    fn settle_clock(capture: i64, due: i64) -> Clock {
        Clock::from_origin(
            CaptureTime::from_micros(capture),
            LocalTime::from_micros(due),
        )
    }

    fn push(
        buffer: &mut AudioBuffer,
        capture: i64,
        chunk: AudioChunk,
        held_back: bool,
        clock: &Clock,
    ) {
        let capture = CaptureTime::from_micros(capture);
        let chunk = CheckedChunk::new(chunk).unwrap();
        if !buffer.accept(capture, chunk.format) {
            return;
        }
        if chunk.silent {
            buffer.push_silence(capture, clock);
        } else {
            buffer.push_decoded(capture, &chunk, held_back, clock);
        }
    }

    fn render_all(
        buffer: &mut AudioBuffer,
        frames: usize,
        heard_at: i64,
        clock: &mut Clock,
    ) -> Vec<f32> {
        let mut out = vec![0.0f32; frames];
        buffer.render(&mut out, LocalTime::from_micros(heard_at), clock);
        out
    }

    #[test]
    fn duplicate_and_late_chunks_are_refused() {
        // Arrange
        let mut buffer = AudioBuffer::new(0);
        let mut clock = settle_clock(0, 1_000_000);
        buffer.set_format(AudioFormat {
            sample_rate: RATE,
            channels: 1,
        });

        // Act
        push(&mut buffer, 20_000, mono_chunk(0.5), false, &clock);
        push(&mut buffer, 20_000, mono_chunk(-0.5), false, &clock);
        push(&mut buffer, 10_000, mono_chunk(-0.5), false, &clock);
        let out = render_all(&mut buffer, CHUNK_FRAMES, 1_020_000, &mut clock);

        // Assert: the first chunk's content plays, and the later duplicates did not replace it
        assert!(out.iter().all(|sample| (*sample - 0.5).abs() < 1e-6));
        assert_eq!(
            buffer.queue.len() + usize::from(matches!(buffer.output, Output::Playing(_))),
            0
        );
    }

    #[test]
    fn a_silent_mark_plays_silence_without_concealment_or_a_break() {
        // Arrange
        let mut buffer = AudioBuffer::new(0);
        let mut clock = settle_clock(0, 0);
        buffer.set_format(AudioFormat {
            sample_rate: RATE,
            channels: 1,
        });
        push(&mut buffer, 0, sine_chunk(), false, &clock);
        push(
            &mut buffer,
            20_000,
            AudioChunk::silent(RATE, 1, CHUNK_FRAMES),
            false,
            &clock,
        );
        push(&mut buffer, 120_000, mono_chunk(0.4), true, &clock);

        // Act
        let first = render_all(&mut buffer, CHUNK_FRAMES, 0, &mut clock);
        let mut middle = Vec::new();
        for block in 0..5 {
            middle.extend(render_all(
                &mut buffer,
                480,
                20_000 + block * 10_000,
                &mut clock,
            ));
        }
        let resumed = render_all(&mut buffer, CHUNK_FRAMES, 120_000, &mut clock);

        // Assert: the middle is zero, no break, no concealed time; resume plays
        assert!(first.iter().any(|sample| *sample != 0.0));
        assert!(middle.iter().all(|sample| *sample == 0.0));
        assert!(resumed.iter().all(|sample| (*sample - 0.4).abs() < 1e-6));
        assert_eq!(buffer.breaks(), 0);
        assert_eq!(buffer.concealed_micros(), 0);
    }

    #[test]
    fn concealment_repeats_the_last_period_fades_over_300_ms_and_then_silences() {
        // Arrange
        let mut buffer = AudioBuffer::new(0);
        let mut clock = settle_clock(0, 0);
        buffer.set_format(AudioFormat {
            sample_rate: RATE,
            channels: 1,
        });
        push(&mut buffer, 0, sine_chunk(), false, &clock);
        let first = render_all(&mut buffer, CHUNK_FRAMES, 0, &mut clock);

        // Act: run out without a following chunk for 500 ms
        let faded = render_all(&mut buffer, 480 * 50, 20_000, &mut clock);

        // Assert: first 300 ms are non-zero, then silence
        assert!(first.iter().any(|sample| *sample != 0.0));
        let conceal_end = 480 * 30;
        assert!(faded[..conceal_end].iter().any(|sample| *sample != 0.0));
        assert!(faded[conceal_end..].iter().all(|sample| *sample == 0.0));
        buffer.flush();
        assert_eq!(buffer.concealed_micros(), 300_000);
    }

    #[test]
    fn a_chunk_arriving_after_the_repetition_fades_is_a_break() {
        // Arrange
        let mut buffer = AudioBuffer::new(0);
        let mut clock = settle_clock(0, 0);
        buffer.set_format(AudioFormat {
            sample_rate: RATE,
            channels: 1,
        });
        push(&mut buffer, 0, sine_chunk(), false, &clock);
        render_all(&mut buffer, CHUNK_FRAMES, 0, &mut clock);
        render_all(&mut buffer, 480 * 60, 20_000, &mut clock);
        push(&mut buffer, 520_000, mono_chunk(0.2), false, &clock);

        // Act
        let out = render_all(&mut buffer, CHUNK_FRAMES, 640_000, &mut clock);

        // Assert
        assert!(out.iter().any(|sample| (*sample - 0.2).abs() < 1e-6));
        assert_eq!(buffer.breaks(), 1);
        assert_eq!(buffer.concealed_micros(), 300_000);
    }

    #[test]
    fn a_gap_in_capture_time_is_played_as_silence_after_the_fade() {
        // Arrange
        let mut buffer = AudioBuffer::new(0);
        let mut clock = settle_clock(0, 0);
        buffer.set_format(AudioFormat {
            sample_rate: RATE,
            channels: 1,
        });
        push(&mut buffer, 0, sine_chunk(), false, &clock);
        push(&mut buffer, 1_000_000, mono_chunk(0.3), false, &clock);
        let first = render_all(&mut buffer, CHUNK_FRAMES, 0, &mut clock);

        // Act
        let out = render_all(&mut buffer, 480 * 103, 20_000, &mut clock);

        // Assert: 300 ms of concealment then silence before the next chunk at its due time
        let silence_start = 480 * 30;
        let next_start = 47_040;
        assert!(first.iter().any(|sample| *sample != 0.0));
        assert!(
            out[silence_start..next_start]
                .iter()
                .all(|sample| *sample == 0.0)
        );
        assert!(
            out[next_start..next_start + CHUNK_FRAMES]
                .iter()
                .any(|sample| (*sample - 0.3).abs() < 1e-6)
        );
    }

    #[test]
    fn shedding_drops_the_oldest_queued_audio_and_counts_its_source_time_once() {
        // Arrange
        let mut buffer = AudioBuffer::new(0);
        let clock = settle_clock(0, 0);
        buffer.set_format(AudioFormat {
            sample_rate: RATE,
            channels: 1,
        });
        for index in 0..3 {
            push(
                &mut buffer,
                index * 20_000,
                mono_chunk(0.5 + index as f32),
                false,
                &clock,
            );
        }

        // Act
        let dropped = buffer.shed_front(40_000);

        // Assert: two 20 ms chunks are dropped, counted once, and the newest stays.
        assert_eq!(dropped, 40_000);
        assert_eq!(buffer.shed_micros(), 40_000);
        assert_eq!(buffer.queue.len(), 1);
        assert_eq!(buffer.queue.front().unwrap().capture().micros(), 40_000);
        assert!(buffer.join_next);
    }

    #[test]
    fn a_shed_silent_mark_leaves_the_pause_after_it_silent() {
        // Arrange: a sound is playing, a mark and the sound after a pause wait
        let mut buffer = AudioBuffer::new(0);
        let mut clock = settle_clock(0, 0);
        push(&mut buffer, 0, sine_chunk(), false, &clock);
        render_all(&mut buffer, CHUNK_FRAMES / 2, 0, &mut clock);
        push(
            &mut buffer,
            20_000,
            AudioChunk::silent(RATE, 1, CHUNK_FRAMES),
            false,
            &clock,
        );
        push(&mut buffer, 500_000, mono_chunk(0.3), true, &clock);

        // Act: shed the mark alone, then play out the sound and the pause
        buffer.shed_front(1);
        render_all(&mut buffer, CHUNK_FRAMES / 2, 10_000, &mut clock);
        let pause = render_all(&mut buffer, 480 * 40, 20_000, &mut clock);

        // Assert
        assert!(pause.iter().all(|sample| *sample == 0.0));
        assert_eq!(buffer.breaks(), 0);
    }

    #[test]
    fn shedding_stretched_audio_removes_at_most_the_asked_playing_time() {
        // Arrange
        let mut buffer = AudioBuffer::new(0);
        let clock = settle_clock(0, 0);
        buffer.set_format(AudioFormat {
            sample_rate: RATE,
            channels: 1,
        });
        buffer.set_compression_rate(1.0 / 1.1);
        for index in 0..30 {
            push(&mut buffer, index * 20_000, sine_chunk(), false, &clock);
        }
        let before = buffer.shed_micros();

        // Act
        let source = buffer.shed_front(300_000);

        // Assert: the longest chunk is 20 ms and a 10 ms period
        let playing_time = buffer.shed_micros() - before;
        assert!(
            (270_001..=300_000).contains(&playing_time),
            "{playing_time}"
        );
        assert!(source < playing_time);
    }

    #[test]
    fn a_silent_mark_pushed_out_by_the_queue_limit_leaves_the_pause_silent() {
        // Arrange: the sound before the mark is playing
        let mut buffer = AudioBuffer::new(0);
        let mut clock = settle_clock(0, 0);
        push(&mut buffer, 0, sine_chunk(), false, &clock);
        let mark = AudioChunk::silent(RATE, 1, CHUNK_FRAMES);
        push(&mut buffer, 20_000, mark, false, &clock);
        render_all(&mut buffer, CHUNK_FRAMES / 2, 0, &mut clock);

        // Act: a chunk further ahead than the queue may span
        push(&mut buffer, 16_000_000, sine_chunk(), false, &clock);
        render_all(&mut buffer, CHUNK_FRAMES / 2, 10_000, &mut clock);
        let pause = render_all(&mut buffer, CHUNK_FRAMES, 20_000, &mut clock);
        render_all(&mut buffer, CHUNK_FRAMES, 16_000_000, &mut clock);

        // Assert
        assert!(pause.iter().all(|sample| *sample == 0.0));
        assert_eq!(buffer.breaks(), 0);
        assert_eq!(buffer.concealed_micros(), 0);
    }

    #[test]
    fn stale_front_chunks_are_dropped_at_render_without_moving_the_clock() {
        // Arrange
        let mut buffer = AudioBuffer::new(0);
        let mut clock = settle_clock(0, 0);
        buffer.set_format(AudioFormat {
            sample_rate: RATE,
            channels: 1,
        });
        let offset = clock.offset_micros();
        for capture in [0, 20_000, 40_000, 1_000_000] {
            push(&mut buffer, capture, mono_chunk(0.5), false, &clock);
        }

        // Act
        render_all(&mut buffer, CHUNK_FRAMES, 500_000, &mut clock);

        // Assert: the three chunks whose due time passed by more than 400 ms are
        // dropped, the future chunk stays, the clock is unchanged, and shed is
        // counted once.
        assert_eq!(buffer.shed_micros(), 60_000);
        assert_eq!(buffer.queue.len(), 1);
        assert_eq!(buffer.queue.front().unwrap().capture().micros(), 1_000_000);
        assert_eq!(clock.offset_micros(), offset);
    }

    #[test]
    fn a_full_queue_drops_its_oldest_chunk_not_the_new_one() {
        // Arrange
        let mut buffer = AudioBuffer::new(0);
        let clock = settle_clock(0, 0);
        buffer.set_format(AudioFormat {
            sample_rate: RATE,
            channels: 1,
        });
        for index in 0..MAX_QUEUED {
            push(
                &mut buffer,
                index as i64 * 1_000,
                mono_chunk(0.5),
                false,
                &clock,
            );
        }

        // Act
        push(
            &mut buffer,
            MAX_QUEUED as i64 * 1_000,
            mono_chunk(0.75),
            false,
            &clock,
        );

        // Assert
        assert_eq!(buffer.queue.len(), MAX_QUEUED);
        assert_eq!(buffer.queue.front().unwrap().capture().micros(), 1_000);
        assert_eq!(
            buffer.queue.back().unwrap().capture().micros(),
            MAX_QUEUED as i64 * 1_000
        );
        assert_eq!(buffer.shed_micros(), 20_000);
    }

    #[test]
    fn the_queue_holds_at_most_its_duration_limit() {
        // Arrange
        let mut buffer = AudioBuffer::new(20_000_000);
        let clock = settle_clock(0, 0);
        let limit = 25_000_000;

        // Act
        for capture in [0, 1_000_000, limit, limit + 1] {
            push(&mut buffer, capture, mono_chunk(0.5), false, &clock);
        }

        // Assert: only the chunk older than the limit is dropped
        assert_eq!(buffer.queue.len(), 3);
        assert_eq!(buffer.queue.front().unwrap().capture().micros(), 1_000_000);
    }

    #[test]
    fn compression_shortens_chunks_and_reports_the_shed_time() {
        // Arrange
        let mut buffer = AudioBuffer::new(0);
        let clock = settle_clock(0, 0);
        buffer.set_format(AudioFormat {
            sample_rate: RATE,
            channels: 1,
        });
        buffer.set_compression_rate(1.1);

        // Act
        for index in 0..4 {
            push(&mut buffer, index * 20_000, sine_chunk(), false, &clock);
        }

        // Assert
        let frames: usize = buffer
            .queue
            .iter()
            .map(|queued| match queued {
                Queued::Sound(chunk) => chunk.frames(1),
                Queued::Silence { .. } => 0,
            })
            .sum();
        assert!(frames < 4 * CHUNK_FRAMES);
        assert!(buffer.shed_micros() > 0);
    }

    #[test]
    fn slow_down_lengthens_chunks() {
        // Arrange
        let mut buffer = AudioBuffer::new(0);
        let clock = settle_clock(0, 0);
        buffer.set_format(AudioFormat {
            sample_rate: RATE,
            channels: 1,
        });
        buffer.set_compression_rate(1.0 / 1.1);

        // Act
        for index in 0..4 {
            push(&mut buffer, index * 20_000, sine_chunk(), false, &clock);
        }

        // Assert
        let frames: usize = buffer
            .queue
            .iter()
            .map(|queued| match queued {
                Queued::Sound(chunk) => chunk.frames(1),
                Queued::Silence { .. } => 0,
            })
            .sum();
        assert!(frames > 4 * CHUNK_FRAMES);
    }

    #[test]
    fn a_format_change_restarts_the_audio_buffer() {
        // Arrange
        let mut buffer = AudioBuffer::new(0);
        let clock = settle_clock(0, 0);
        buffer.set_format(AudioFormat {
            sample_rate: RATE,
            channels: 1,
        });
        push(&mut buffer, 0, mono_chunk(0.5), false, &clock);

        // Act
        let stereo = AudioChunk::new(vec![0.25; 480 * 2], 24_000, 2);
        push(&mut buffer, 20_000, stereo, false, &clock);

        // Assert
        assert_eq!(
            buffer.format(),
            Some(AudioFormat {
                sample_rate: 24_000,
                channels: 2
            })
        );
        assert_eq!(buffer.queue.len(), 1);
        assert!(matches!(buffer.output, Output::Idle));
    }

    proptest! {
        #[test]
        fn the_captured_time_of_what_is_rendered_goes_back_at_most_the_contiguous_tolerance(
            chunks in proptest::collection::vec((1i64..9_000, 1usize..12_000, prop::bool::ANY), 1..40),
            shift in -500i64..500,
        ) {
            // Arrange
            let mut buffer = AudioBuffer::new(0);
            buffer.set_format(AudioFormat { sample_rate: RATE, channels: 1 });
            let mut clock = settle_clock(0, 0);
            let mut clock_shift = shift * 1_000;
            let mut previous_capture = 0i64;
            for (gap, frames, silent) in chunks {
                previous_capture += gap;
                if silent {
                    push(&mut buffer, previous_capture, AudioChunk::silent(RATE, 1, CHUNK_FRAMES), false, &clock);
                } else {
                    let chunk = AudioChunk::new(vec![0.5; frames], RATE, 1);
                    push(&mut buffer, previous_capture, chunk, false, &clock);
                }
                if clock_shift != 0 {
                    clock.shift_micros(clock_shift);
                    clock_shift /= 2;
                }
                let mut out = vec![0.0f32; 480];

                // Act / Assert: `render` asserts it where it moves the position
                buffer.render(&mut out, LocalTime::from_micros(previous_capture), &mut clock);
            }
        }
    }
}

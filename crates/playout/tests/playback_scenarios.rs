use std::time::Duration;

use playout::*;
use proptest::prelude::*;

/// A low sample rate keeps the simulated PCM small; every assertion is in time.
const RATE: u32 = 200;
const CHUNK_FRAMES: usize = 4;
const CHUNK_MICROS: i64 = 20_000;
const RENDER_MICROS: i64 = 20_000;
const RENDER_FRAMES: usize = 4;
const LATENCY_MICROS: i64 = 40_000;
const T0: i64 = 1_000_000_000;
const TONE_HZ: f64 = 100.0;

struct Rng(u64);

impl Rng {
    fn next(&mut self, n: i64) -> i64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as i64
    }
}

struct Arrival {
    at: i64,
    capture: i64,
    template: usize,
}

struct Snapshot {
    render_at: i64,
    buffer_micros: Option<i64>,
    target_micros: i64,
}

struct Outcome {
    stats: PlayoutStats,
    snapshots: Vec<Snapshot>,
    resumes: Vec<(i64, i64)>,
    zero_times: Vec<i64>,
    nonzero_times: Vec<i64>,
    lost_chunks: i64,
}

impl Outcome {
    fn snapshot_at(&self, render_at: i64) -> &Snapshot {
        self.snapshots
            .iter()
            .find(|snapshot| snapshot.render_at == render_at)
            .expect("snapshot at the requested time")
    }

    fn buffer_and_target(&self) -> (i64, i64) {
        let buffer = self
            .stats
            .buffer
            .expect("clock open")
            .as_micros()
            .try_into()
            .expect("buffer fits i64");
        let target = self
            .stats
            .target_buffer
            .as_micros()
            .try_into()
            .expect("target fits i64");
        (buffer, target)
    }
}

fn simulate(
    seconds: i64,
    ppm: i64,
    delay: impl FnMut(i64, &mut Rng) -> Option<i64>,
    renders: impl Fn(i64) -> bool,
) -> Outcome {
    simulate_probed(seconds, ppm, delay, renders, &[])
}

fn simulate_probed(
    seconds: i64,
    ppm: i64,
    mut delay: impl FnMut(i64, &mut Rng) -> Option<i64>,
    renders: impl Fn(i64) -> bool,
    snapshot_times: &[i64],
) -> Outcome {
    let mut rng = Rng(42);
    let mut playout = LivePlayout::new(BufferPolicy::default());
    playout.set_output_latency(Duration::from_micros(LATENCY_MICROS as u64));
    let templates: Vec<Vec<f32>> = (0..5)
        .map(|chunk| {
            let start = (chunk * CHUNK_FRAMES) as f64;
            (0..CHUNK_FRAMES)
                .map(|index| {
                    ((start + index as f64) * TONE_HZ * std::f64::consts::TAU / RATE as f64).sin()
                        as f32
                        * 0.5
                })
                .collect()
        })
        .collect();
    let mut schedule = Vec::new();
    let mut last = 0i64;
    let mut lost_chunks = 0i64;
    let mut n = 0i64;
    while n * CHUNK_MICROS < seconds * 1_000_000 {
        let sent = n * CHUNK_MICROS;
        let sent_local = sent + sent * ppm / 1_000_000;
        if let Some(d) = delay(sent, &mut rng) {
            last = (sent_local + CHUNK_MICROS + d).max(last);
            schedule.push(Arrival {
                at: last,
                capture: sent,
                template: (n % 5) as usize,
            });
        } else {
            lost_chunks += 1;
        }
        n += 1;
    }

    let mut out = vec![0.0f32; RENDER_FRAMES];
    let mut next = 0usize;
    let mut snapshots = Vec::new();
    let mut resumes = Vec::new();
    let mut zero_times = Vec::new();
    let mut nonzero_times = Vec::new();
    let mut was_silent = true;
    let mut t = 0i64;
    while t < seconds * 1_000_000 {
        while next < schedule.len() && schedule[next].at <= t {
            let arrival = &schedule[next];
            let chunk = AudioChunk::new(templates[arrival.template].clone(), RATE, 1);
            playout.push_audio(
                CaptureTime::from_micros(arrival.capture),
                chunk,
                LocalTime::from_micros(T0 + arrival.at),
            );
            next += 1;
        }
        if renders(t) {
            playout.render_audio(&mut out, LocalTime::from_micros(T0 + t + LATENCY_MICROS));
            let silent = out.iter().all(|sample| *sample == 0.0);
            if silent {
                zero_times.push(t);
            } else {
                nonzero_times.push(t);
                if was_silent {
                    let concealed = playout.stats().concealed;
                    resumes.push((t, i64::try_from(concealed.as_micros()).unwrap_or(i64::MAX)));
                }
            }
            was_silent = silent;
        }
        if snapshot_times.contains(&t) {
            let stats = playout.stats();
            snapshots.push(Snapshot {
                render_at: t,
                buffer_micros: stats
                    .buffer
                    .map(|buffer| i64::try_from(buffer.as_micros()).unwrap_or(i64::MAX)),
                target_micros: i64::try_from(stats.target_buffer.as_micros()).unwrap_or(i64::MAX),
            });
        }
        t += RENDER_MICROS;
    }
    let stats = playout.stats();
    Outcome {
        stats,
        snapshots,
        resumes,
        zero_times,
        nonzero_times,
        lost_chunks,
    }
}

#[test]
fn an_output_interruption_drops_stale_audio_and_resumes_within_target() {
    // Arrange / Act
    let outcome = simulate_probed(
        80,
        0,
        |_, rng| Some(50_000 + rng.next(20_000)),
        |t| !(24_000_000..34_000_000).contains(&t),
        &[34_500_000],
    );

    // Assert: 500 ms after the output resumes the buffer is near its target, and
    // at most 400 ms of silence follows the resume.
    let snapshot = outcome.snapshot_at(34_500_000);
    let buffer = snapshot.buffer_micros.expect("clock open");
    assert!(
        (buffer - snapshot.target_micros).abs() <= 100_000,
        "buffer {buffer} us, target {} us",
        snapshot.target_micros
    );
    let silence: i64 = outcome
        .zero_times
        .iter()
        .filter(|t| **t >= 34_000_000)
        .count() as i64
        * RENDER_MICROS;
    assert!(silence <= 400_000, "silence after resume {silence} us");
}

#[test]
fn a_network_stall_recovers_without_a_second_gap_or_double_shed() {
    // Arrange / Act
    let outcome = simulate(
        60,
        0,
        |sent, rng| {
            Some(
                50_000
                    + rng.next(20_000)
                    + if (24_000_000..25_000_000).contains(&sent) {
                        25_000_000 - sent
                    } else {
                        0
                    },
            )
        },
        |_| true,
    );

    // Assert: no silence or concealment after the first gap closes, the final
    // buffer is at target, and shed is at most the stall plus 200 ms.
    let gap_closed = outcome
        .nonzero_times
        .iter()
        .copied()
        .find(|t| *t >= 25_000_000)
        .expect("audio resumes after the stall");
    let silence_after: i64 = outcome
        .zero_times
        .iter()
        .filter(|t| **t > gap_closed)
        .count() as i64
        * RENDER_MICROS;
    assert_eq!(silence_after, 0, "silence after the first gap closed");
    let concealed_at_gap_closed = outcome
        .resumes
        .iter()
        .find(|(t, _)| *t >= gap_closed)
        .map(|(_, concealed)| *concealed)
        .expect("concealment snapshot when the gap closes");
    let concealed = i64::try_from(outcome.stats.concealed.as_micros()).unwrap_or(i64::MAX);
    assert_eq!(
        concealed, concealed_at_gap_closed,
        "concealment after the first gap closed"
    );
    let (buffer, target) = outcome.buffer_and_target();
    assert!(
        (buffer - target).abs() <= 40_000,
        "buffer {buffer} us, target {target} us"
    );
    let shed = i64::try_from(outcome.stats.shed.as_micros()).unwrap_or(i64::MAX);
    assert!(shed <= 1_200_000, "shed {shed} us for a 1000 ms stall");
}

#[test]
fn jitter_with_loss_does_not_break_or_over_conceal() {
    // Arrange / Act
    let outcome = simulate(
        60,
        0,
        |_, rng| {
            if rng.next(100) >= 2 {
                Some(50_000 + rng.next(60_000))
            } else {
                None
            }
        },
        |_| true,
    );

    // Assert: no break and concealed time at most 1.5 times the lost audio.
    let stats = outcome.stats;
    assert_eq!(stats.audio_breaks, 0);
    let lost_audio = outcome.lost_chunks * CHUNK_MICROS;
    let concealed = i64::try_from(stats.concealed.as_micros()).unwrap_or(i64::MAX);
    assert!(
        concealed * 2 <= lost_audio * 3,
        "concealed {concealed} us for {lost_audio} us lost"
    );
}

fn check_publisher_clock(ppm: i64) {
    // Arrange / Act
    let outcome = simulate(600, ppm, |_, rng| Some(50_000 + rng.next(20_000)), |_| true);

    // Assert: no silence after sound starts and the buffer stays at target.
    let first_sound = *outcome.nonzero_times.first().expect("audio starts playing");
    let silence_after: i64 = outcome
        .zero_times
        .iter()
        .filter(|t| **t > first_sound)
        .count() as i64
        * RENDER_MICROS;
    assert_eq!(silence_after, 0, "silence after start for {ppm} ppm");
    let (buffer, target) = outcome.buffer_and_target();
    assert!(
        (buffer - target).abs() <= 40_000,
        "buffer {buffer} us, target {target} us for {ppm} ppm"
    );
}

#[test]
fn a_publisher_clock_100_ppm_fast_stays_at_target_without_silence() {
    check_publisher_clock(-100);
}

#[test]
fn a_publisher_clock_100_ppm_slow_stays_at_target_without_silence() {
    check_publisher_clock(100);
}

#[derive(Clone, Debug)]
struct Disturbance {
    pauses: Vec<(i64, i64)>,
    delays: Vec<i64>,
}

const INTERFERENCE_MS: i64 = 14_000;
const STEADY_MS: i64 = 18_000;

fn disturbance() -> impl Strategy<Value = Disturbance> {
    (
        proptest::collection::vec(
            (0i64..INTERFERENCE_MS, 0i64..10_000)
                .prop_map(|(start, duration)| (start, (start + duration).min(INTERFERENCE_MS))),
            0..5,
        ),
        proptest::collection::vec(50i64..2_000, 1..40),
    )
        .prop_map(|(pauses, delays)| Disturbance { pauses, delays })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn steady_arrivals_and_rendering_for_12s_settle_the_buffer_at_target(
        disturbance in disturbance(),
    ) {
        // Arrange
        let Disturbance { pauses, delays } = disturbance;
        let delays_for = |sent: i64| -> i64 {
            let ms = sent / 1_000;
            if ms < INTERFERENCE_MS {
                delays[(sent / CHUNK_MICROS) as usize % delays.len()]
            } else {
                50 + (sent / CHUNK_MICROS % 4) * 5
            }
        };
        let render = |t: i64| {
            let ms = t / 1_000;
            ms >= STEADY_MS || !pauses.iter().any(|(start, end)| ms >= *start && ms < *end)
        };

        // Act
        let outcome = simulate(30, 0, |sent, _| Some(delays_for(sent) * 1_000), render);

        // Assert
        let (buffer, target) = outcome.buffer_and_target();
        prop_assert!(
            (buffer - target).abs() <= 60_000,
            "buffer {} us, target {} us",
            buffer,
            target
        );
    }
}

const VOICE_RATE: u32 = 48_000;
const VOICE_FRAMES: i64 = 960;

/// A tone gliding 180..260 Hz, continuous across chunks, so that a cut or a
/// repeated sample shows as a jump.
fn glide(index: i64) -> f32 {
    let t = index as f64 / f64::from(VOICE_RATE);
    let sweep = std::f64::consts::TAU * 0.5;
    let phase = 220.0 * t - (40.0 / sweep) * (sweep * t).cos();
    ((phase * std::f64::consts::TAU).sin() * 0.5) as f32
}

struct Call {
    shown: usize,
    jumps: usize,
    stats: PlayoutStats,
}

/// 60 s of 20 ms audio, 50 ms on the way, with 25 fps video `video_behind`
/// later. `muted` sends a silent frame every 400 ms in place of sound.
/// `stamp_error` is taken off every second chunk's capture time.
fn call(video_behind: i64, muted: bool, stamp_error: i64) -> Call {
    let mut playout = LivePlayout::default();
    playout.set_output_latency(Duration::from_micros(LATENCY_MICROS as u64));
    let audio_step = if muted { 400_000 } else { CHUNK_MICROS };
    let (mut previous, mut jumps, mut shown) = (0.0f32, 0, 0);
    let mut out = [0.0f32; 480];
    for t in (0..60_000_000i64).step_by(10_000) {
        let now = LocalTime::from_micros(T0 + t);
        let sent = t - 50_000;
        if sent >= 0 && sent % audio_step == 0 {
            let index = sent / CHUNK_MICROS;
            let chunk = if muted {
                AudioChunk::silent(VOICE_RATE, 1, VOICE_FRAMES as usize)
            } else {
                let start = index * VOICE_FRAMES;
                let samples = (start..start + VOICE_FRAMES).map(glide).collect();
                AudioChunk::new(samples, VOICE_RATE, 1)
            };
            let error = index % 2 * stamp_error;
            playout.push_audio(CaptureTime::from_micros(T0 + sent - error), chunk, now);
        }
        let captured = t - 50_000 - video_behind;
        if captured >= 0 && captured % 40_000 == 0 {
            let capture = CaptureTime::from_micros(T0 + captured);
            playout.video_arrived(capture, now);
            if matches!(playout.video_due(capture, now), VideoDue::At(_)) {
                shown += 1;
            }
        }
        playout.render_audio(&mut out, LocalTime::from_micros(T0 + t + LATENCY_MICROS));
        for sample in out {
            // Sound starting out of silence is not a click.
            jumps += usize::from(previous != 0.0 && (sample - previous).abs() > 0.03);
            previous = sample;
        }
    }
    Call {
        shown,
        jumps,
        stats: playout.stats(),
    }
}

fn assert_buffer_reached_target(stats: &PlayoutStats) {
    let buffer = stats.buffer.expect("clock open");
    assert!(
        buffer + Duration::from_millis(40) >= stats.target_buffer,
        "buffer {buffer:?}, target {:?}",
        stats.target_buffer
    );
}

#[test]
fn video_400_ms_behind_the_sound_grows_the_buffer_without_clicks() {
    // Arrange / Act
    let call = call(400_000, false, 0);

    // Assert
    assert_buffer_reached_target(&call.stats);
    assert!(call.shown > 1_000, "{} pictures shown", call.shown);
    assert_eq!(call.jumps, 0);
}

#[test]
fn a_buffer_longer_than_the_old_queue_of_256_chunks_plays() {
    // Arrange: a fixed 6 s buffer of 20 ms chunks
    let buffer = Duration::from_secs(6);
    let mut playout = LivePlayout::new(BufferPolicy {
        minimum: buffer,
        maximum: buffer,
    });
    let mut out = [0.0f32; 480];
    let mut sounding = 0;

    // Act
    for t in (0..20_000_000i64).step_by(10_000) {
        if t % CHUNK_MICROS == 0 {
            playout.push_audio(
                CaptureTime::from_micros(T0 + t),
                AudioChunk::new(vec![0.5; VOICE_FRAMES as usize], VOICE_RATE, 1),
                LocalTime::from_micros(T0 + t),
            );
        }
        playout.render_audio(&mut out, LocalTime::from_micros(T0 + t));
        sounding += usize::from(out.iter().any(|sample| *sample != 0.0));
    }

    // Assert: sound from 6 s on
    assert!(sounding > 1_300, "{sounding} blocks with sound");
}

#[test]
fn a_muted_microphone_still_shows_late_video_and_reaches_the_target() {
    // Arrange / Act
    let call = call(400_000, true, 0);

    // Assert
    assert_buffer_reached_target(&call.stats);
    assert!(call.shown > 1_400, "{} pictures shown", call.shown);
}

#[test]
fn timestamps_off_by_1_ms_make_no_click() {
    // Arrange / Act
    let call = call(0, false, 1_000);

    // Assert
    assert_eq!(call.jumps, 0);
    assert_eq!(call.stats.concealed, Duration::ZERO);
}

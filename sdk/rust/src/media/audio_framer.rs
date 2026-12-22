use std::time::Duration;

use mediapack::AudioLevel;

/// Sample rate and channel count of interleaved PCM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

/// One fixed-length frame of interleaved PCM samples.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioFrame {
    /// Capture time of the frame's first sample, wall-clock µs since the Unix epoch.
    pub timestamp_micros: u64,
    /// Interleaved samples in -1.0..=1.0.
    pub samples: Vec<f32>,
    pub level: AudioLevel,
}

/// Cuts captured PCM into fixed-length frames for an encoder, each with the
/// capture time to pass to `MediaSource::push_audio`.
///
/// Continuous audio is timed by its sample count, so jitter in the capture
/// times does not reach the frames. Counting alone would leave all audio after
/// lost samples early by the loss, so a gap restarts the count at the capture
/// time of the audio after it.
pub struct AudioFramer {
    format: AudioFormat,
    samples_per_frame: usize,
    frame_len: usize,
    anchor_micros: Option<u64>,
    samples_since_anchor: u64,
    pending: Vec<f32>,
}

impl AudioFramer {
    /// Creates a framer emitting frames of `frame` length.
    ///
    /// # Panics
    ///
    /// Panics when `sample_rate` or `channels` is 0, or when `frame` is zero or
    /// not a whole number of samples.
    pub fn new(format: AudioFormat, frame: Duration) -> Self {
        assert!(format.sample_rate > 0, "sample rate must be positive");
        assert!(format.channels > 0, "channel count must be positive");
        let scaled = u128::from(format.sample_rate) * frame.as_nanos();
        assert!(
            scaled > 0 && scaled.is_multiple_of(1_000_000_000),
            "frame duration must be a whole number of samples"
        );
        let samples_per_frame = usize::try_from(scaled / 1_000_000_000)
            .expect("frame length exceeds addressable memory");
        let frame_len = samples_per_frame
            .checked_mul(usize::from(format.channels))
            .expect("frame length exceeds addressable memory");
        Self {
            format,
            samples_per_frame,
            frame_len,
            anchor_micros: None,
            samples_since_anchor: 0,
            pending: Vec::new(),
        }
    }

    /// Adds interleaved samples captured at `capture_micros` (wall-clock µs
    /// since the Unix epoch) and returns the frames they complete.
    ///
    /// Samples captured later than the end of the previous ones by more than
    /// 20 ms, or by more than their own duration if that is longer, follow a
    /// gap: the incomplete frame before it is dropped. Earlier ones are taken
    /// as continuous, so timestamps never go back.
    ///
    /// # Panics
    ///
    /// Panics when `samples.len()` is not a multiple of the channel count.
    pub fn push(&mut self, capture_micros: u64, samples: &[f32]) -> Vec<AudioFrame> {
        let channels = usize::from(self.format.channels);
        assert!(
            samples.len().is_multiple_of(channels),
            "samples must hold a whole number of interleaved frames"
        );
        if samples.is_empty() {
            return Vec::new();
        }
        let push_samples = (samples.len() / channels) as u64;
        let sample_rate = u128::from(self.format.sample_rate);
        let anchor = match self.anchor_micros {
            Some(anchor) => {
                let expected = u128::from(anchor)
                    + u128::from(self.samples_since_anchor) * 1_000_000 / sample_rate;
                let push_duration = u128::from(push_samples) * 1_000_000 / sample_rate;
                let tolerance = push_duration.max(20_000);
                if u128::from(capture_micros) > expected + tolerance {
                    self.pending.clear();
                    self.samples_since_anchor = 0;
                    self.anchor_micros = Some(capture_micros);
                    capture_micros
                } else {
                    anchor
                }
            }
            None => {
                self.anchor_micros = Some(capture_micros);
                capture_micros
            }
        };
        self.pending.extend_from_slice(samples);
        self.samples_since_anchor += push_samples;
        let pending_frames = (self.pending.len() / channels) as u64;
        let mut frame_offset = self.samples_since_anchor - pending_frames;
        let mut frames = Vec::new();
        while self.pending.len() >= self.frame_len {
            let frame_samples: Vec<f32> = self.pending.drain(..self.frame_len).collect();
            let timestamp_micros =
                anchor + (u128::from(frame_offset) * 1_000_000 / sample_rate) as u64;
            let level = audio_level(&frame_samples);
            frames.push(AudioFrame {
                timestamp_micros,
                samples: frame_samples,
                level,
            });
            frame_offset += self.samples_per_frame as u64;
        }
        frames
    }
}

fn audio_level(samples: &[f32]) -> AudioLevel {
    let sum_of_squares: f64 = samples
        .iter()
        .map(|&sample| f64::from(sample) * f64::from(sample))
        .sum();
    let rms = (sum_of_squares / samples.len() as f64).sqrt();
    let level = if rms > 0.0 {
        (-20.0 * rms.log10()).round().clamp(0.0, 127.0) as u8
    } else {
        127
    };
    AudioLevel {
        level,
        voice_activity: level <= 50,
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const ANCHOR: u64 = 1_000_000;

    fn format(sample_rate: u32, channels: u16) -> AudioFormat {
        AudioFormat {
            sample_rate,
            channels,
        }
    }

    #[test]
    fn continuous_10_ms_pushes_give_20_ms_frames_20_ms_apart() {
        // Arrange
        let mut framer = AudioFramer::new(format(48_000, 1), Duration::from_millis(20));
        let mut frames = Vec::new();

        // Act
        for index in 0..10u64 {
            let samples = vec![0.25_f32; 480];
            frames.extend(framer.push(ANCHOR + index * 10_000, &samples));
        }

        // Assert
        let timestamps: Vec<u64> = frames.iter().map(|frame| frame.timestamp_micros).collect();
        assert_eq!(
            timestamps,
            vec![
                ANCHOR,
                ANCHOR + 20_000,
                ANCHOR + 40_000,
                ANCHOR + 60_000,
                ANCHOR + 80_000
            ]
        );
        assert!(frames.iter().all(|frame| frame.samples.len() == 960));
    }

    #[test]
    fn jitter_up_to_20_ms_does_not_move_timestamps() {
        // Arrange
        let mut framer = AudioFramer::new(format(48_000, 1), Duration::from_millis(20));
        let jitter = [0_i64, 20_000, -20_000, 20_000, -20_000, 20_000];
        let mut frames = Vec::new();

        // Act
        for (index, jitter) in jitter.into_iter().enumerate() {
            let capture = (ANCHOR as i64 + index as i64 * 10_000 + jitter) as u64;
            frames.extend(framer.push(capture, &vec![0.0_f32; 480]));
        }

        // Assert
        let timestamps: Vec<u64> = frames.iter().map(|frame| frame.timestamp_micros).collect();
        assert_eq!(timestamps, vec![ANCHOR, ANCHOR + 20_000, ANCHOR + 40_000]);
    }

    #[test]
    fn a_400_ms_loss_re_times_later_frames_to_their_capture_time() {
        // Arrange: leave 10 ms incomplete, then lose 400 ms
        let mut framer = AudioFramer::new(format(48_000, 1), Duration::from_millis(20));
        framer.push(ANCHOR, &vec![0.1_f32; 480]);
        let first = framer.push(ANCHOR + 10_000, &vec![0.2_f32; 480]);
        assert_eq!(first.len(), 1);
        assert!(framer.push(ANCHOR + 20_000, &vec![0.3_f32; 480]).is_empty());
        let capture = ANCHOR + 30_000 + 400_000;
        let after_loss = vec![0.4_f32; 960];

        // Act
        let frames = framer.push(capture, &after_loss);

        // Assert: the leftover is dropped and the new frame starts at the capture time
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].timestamp_micros, capture);
        assert_eq!(frames[0].samples, after_loss);
    }

    #[test]
    fn a_loss_with_100_ms_pushes_is_found_and_30_ms_jitter_is_not() {
        // Arrange
        let mut framer = AudioFramer::new(format(48_000, 1), Duration::from_millis(20));
        let push = vec![0.0_f32; 4_800];
        let mut frames = framer.push(ANCHOR, &push);
        let jittered = framer.push(ANCHOR + 100_000 + 30_000, &push);
        let loss_capture = ANCHOR + 200_000 + 400_000;

        // Act
        frames.extend(jittered);
        frames.extend(framer.push(loss_capture, &push));

        // Assert
        let timestamps: Vec<u64> = frames.iter().map(|frame| frame.timestamp_micros).collect();
        let mut expected: Vec<u64> = (0..5).map(|i| ANCHOR + i * 20_000).collect();
        expected.extend((0..5).map(|i| ANCHOR + 100_000 + i * 20_000));
        expected.extend((0..5).map(|i| loss_capture + i * 20_000));
        assert_eq!(timestamps, expected);
    }

    #[test]
    fn a_backward_capture_time_never_moves_timestamps_back() {
        // Arrange
        let mut framer = AudioFramer::new(format(48_000, 1), Duration::from_millis(20));
        let mut frames = framer.push(ANCHOR, &vec![0.0_f32; 960]);

        // Act
        frames.extend(framer.push(ANCHOR - 500_000, &vec![0.0_f32; 960]));

        // Assert
        let timestamps: Vec<u64> = frames.iter().map(|frame| frame.timestamp_micros).collect();
        assert_eq!(timestamps, vec![ANCHOR, ANCHOR + 20_000]);
    }

    #[test]
    fn stereo_44_1_khz_frames_interleaved_samples() {
        // Arrange
        let mut framer = AudioFramer::new(format(44_100, 2), Duration::from_millis(10));
        let input: Vec<f32> = (0..2_000).map(|index| index as f32 / 2_000.0).collect();
        let mut frames = Vec::new();

        // Act
        frames.extend(framer.push(ANCHOR, &input[..1_000]));
        let second_capture = ANCHOR + 500 * 1_000_000 / 44_100;
        frames.extend(framer.push(second_capture, &input[1_000..]));

        // Assert
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].samples, input[..882]);
        assert_eq!(frames[1].samples, input[882..1_764]);
        assert_eq!(frames[0].timestamp_micros, ANCHOR);
        assert_eq!(frames[1].timestamp_micros, ANCHOR + 10_000);
    }

    fn frame_of(samples: &[f32]) -> AudioFrame {
        let mut framer = AudioFramer::new(format(48_000, 1), Duration::from_millis(20));
        framer
            .push(ANCHOR, samples)
            .into_iter()
            .next()
            .expect("one frame")
    }

    #[test]
    fn silence_is_level_127_without_voice_activity() {
        // Arrange
        let samples = vec![0.0_f32; 960];

        // Act
        let frame = frame_of(&samples);

        // Assert
        assert_eq!(
            frame.level,
            AudioLevel {
                level: 127,
                voice_activity: false
            }
        );
    }

    #[test]
    fn full_scale_is_level_0_with_voice_activity() {
        // Arrange
        let samples = vec![1.0_f32; 960];

        // Act
        let frame = frame_of(&samples);

        // Assert
        assert_eq!(
            frame.level,
            AudioLevel {
                level: 0,
                voice_activity: true
            }
        );
    }

    #[test]
    fn minus_40_dbov_is_level_40_with_voice_activity() {
        // Arrange
        let samples = vec![0.01_f32; 960];

        // Act
        let frame = frame_of(&samples);

        // Assert
        assert_eq!(
            frame.level,
            AudioLevel {
                level: 40,
                voice_activity: true
            }
        );
    }

    #[test]
    #[should_panic(expected = "sample rate must be positive")]
    fn new_rejects_zero_sample_rate() {
        // Arrange
        let format = format(0, 1);

        // Act / Assert
        AudioFramer::new(format, Duration::from_millis(20));
    }

    #[test]
    #[should_panic(expected = "channel count must be positive")]
    fn new_rejects_zero_channels() {
        // Arrange
        let format = format(48_000, 0);

        // Act / Assert
        AudioFramer::new(format, Duration::from_millis(20));
    }

    #[test]
    #[should_panic(expected = "frame duration must be a whole number of samples")]
    fn new_rejects_zero_frame() {
        // Arrange
        let format = format(48_000, 1);

        // Act / Assert
        AudioFramer::new(format, Duration::ZERO);
    }

    #[test]
    #[should_panic(expected = "frame duration must be a whole number of samples")]
    fn new_rejects_partial_sample_frame() {
        // Arrange
        let format = format(48_000, 1);

        // Act / Assert
        AudioFramer::new(format, Duration::from_micros(1));
    }

    #[test]
    #[should_panic(expected = "samples must hold a whole number of interleaved frames")]
    fn push_rejects_partial_interleaved_samples() {
        // Arrange
        let mut framer = AudioFramer::new(format(48_000, 2), Duration::from_millis(20));

        // Act / Assert
        framer.push(ANCHOR, &[0.0_f32; 3]);
    }

    fn formats() -> impl Strategy<Value = (AudioFormat, Duration)> {
        (
            prop_oneof![
                (80u32..=960).prop_map(|rate| (rate * 100, 10u64)),
                Just((11_025, 40)),
                Just((22_050, 20)),
            ],
            1u16..=4,
        )
            .prop_map(|((sample_rate, millis), channels)| {
                (
                    AudioFormat {
                        sample_rate,
                        channels,
                    },
                    Duration::from_millis(millis),
                )
            })
    }

    fn capture_adjustments() -> impl Strategy<Value = i64> {
        prop_oneof![
            4 => -50_000i64..=50_000,
            1 => -1_000_000i64..=-50_001,
            1 => 50_001i64..=1_000_000,
            1 => Just(0i64),
        ]
    }

    proptest! {
        #[test]
        fn frames_stay_monotonic_and_exact_under_any_pushes(
            (format, frame) in formats(),
            anchor in 0u64..=2_000_000_000_000_000u64,
            pushes in prop::collection::vec(
                (0usize..=2_000, capture_adjustments()),
                1..=24,
            ),
        ) {
            // Arrange
            let channels = usize::from(format.channels);
            let frame_samples =
                (u128::from(format.sample_rate) * frame.as_nanos() / 1_000_000_000) as usize;
            let frame_len = frame_samples * channels;
            let frame_micros =
                (frame_samples as u128 * 1_000_000 / u128::from(format.sample_rate)) as u64;
            let mut framer = AudioFramer::new(format, frame);
            let mut capture = anchor;
            let mut frames = Vec::new();

            // Act
            for (samples_per_channel, adjustment) in pushes {
                let samples: Vec<f32> = (0..samples_per_channel * channels)
                    .map(|i| ((i % 7) as f32 - 3.0) / 3.0)
                    .collect();
                frames.extend(framer.push(capture, &samples));
                let duration =
                    samples_per_channel as u64 * 1_000_000 / u64::from(format.sample_rate);
                capture = (capture + duration).saturating_add_signed(adjustment);
            }

            // Assert
            let mut previous = None;
            for frame in &frames {
                prop_assert_eq!(frame.samples.len(), frame_len);
                if let Some(last) = previous {
                    prop_assert!(frame.timestamp_micros > last);
                    prop_assert!(frame.timestamp_micros - last >= frame_micros);
                }
                previous = Some(frame.timestamp_micros);
            }
        }
    }

    fn chunk_sizes(total: usize) -> impl Strategy<Value = Vec<usize>> {
        prop::collection::vec(0usize..=total.max(1), 0..=12).prop_map(move |raw| {
            let mut remaining = total;
            let mut chunks = Vec::new();
            for size in raw {
                let take = size.min(remaining);
                chunks.push(take);
                remaining -= take;
            }
            if remaining > 0 {
                chunks.push(remaining);
            }
            chunks
        })
    }

    fn splitting_case()
    -> impl Strategy<Value = (AudioFormat, Duration, u64, Vec<usize>, Vec<usize>, Vec<f32>)> {
        (formats(), 0u64..=2_000_000_000_000_000u64, 1usize..=3_000).prop_flat_map(
            |((format, frame), anchor, total)| {
                let channels = usize::from(format.channels);
                (
                    Just(format),
                    Just(frame),
                    Just(anchor),
                    chunk_sizes(total),
                    chunk_sizes(total),
                    prop::collection::vec(-1.0f32..=1.0, total * channels),
                )
            },
        )
    }

    proptest! {
        #[test]
        fn splitting_gapless_audio_into_different_pushes_gives_the_same_frames(
            case in splitting_case(),
        ) {
            // Arrange
            let (format, frame, anchor, chunks_a, chunks_b, audio) = case;
            let channels = usize::from(format.channels);
            let run = |chunks: &[usize]| {
                let mut framer = AudioFramer::new(format, frame);
                let mut frames = Vec::new();
                let mut offset = 0usize;
                for &chunk in chunks {
                    let capture = anchor
                        + (offset as u128 * 1_000_000 / u128::from(format.sample_rate)) as u64;
                    let start = offset * channels;
                    let end = start + chunk * channels;
                    frames.extend(framer.push(capture, &audio[start..end]));
                    offset += chunk;
                }
                frames
            };

            // Act
            let frames_a = run(&chunks_a);
            let frames_b = run(&chunks_b);

            // Assert
            prop_assert_eq!(frames_a, frames_b);
        }
    }
}

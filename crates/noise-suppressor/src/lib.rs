//! RNNoise (<https://github.com/xiph/rnnoise>) noise suppression for one
//! channel of 48 kHz PCM. On wasm32 the crate also exports the C ABI the
//! browser SDK's `AudioWorklet` calls (`wasm` module).

use std::collections::VecDeque;

use nnnoiseless::DenoiseState;

#[cfg(target_arch = "wasm32")]
mod wasm;

/// Samples per RNNoise frame: 10 ms at 48 kHz.
const FRAME_SIZE: usize = DenoiseState::FRAME_SIZE;

/// RNNoise takes and returns samples in the range of 16-bit PCM.
const PCM_SCALE: f32 = 32_767.0;

/// Suppresses steady background noise (fans, keyboards, hum) in one channel
/// of 48 kHz audio; it keeps voices, other people's too. Use one per channel.
pub struct NoiseSuppressor {
    state: Box<DenoiseState<'static>>,
    frame: [f32; FRAME_SIZE],
    filled: usize,
    /// Denoised samples not yet returned. It starts with a frame of silence,
    /// so a call always finds as many as it was given.
    pending: VecDeque<f32>,
}

impl Default for NoiseSuppressor {
    fn default() -> Self {
        Self::new()
    }
}

impl NoiseSuppressor {
    /// The only sample rate RNNoise takes.
    pub const SAMPLE_RATE: u32 = 48_000;

    /// Samples the output runs behind the input: one frame, 10 ms.
    pub const LATENCY_SAMPLES: usize = FRAME_SIZE;

    pub fn new() -> Self {
        Self {
            state: DenoiseState::new(),
            frame: [0.0; FRAME_SIZE],
            filled: 0,
            pending: VecDeque::from(vec![0.0; FRAME_SIZE]),
        }
    }

    /// Replaces `samples` (48 kHz, in `-1.0..=1.0`, any count) with the
    /// denoised audio `LATENCY_SAMPLES` behind them; the first
    /// `LATENCY_SAMPLES` of the stream come out silent.
    pub fn process(&mut self, samples: &mut [f32]) {
        for sample in samples.iter_mut() {
            self.frame[self.filled] = *sample * PCM_SCALE;
            self.filled += 1;
            if self.filled == FRAME_SIZE {
                self.denoise_frame();
            }
            *sample = self
                .pending
                .pop_front()
                .expect("a frame of samples is pending ahead of the input");
        }
    }

    fn denoise_frame(&mut self) {
        let mut output = [0.0; FRAME_SIZE];
        self.state.process_frame(&mut output, &self.frame);
        self.pending
            .extend(output.iter().map(|sample| sample / PCM_SCALE));
        self.filled = 0;
    }
}

#[cfg(test)]
mod tests {
    use proptest::{collection::vec, prelude::*};

    use super::*;

    /// Low-passed pseudo-random noise, like a fan's.
    fn fan_noise(len: usize) -> Vec<f32> {
        let mut seed: u32 = 1;
        let mut low_passed = 0.0;
        (0..len)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let white = (seed >> 8) as f32 / (1 << 24) as f32 - 0.5;
                low_passed = 0.96 * low_passed + 0.1 * white;
                low_passed
            })
            .collect()
    }

    fn energy(samples: &[f32]) -> f32 {
        samples.iter().map(|sample| sample * sample).sum()
    }

    #[test]
    fn steady_noise_is_attenuated() {
        // Arrange: two seconds of noise
        let mut suppressor = NoiseSuppressor::new();
        let input = fan_noise(2 * NoiseSuppressor::SAMPLE_RATE as usize);
        let mut output = input.clone();

        // Act
        suppressor.process(&mut output);

        // Assert: the second second is at least 10 dB quieter
        let second = NoiseSuppressor::SAMPLE_RATE as usize..;
        assert!(energy(&output[second.clone()]) < energy(&input[second]) / 10.0);
    }

    #[test]
    fn the_first_frame_comes_out_silent() {
        // Arrange
        let mut suppressor = NoiseSuppressor::new();
        let mut samples = fan_noise(2 * FRAME_SIZE);

        // Act
        suppressor.process(&mut samples);

        // Assert
        assert!(
            samples[..NoiseSuppressor::LATENCY_SAMPLES]
                .iter()
                .all(|sample| *sample == 0.0)
        );
        assert!(
            samples[NoiseSuppressor::LATENCY_SAMPLES..]
                .iter()
                .any(|sample| *sample != 0.0)
        );
    }

    /// Chunk lengths around a render quantum (128) and a frame (480).
    fn chunk_lengths() -> impl Strategy<Value = Vec<usize>> {
        vec(
            prop_oneof![
                Just(0),
                Just(1),
                Just(127),
                Just(128),
                Just(479),
                Just(480),
                Just(481),
                Just(960),
                1..1_000usize,
            ],
            1..20,
        )
    }

    proptest! {
        #[test]
        fn the_output_does_not_depend_on_how_the_input_is_chunked(lengths in chunk_lengths()) {
            // Arrange
            let total = lengths.iter().sum();
            let input = fan_noise(total);
            let mut whole = input.clone();
            NoiseSuppressor::new().process(&mut whole);
            let mut chunked = input;
            let mut suppressor = NoiseSuppressor::new();

            // Act
            let mut start = 0;
            for length in lengths {
                suppressor.process(&mut chunked[start..start + length]);
                start += length;
            }

            // Assert
            prop_assert_eq!(chunked, whole);
        }
    }
}

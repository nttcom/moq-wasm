//! Test inputs shared by the crate's unit tests.

use crate::audio_buffer::AudioChunk;

pub(crate) const SAMPLE_RATE: u32 = 48_000;
pub(crate) const CHUNK_FRAMES: usize = 960;

/// 20 ms of mono sine with a period of 100 samples.
pub(crate) fn sine_chunk() -> AudioChunk {
    let samples = (0..CHUNK_FRAMES)
        .map(|index| (2.0 * std::f64::consts::PI * index as f64 / 100.0).sin() as f32)
        .collect();
    AudioChunk::new(samples, SAMPLE_RATE, 1)
}

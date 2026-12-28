use super::CheckedChunk;
use crate::splice::{Channels, insert_repetition, last_period, trim_repetition};

/// Writes `chunk` to `pcm`, shortened or lengthened by whole periods as the
/// compression debt asks, and its last period to `period`, both interleaved.
pub(super) fn prepare(
    chunk: &CheckedChunk,
    compression_rate: f64,
    compression_debt: &mut f64,
    pcm: &mut Vec<f32>,
    period: &mut Vec<f32>,
) {
    let rate = chunk.format.sample_rate;
    let channels = chunk.format.channels as usize;
    let mut planar: Channels = (0..channels)
        .map(|channel| {
            (0..chunk.frames)
                .map(|frame| {
                    chunk
                        .samples
                        .get(frame * channels + channel)
                        .copied()
                        .unwrap_or(0.0)
                })
                .collect()
        })
        .collect();
    if compression_rate != 1.0 {
        *compression_debt += chunk.frames as f64 * (1.0 - 1.0 / compression_rate);
        let resized = if *compression_debt > 0.0 {
            trim_repetition(&planar, rate, compression_debt.floor() as usize)
        } else {
            insert_repetition(&planar, rate, (-*compression_debt).floor() as usize)
        };
        if let Some(resized) = resized {
            if let Some(after) = resized.first() {
                *compression_debt -= chunk.frames as f64 - after.len() as f64;
            }
            planar = resized;
        }
    }
    interleave_into(&planar, pcm);
    interleave_into(&last_period(&planar, rate).unwrap_or_default(), period);
}

fn interleave_into(planar: &[Vec<f32>], out: &mut Vec<f32>) {
    out.clear();
    let frames = planar.first().map_or(0, Vec::len);
    out.reserve(frames * planar.len());
    for frame in 0..frames {
        for values in planar {
            out.push(values.get(frame).copied().unwrap_or(0.0));
        }
    }
}

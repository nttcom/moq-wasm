//! Waveform splicing for the pulled audio buffer: crossfades, stretch and
//! concealment periods, ported from the browser player's `audioSplice.ts`.

const MILLIS_PER_SECOND: f64 = 1_000.0;
const CROSSFADE_MS: f64 = 5.0;
const MIN_PERIOD_MS: f64 = 2.5;
pub(crate) const MAX_PERIOD_MS: f64 = 10.0;
const MIN_SIMILARITY: f64 = 0.8;
const SILENCE_ENERGY: f64 = 1e-6;

/// Planar PCM, one `Vec<f32>` per channel.
pub type Channels = Vec<Vec<f32>>;

pub fn samples_for(ms: f64, sample_rate: u32) -> usize {
    ((ms * sample_rate as f64) / MILLIS_PER_SECOND).round() as usize
}

pub fn crossfade_samples(sample_rate: u32) -> usize {
    samples_for(CROSSFADE_MS, sample_rate)
}

pub fn trim_repetition(
    channels: &[Vec<f32>],
    sample_rate: u32,
    max_samples: usize,
) -> Option<Channels> {
    let period = repeating_period(channels, sample_rate, max_samples)?;
    Some(crossfade_from(
        channels,
        0,
        channels,
        period.offset,
        period.length,
    ))
}

pub fn insert_repetition(
    channels: &[Vec<f32>],
    sample_rate: u32,
    max_samples: usize,
) -> Option<Channels> {
    let period = repeating_period(channels, sample_rate, max_samples)?;
    let repeated = crossfade_from(channels, period.offset, channels, 0, period.length);
    Some(
        channels
            .iter()
            .zip(repeated)
            .map(|(channel, repeated)| {
                let mut out = Vec::with_capacity(period.offset + repeated.len());
                out.extend_from_slice(&channel[..period.offset.min(channel.len())]);
                out.extend_from_slice(&repeated);
                out
            })
            .collect(),
    )
}

pub fn last_period(channels: &[Vec<f32>], sample_rate: u32) -> Option<Channels> {
    let first = channels.first()?;
    if first.is_empty() {
        return None;
    }
    let length = crossfade_samples(sample_rate);
    let end = first.len().checked_sub(length)?;
    let shortest = samples_for(MIN_PERIOD_MS, sample_rate);
    let longest = samples_for(MAX_PERIOD_MS, sample_rate).min(end);
    if longest < shortest {
        return None;
    }
    let mixed = mix(channels);
    let (offset, similarity) =
        most_similar_offset(mixed.get(end..)?, &mixed, end - longest, end - shortest);
    if similarity < MIN_SIMILARITY {
        return None;
    }
    let period = end - offset;
    Some(
        channels
            .iter()
            .map(|channel| channel[channel.len().saturating_sub(period)..].to_vec())
            .collect(),
    )
}

/// The raised-cosine weight of the incoming side at sample `i` of a `len`
/// sample crossfade.
pub(crate) fn crossfade_weight(i: usize, len: usize) -> f64 {
    0.5 - 0.5 * (std::f64::consts::PI * (i as f64 + 0.5) / len as f64).cos()
}

/// The sample at `position` of the interleaved `period` repeated, and the gain
/// of a linear fade to silence over `fade_frames` at that position. `period`
/// holds at least one frame.
pub(crate) fn faded_period_sample(
    period: &[f32],
    channels: usize,
    channel: usize,
    position: usize,
    fade_frames: usize,
) -> (f32, f64) {
    let frame = position % (period.len() / channels);
    let sample = period
        .get(frame * channels + channel)
        .copied()
        .unwrap_or(0.0);
    let gain = (1.0 - position as f64 / fade_frames.max(1) as f64).max(0.0);
    (sample, gain)
}

struct Period {
    offset: usize,
    length: usize,
}

fn repeating_period(channels: &[Vec<f32>], sample_rate: u32, max_samples: usize) -> Option<Period> {
    let first = channels.first()?;
    let length = crossfade_samples(sample_rate);
    let earliest = samples_for(MIN_PERIOD_MS, sample_rate);
    let latest = samples_for(MAX_PERIOD_MS, sample_rate)
        .min(max_samples)
        .min(first.len().checked_sub(length)?);
    if latest < earliest {
        return None;
    }
    let mixed = mix(channels);
    let (offset, similarity) = most_similar_offset(mixed.get(..length)?, &mixed, earliest, latest);
    if similarity < MIN_SIMILARITY {
        return None;
    }
    Some(Period { offset, length })
}

fn crossfade_from(
    from: &[Vec<f32>],
    from_offset: usize,
    to: &[Vec<f32>],
    to_offset: usize,
    length: usize,
) -> Channels {
    to.iter()
        .enumerate()
        .map(|(channel, to_channel)| {
            let start = to_offset.min(to_channel.len());
            let len = to_channel.len() - start;
            let mut out = vec![0.0f32; len];
            let blend = length.min(len);
            let from_channel = from.get(channel);
            for (i, slot) in out.iter_mut().enumerate().take(blend) {
                let weight = crossfade_weight(i, length);
                let from_sample = from_channel
                    .and_then(|values| values.get(from_offset + i))
                    .copied()
                    .unwrap_or(0.0);
                let to_sample = to_channel[start + i];
                *slot = (from_sample as f64 * (1.0 - weight) + to_sample as f64 * weight) as f32;
            }
            out[blend..].copy_from_slice(&to_channel[start + blend..]);
            out
        })
        .collect()
}

fn most_similar_offset(
    reference: &[f32],
    signal: &[f32],
    earliest: usize,
    latest: usize,
) -> (usize, f64) {
    let reference_energy = energy(reference.iter().copied());
    let mut best = (latest, -1.0);
    for offset in earliest..=latest {
        let Some(segment) = offset.checked_add(reference.len()).and_then(|end| {
            if end <= signal.len() {
                Some(&signal[offset..end])
            } else {
                None
            }
        }) else {
            continue;
        };
        let signal_energy = energy(segment.iter().copied());
        if reference_energy < SILENCE_ENERGY && signal_energy < SILENCE_ENERGY {
            return (latest, 1.0);
        }
        let product: f64 = reference
            .iter()
            .zip(segment)
            .map(|(left, right)| *left as f64 * *right as f64)
            .sum();
        let denominator = reference_energy * signal_energy;
        let denominator = if denominator == 0.0 || denominator.is_nan() {
            1.0
        } else {
            denominator
        };
        let similarity = product / denominator.sqrt();
        if similarity > best.1 {
            best = (offset, similarity);
        }
    }
    best
}

fn energy(values: impl Iterator<Item = f32>) -> f64 {
    values.map(|value| value as f64 * value as f64).sum()
}

fn mix(channels: &[Vec<f32>]) -> Vec<f32> {
    let Some(first) = channels.first() else {
        return Vec::new();
    };
    if channels.len() == 1 {
        return first.clone();
    }
    let mut mixed = vec![0.0f32; first.len()];
    for channel in channels {
        for (slot, sample) in mixed.iter_mut().zip(channel) {
            *slot += *sample;
        }
    }
    mixed
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_RATE: u32 = 48_000;
    const PERIOD_SAMPLES: usize = 100;

    fn sine(length: usize) -> Vec<f32> {
        (0..length)
            .map(|index| {
                (2.0 * std::f64::consts::PI * index as f64 / PERIOD_SAMPLES as f64).sin() as f32
            })
            .collect()
    }

    #[test]
    fn inserting_a_repetition_into_a_periodic_wave_extends_it_by_whole_periods() {
        // Arrange
        let channels = vec![sine(960)];

        // Act
        let stretched = insert_repetition(&channels, SAMPLE_RATE, 480).expect("periodic wave");

        // Assert
        let added = stretched[0].len() - 960;
        assert!(added > 0);
        assert_eq!(added % PERIOD_SAMPLES, 0);
        let expected = sine(stretched[0].len());
        for (index, expected) in expected.iter().enumerate() {
            assert!((stretched[0][index] - expected).abs() < 0.05);
        }
    }

    #[test]
    fn nothing_is_inserted_when_fewer_samples_than_a_pitch_period_may_be_added() {
        // Arrange
        let channels = vec![sine(960)];

        // Act / Assert
        assert!(insert_repetition(&channels, SAMPLE_RATE, 100).is_none());
    }

    #[test]
    fn repeating_the_last_pitch_period_of_a_periodic_wave_continues_the_wave() {
        // Arrange
        let length = 960;
        let period = last_period(&[sine(length)], SAMPLE_RATE).expect("periodic wave");

        // Act
        let continued: Vec<f32> = (0..480)
            .map(|index| period[0][index % period[0].len()])
            .collect();

        // Assert
        assert_eq!(period[0].len() % PERIOD_SAMPLES, 0);
        let expected = sine(length + 480);
        for index in 0..480 {
            assert!((continued[index] - expected[length + index]).abs() < 0.05);
        }
    }

    #[test]
    fn the_end_of_a_wave_that_does_not_repeat_has_no_period_to_continue_with() {
        // Arrange
        let mut seed = 1i64;
        let noise: Vec<f32> = (0..960)
            .map(|_| {
                seed = (seed * 16_807) % 2_147_483_647;
                (seed as f64 / 1_073_741_823.5 - 1.0) as f32
            })
            .collect();

        // Act / Assert
        assert!(last_period(&[noise], SAMPLE_RATE).is_none());
    }

    #[test]
    fn trimming_a_repetition_shortens_a_periodic_wave_by_whole_periods() {
        // Arrange
        let channels = vec![sine(960)];

        // Act
        let trimmed = trim_repetition(&channels, SAMPLE_RATE, 480).expect("periodic wave");

        // Assert
        assert!(trimmed[0].len() < 960);
        assert_eq!((960 - trimmed[0].len()) % PERIOD_SAMPLES, 0);
        let expected = sine(trimmed[0].len());
        for (index, expected) in expected.iter().enumerate() {
            assert!((trimmed[0][index] - expected).abs() < 0.05);
        }
    }

    #[test]
    fn the_faded_period_repeats_and_fades_to_zero() {
        // Arrange
        let period = [1.0f32, 2.0];

        // Act
        let faded: Vec<f64> = (0..20)
            .map(|position| {
                let (sample, gain) = faded_period_sample(&period, 1, 0, position, 10);
                f64::from(sample) * gain
            })
            .collect();

        // Assert
        assert_eq!(faded[..2], [1.0, 1.8]);
        assert!(faded[10..].iter().all(|sample| *sample == 0.0));
    }
}

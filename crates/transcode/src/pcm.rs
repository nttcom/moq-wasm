use anyhow::Result;

use crate::compositor::EventSource;
use crate::pipeline::decode_audio;

const NANOS_PER_SECOND: u128 = 1_000_000_000;

/// Decodes an audio source whose timestamps are on a shared timeline into
/// 16-bit mono PCM at `sample_rate`. Sample `i` is timeline time `i / sample_rate`:
/// time before the first sample and gaps between samples are zeros.
/// Blocks until the whole source is read. Returns an empty Vec for a source
/// without audio samples. Fails when the source or the decoder fails.
pub fn decode_pcm(events: EventSource, sample_rate: u32) -> Result<Vec<i16>> {
    let mut pcm = Vec::new();
    decode_audio(events, "S16LE", sample_rate, "pcm", |pts, bytes| {
        let first =
            (u128::from(pts.nseconds()) * u128::from(sample_rate) / NANOS_PER_SECOND) as usize;
        let (samples, _) = bytes.as_chunks::<2>();
        let end = first + samples.len();
        if end > pcm.len() {
            pcm.resize(end, 0);
        }
        for (offset, bytes) in samples.iter().enumerate() {
            pcm[first + offset] = i16::from_le_bytes(*bytes);
        }
    })?;
    Ok(pcm)
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;
    use mediapack::{MediaEvent, Timestamp};

    use super::*;
    use crate::test_support::{audio_events, shifted, source};

    const RATE: u32 = 16_000;
    const GAP: Timestamp = Timestamp::from_millis(1_000);
    /// One decoder output frame at 16 kHz.
    const FRAME_SAMPLES: usize = 1_024;

    fn sample_index(timestamp: Timestamp) -> usize {
        (u128::from(timestamp.micros()) * u128::from(RATE) / 1_000_000) as usize
    }

    #[test]
    fn places_a_shifted_source_after_leading_silence() {
        // Arrange: the fixture audio 2 s later on the shared timeline
        let shift = Timestamp::from_millis(2_000);
        let on_time = decode_pcm(source(audio_events()).unwrap(), RATE).unwrap();
        let events = source(shifted(audio_events(), shift)).unwrap();

        // Act
        let pcm = decode_pcm(events, RATE).unwrap();

        // Assert: the shift adds leading zeros, then the audio is not silent
        let leading = pcm.iter().take_while(|&&sample| sample == 0).count();
        let on_time_leading = on_time.iter().take_while(|&&sample| sample == 0).count();
        let expected = on_time_leading + sample_index(shift);
        assert!(
            leading.abs_diff(expected) <= FRAME_SAMPLES,
            "leading zeros {leading}, expected about {expected}"
        );
        assert!(pcm[leading..].iter().any(|&sample| sample.abs() > 1_000));
    }

    #[test]
    fn leaves_a_gap_between_two_runs_silent() {
        // Arrange: the fixture audio twice, with a 1 s gap after the first run
        let first = decode_pcm(source(audio_events()).unwrap(), RATE).unwrap();
        let second_start = sample_index(Timestamp::from_micros(
            (first.len() as u64 * 1_000_000 / u64::from(RATE)) + GAP.micros(),
        ));
        let shift = Timestamp::from_micros(second_start as u64 * 1_000_000 / u64::from(RATE));
        let second = shifted(audio_events(), shift)
            .into_iter()
            .filter(|event| matches!(event, MediaEvent::Audio(_)));
        let events = source(audio_events().into_iter().chain(second).collect()).unwrap();

        // Act
        let pcm = decode_pcm(events, RATE).unwrap();

        // Assert: zeros in the gap and the total length ends with the second run
        assert!(
            pcm[first.len()..second_start]
                .iter()
                .all(|&sample| sample == 0),
            "gap between {} and {second_start} is not silent",
            first.len()
        );
        let expected_end = second_start + first.len();
        assert!(
            pcm.len().abs_diff(expected_end) <= FRAME_SAMPLES,
            "length {}, expected about {expected_end}",
            pcm.len()
        );
        assert!(
            pcm[second_start..]
                .iter()
                .any(|&sample| sample.abs() > 1_000)
        );
    }

    #[test]
    fn a_source_without_audio_samples_is_empty() {
        // Arrange: a recorded audio track that never received a sample
        let events: Vec<MediaEvent> = audio_events()
            .into_iter()
            .filter(|event| matches!(event, MediaEvent::AudioConfig(_)))
            .collect();

        // Act
        let pcm = decode_pcm(Box::new(events.into_iter().map(Ok)), RATE).unwrap();

        // Assert
        assert!(pcm.is_empty());
    }

    #[test]
    fn rejects_a_source_that_fails() {
        // Arrange
        let events: EventSource = Box::new(std::iter::once(Err(anyhow!("broken file"))));

        // Act / Assert
        assert!(decode_pcm(events, RATE).is_err());
    }
}

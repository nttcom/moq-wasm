use anyhow::Result;
use gstreamer as gst;

use super::{EventSource, within_timeline};
use crate::pcm::decode_audio;

pub(super) const WINDOW: gst::ClockTime = gst::ClockTime::from_mseconds(100);
const ANALYSIS_RATE: u32 = 16_000;
const SAMPLES_PER_WINDOW: u64 = ANALYSIS_RATE as u64 * WINDOW.mseconds() / 1_000;

/// One participant's audio level over time; the compositor picks the active
/// speaker from it.
#[derive(Debug)]
pub struct Loudness {
    pub(super) rms: Vec<f32>,
}

impl Loudness {
    /// Decodes an audio source whose timestamps are on the composition's
    /// timeline. Blocks until the whole source is read; fails when it cannot
    /// be decoded. A source without samples is silent, and samples 6 hours or
    /// more into the timeline are left out.
    pub fn measure(events: EventSource) -> Result<Self> {
        let mut levels = Levels::default();
        decode_audio(
            within_timeline(events),
            "F32LE",
            ANALYSIS_RATE,
            "loudness",
            |pts, bytes| {
                let samples = bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|bytes| f32::from_le_bytes(*bytes));
                levels.add(pts, samples);
                Ok(())
            },
        )?;
        Ok(levels.finish())
    }
}

#[derive(Default)]
struct Levels {
    squares: Vec<f64>,
    counts: Vec<u64>,
}

impl Levels {
    fn add(&mut self, pts: gst::ClockTime, samples: impl Iterator<Item = f32>) {
        let first = u128::from(pts.nseconds()) * u128::from(ANALYSIS_RATE)
            / u128::from(gst::ClockTime::SECOND.nseconds());
        for (offset, sample) in samples.enumerate() {
            let window = ((first + offset as u128) / u128::from(SAMPLES_PER_WINDOW)) as usize;
            if window >= self.squares.len() {
                self.squares.resize(window + 1, 0.0);
                self.counts.resize(window + 1, 0);
            }
            self.squares[window] += f64::from(sample) * f64::from(sample);
            self.counts[window] += 1;
        }
    }

    fn finish(self) -> Loudness {
        let rms = self
            .squares
            .into_iter()
            .zip(self.counts)
            .map(|(squares, count)| match count {
                0 => 0.0,
                count => (squares / count as f64).sqrt() as f32,
            })
            .collect();
        Loudness { rms }
    }
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;
    use mediapack::{MediaEvent, Timestamp};

    use super::*;
    use crate::test_support::{audio_events, fixture_events, shifted, source};

    #[test]
    fn measures_each_window_on_the_composition_timeline() {
        // Arrange: the same tone, once 1 s later on the composition's timeline
        let (on_time, later) = (
            source(audio_events()).unwrap(),
            source(shifted(audio_events(), Timestamp::from_millis(1_000))).unwrap(),
        );

        // Act
        let on_time = Loudness::measure(on_time).unwrap();
        let later = Loudness::measure(later).unwrap();

        // Assert: ten more silent windows before the tone, which is well above silence
        let start = on_time.rms.iter().position(|rms| *rms > 0.0).unwrap();
        assert_eq!(
            later.rms.iter().position(|rms| *rms > 0.0),
            Some(start + 10)
        );
        assert!(on_time.rms[start + 1..].iter().all(|rms| *rms > 0.05));
    }

    #[test]
    fn a_source_without_samples_is_silent() {
        // Arrange: a recorded audio track that never received a sample
        let events: Vec<MediaEvent> = fixture_events()
            .into_iter()
            .filter(|event| matches!(event, MediaEvent::AudioConfig(_)))
            .collect();

        // Act
        let loudness = Loudness::measure(Box::new(events.into_iter().map(Ok))).unwrap();

        // Assert
        assert!(loudness.rms.is_empty());
    }

    #[test]
    fn samples_beyond_the_timeline_limit_are_left_out() {
        // Arrange: audio placed 56 years into the timeline
        let shift = Timestamp::from_millis(56 * 365 * 24 * 60 * 60 * 1000);
        let events = source(shifted(audio_events(), shift)).unwrap();

        // Act
        let loudness = Loudness::measure(events).unwrap();

        // Assert
        assert!(loudness.rms.is_empty());
    }

    #[test]
    fn rejects_a_source_that_fails() {
        // Arrange
        let events: EventSource = Box::new(std::iter::once(Err(anyhow!("broken file"))));

        // Act / Assert
        assert!(Loudness::measure(events).is_err());
    }

    #[test]
    fn averages_the_samples_of_a_window() {
        // Arrange
        let mut levels = Levels::default();

        // Act: 0.5 amplitude for the first window, nothing in the second, half a window at 1.0 in the third
        levels.add(gst::ClockTime::ZERO, std::iter::repeat_n(0.5, 1_600));
        levels.add(
            gst::ClockTime::from_mseconds(200),
            std::iter::repeat_n(-1.0, 800),
        );
        let loudness = levels.finish();

        // Assert
        assert_eq!(loudness.rms, [0.5, 0.0, 1.0]);
    }
}

use crate::{
    opus,
    sample::{AudioSample, Timestamp},
};

/// A silent microphone sends a DTX packet every 400 ms. After longer than this
/// it was muted or audio was lost, which stays a gap.
const MAX_SILENCE: Timestamp = Timestamp::from_millis(1_000);

/// Restores the packets a microphone that skips its silence left out after the
/// DTX packet it sent.
#[derive(Default)]
pub(super) struct SkippedSilence {
    announced: Option<Announced>,
}

struct Announced {
    packet: AudioSample,
    duration: Timestamp,
}

impl SkippedSilence {
    /// The packets skipped right before `sample`, the track's next one.
    pub(super) fn before(&mut self, sample: &AudioSample) -> Vec<AudioSample> {
        let skipped = self
            .announced
            .take()
            .map(|announced| announced.until(sample.pts))
            .unwrap_or_default();
        self.announced = Announced::from_packet(sample);
        skipped
    }
}

impl Announced {
    fn from_packet(packet: &AudioSample) -> Option<Self> {
        if !opus::is_silence(&packet.data) {
            return None;
        }
        let ticks = opus::packet_duration(&packet.data).ok()?;
        Some(Self {
            packet: packet.clone(),
            duration: Timestamp::from_ticks(u64::from(ticks), opus::OPUS_TIMESCALE),
        })
    }

    /// As many packets as fit until `end` to the nearest one, since capture
    /// times are off by some microseconds.
    fn until(&self, end: Timestamp) -> Vec<AudioSample> {
        let gap = end.saturating_sub(self.packet.pts);
        if gap > MAX_SILENCE {
            return Vec::new();
        }
        let duration = self.duration.micros();
        let packets = (gap.micros() + duration / 2) / duration;
        (1..packets)
            .map(|index| AudioSample {
                pts: self
                    .packet
                    .pts
                    .saturating_add(Timestamp::from_micros(index * duration)),
                ..self.packet.clone()
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use proptest::prelude::*;

    use super::*;

    const FRAME_MICROS: u64 = 20_000;
    /// Hybrid fullband 20 ms, as Chrome and libopus code speech.
    const TOC: u8 = 0x78;

    fn silence(pts_micros: u64) -> AudioSample {
        sample(pts_micros, &[TOC])
    }

    fn speech(pts_micros: u64) -> AudioSample {
        sample(pts_micros, &[TOC, 1, 2, 3])
    }

    fn sample(pts_micros: u64, data: &[u8]) -> AudioSample {
        AudioSample {
            data: Bytes::copy_from_slice(data),
            pts: Timestamp::from_micros(pts_micros),
            audio_level: None,
        }
    }

    fn restored(sent: &[AudioSample]) -> Vec<AudioSample> {
        let mut skipped = SkippedSilence::default();
        sent.iter()
            .flat_map(|sample| {
                let mut samples = skipped.before(sample);
                samples.push(sample.clone());
                samples
            })
            .collect()
    }

    #[test]
    fn a_gap_that_no_silence_announced_stays() {
        // Arrange: audio lost between speech, and a second and a half after a silence
        let lost = [speech(0), speech(100_000)];
        let muted = [silence(0), speech(1_500_000)];

        // Act / Assert
        assert_eq!(restored(&lost), lost);
        assert_eq!(restored(&muted), muted);
    }

    #[test]
    fn a_silence_of_one_second_is_restored() {
        // Arrange
        let sent = [silence(0), speech(1_000_000)];

        // Act
        let restored = restored(&sent);

        // Assert: the 49 packets skipped between the two sent ones
        assert_eq!(restored.len(), 51);
    }

    #[test]
    fn a_packet_captured_before_the_silence_restores_nothing() {
        // Arrange
        let sent = [silence(100_000), speech(60_000)];

        // Act / Assert
        assert_eq!(restored(&sent), sent);
    }

    proptest! {
        /// Whatever a microphone skips, each 20 ms has one packet again: its own,
        /// or silence where it sent none.
        #[test]
        fn every_frame_has_its_packet_again(
            runs in prop::collection::vec(
                (1u64..4, prop_oneof![Just(0u64), Just(1), Just(19), Just(20), 0u64..49]),
                1..12,
            ),
            jitter in prop::collection::vec(0u64..=5, 64),
            start in prop_oneof![Just(0u64), 0u64..1 << 40],
        ) {
            // Arrange: runs of speech, each followed by a silence of which only the first packet and
            // every 20th were sent
            let mut frames = Vec::new();
            for (spoken, quiet) in runs {
                frames.extend((0..spoken).map(|_| Some(true)));
                frames.extend((0..quiet).map(|index| (index % 20 == 0).then_some(false)));
            }
            frames.push(Some(true));
            let sent: Vec<_> = frames
                .iter()
                .enumerate()
                .filter_map(|(index, sent)| {
                    let at = start + index as u64 * FRAME_MICROS + jitter[index % jitter.len()];
                    sent.map(|spoken| if spoken { speech(at) } else { silence(at) })
                })
                .collect();

            // Act
            let restored = restored(&sent);

            // Assert
            prop_assert_eq!(restored.len(), frames.len());
            for (index, (sample, frame)) in restored.iter().zip(&frames).enumerate() {
                prop_assert_eq!(opus::is_silence(&sample.data), *frame != Some(true));
                let expected = start + index as u64 * FRAME_MICROS;
                prop_assert!(sample.pts.micros().abs_diff(expected) <= 5);
            }
        }
    }
}

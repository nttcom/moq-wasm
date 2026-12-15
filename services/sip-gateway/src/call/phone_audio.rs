use std::{sync::Arc, time::Duration};

use anyhow::Result;
use broadcast::BroadcastWriter;
use bytes::Bytes;
use mediapack::{AudioConfig, AudioSample, MediaEvent, Timestamp};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
    time::Instant,
};

use crate::media::{
    g711::G711,
    rtp_clock::RtpClock,
    rtp_leg::RtpLeg,
    transcoder::{OPUS_SAMPLE_RATE, TranscodedAudio, Transcoder},
};

pub(crate) struct PhoneAudioTask {
    join_handle: JoinHandle<()>,
}

impl PhoneAudioTask {
    pub(crate) fn run(
        leg: Arc<RtpLeg>,
        codec: G711,
        noise_suppression: bool,
        mut writer: BroadcastWriter,
        last_audio_sender: watch::Sender<Instant>,
    ) -> Self {
        let join_handle = tokio::spawn(async move {
            let (opus_sender, mut opus_receiver) = mpsc::unbounded_channel();
            let transcoder = match Transcoder::g711_to_opus(codec, noise_suppression, opus_sender) {
                Ok(transcoder) => transcoder,
                Err(error) => {
                    tracing::error!(%error, "phone audio not transcoded");
                    return;
                }
            };
            let started = Instant::now();
            let mut clock = RtpClock::new();
            let receive = leg.receive(codec, |payload, rtp_timestamp, ssrc| {
                last_audio_sender.send_replace(Instant::now());
                if let Err(error) = forward_audio(
                    &mut clock,
                    &transcoder,
                    started.elapsed(),
                    payload,
                    rtp_timestamp,
                    ssrc,
                ) {
                    tracing::warn!(%error, "phone audio dropped");
                }
            });
            let publish = async {
                if let Err(error) = writer.push(MediaEvent::AudioConfig(AudioConfig::Opus {
                    sample_rate: OPUS_SAMPLE_RATE,
                    channels: 1,
                })) {
                    tracing::error!(%error, "phone audio not published");
                    return;
                }
                publish_opus(&mut opus_receiver, |sample| {
                    if let Err(error) = writer.push(MediaEvent::Audio(sample)) {
                        tracing::error!(%error, "phone audio not published");
                        return false;
                    }
                    true
                })
                .await;
            };
            tokio::select! {
                () = receive => {}
                () = publish => {}
            }
        });
        Self { join_handle }
    }
}

fn forward_audio(
    clock: &mut RtpClock,
    transcoder: &Transcoder,
    elapsed: Duration,
    payload: &[u8],
    rtp_timestamp: u32,
    ssrc: Option<u32>,
) -> Result<()> {
    let media_time = clock.observe(rtp_timestamp, ssrc, elapsed);
    transcoder.push_at(
        payload,
        Timestamp::from_micros(media_time.as_micros() as u64),
    )
}

async fn publish_opus(
    opus_receiver: &mut mpsc::UnboundedReceiver<TranscodedAudio>,
    mut push: impl FnMut(AudioSample) -> bool,
) {
    while let Some(packet) = opus_receiver.recv().await {
        let sample = AudioSample {
            data: Bytes::from(packet.data),
            pts: packet.pts,
            audio_level: None,
        };
        if !push(sample) {
            return;
        }
    }
}

impl Drop for PhoneAudioTask {
    fn drop(&mut self) {
        self.join_handle.abort();
    }
}

#[cfg(test)]
mod tests {
    use rustrtc::media::AudioFrame;

    use super::*;
    use crate::media::rtp_leg::audio_of;

    fn g711_frame(timestamp: u32, sequence_number: u16) -> AudioFrame {
        AudioFrame {
            rtp_timestamp: timestamp,
            clock_rate: 8_000,
            data: Bytes::from_static(&[0x20; 160]),
            sequence_number: Some(sequence_number),
            payload_type: Some(G711::Pcmu.payload_type()),
            marker: false,
            header_extension: None,
            source_addr: None,
            raw_packet: None,
        }
    }

    async fn published(
        noise_suppression: bool,
        stop_after: usize,
        feed: impl FnOnce(&Transcoder),
    ) -> Vec<AudioSample> {
        let (opus_sender, mut opus_receiver) = mpsc::unbounded_channel();
        let transcoder =
            Transcoder::g711_to_opus(G711::Pcmu, noise_suppression, opus_sender).unwrap();
        feed(&transcoder);
        let mut samples = Vec::new();
        let collected = tokio::time::timeout(Duration::from_secs(5), async {
            publish_opus(&mut opus_receiver, |sample| {
                samples.push(sample);
                samples.len() < stop_after
            })
            .await;
        })
        .await;
        assert!(collected.is_ok(), "got {} published packets", samples.len());
        samples
    }

    fn assert_gap_and_step(samples: &[AudioSample], expected_gap_micros: u64) {
        assert!(
            samples.windows(2).all(|pair| pair[0].pts <= pair[1].pts),
            "PTS must not go backwards"
        );
        let (jump, after) = samples
            .windows(2)
            .enumerate()
            .map(|(index, pair)| (pair[1].pts.micros() - pair[0].pts.micros(), index))
            .max()
            .expect("at least two packets");
        let difference = jump.abs_diff(expected_gap_micros);
        assert!(
            difference <= 20_000,
            "jump {jump} us differs from {expected_gap_micros} us"
        );
        for pair in samples[after + 1..].windows(2) {
            let step = pair[1].pts.micros() - pair[0].pts.micros();
            assert!(
                step.abs_diff(20_000) <= 1_000,
                "step after the gap is {step} us"
            );
        }
    }

    #[tokio::test]
    async fn a_timestamp_gap_keeps_its_time_through_the_transcoder() {
        // Arrange: 30 packets, a 9420 ms gap, then 30 more packets
        let samples = published(false, 40, |transcoder| {
            for index in 0..30u32 {
                let pts = Timestamp::from_millis(u64::from(index) * 20);
                transcoder.push_at(&[0x20; 160], pts).unwrap();
            }
            for index in 0..30u32 {
                let pts = Timestamp::from_millis(10_000 + u64::from(index) * 20);
                transcoder.push_at(&[0x20; 160], pts).unwrap();
            }
        })
        .await;

        // Act / Assert
        assert!(samples.len() >= 40, "got {} packets", samples.len());
        assert_gap_and_step(&samples, 9_420_000);
    }

    #[tokio::test]
    async fn noise_suppression_keeps_the_timestamp_gap() {
        // Arrange
        let samples = published(true, 40, |transcoder| {
            for index in 0..30u32 {
                let pts = Timestamp::from_millis(u64::from(index) * 20);
                transcoder.push_at(&[0x20; 160], pts).unwrap();
            }
            for index in 0..30u32 {
                let pts = Timestamp::from_millis(10_000 + u64::from(index) * 20);
                transcoder.push_at(&[0x20; 160], pts).unwrap();
            }
        })
        .await;

        // Act / Assert
        assert!(samples.len() >= 40, "got {} packets", samples.len());
        assert_gap_and_step(&samples, 9_420_000);
    }

    #[tokio::test]
    async fn a_digit_pauses_the_phone_time_by_its_duration() {
        // Arrange: audio, 20 skipped telephone-event packets, then audio 400 ms later
        let samples = published(false, 25, |transcoder| {
            let codec = G711::Pcmu;
            let mut clock = RtpClock::new();
            let mut sequence_number = 0u16;
            let audio =
                |clock: &mut RtpClock, timestamp: u32, elapsed_ms: u64, sequence_number: u16| {
                    let frame = g711_frame(timestamp, sequence_number);
                    let (data, rtp_timestamp, ssrc) =
                        audio_of(codec, &frame).expect("G.711 audio is played");
                    forward_audio(
                        clock,
                        transcoder,
                        Duration::from_millis(elapsed_ms),
                        data,
                        rtp_timestamp,
                        ssrc,
                    )
                    .unwrap();
                };
            for index in 0..20u32 {
                audio(
                    &mut clock,
                    index * 160,
                    u64::from(index) * 20,
                    sequence_number,
                );
                sequence_number += 1;
            }
            for _ in 0..20u32 {
                let mut frame = g711_frame(3_200, sequence_number);
                frame.payload_type = Some(101);
                sequence_number += 1;
                assert!(
                    audio_of(codec, &frame).is_none(),
                    "telephone-event must not be played as audio"
                );
            }
            for index in 0..20u32 {
                audio(
                    &mut clock,
                    3_040 + 3_200 + index * 160,
                    780 + u64::from(index) * 20,
                    sequence_number,
                );
                sequence_number += 1;
            }
        })
        .await;

        // Act / Assert
        assert!(samples.len() >= 25, "got {} packets", samples.len());
        assert_gap_and_step(&samples, 400_000);
    }
}

use anyhow::{Context, Result, anyhow, bail, ensure};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::AppSink;

use crate::compositor::{EventSource, feed_audio, source_properties, with_samples};
use crate::pipeline::{app_sink, app_source, launch, run_feeder};

const NANOS_PER_SECOND: u128 = 1_000_000_000;
const MAX_PCM_SECONDS: u64 = 6 * 60 * 60;
const PULL_TIMEOUT: gst::ClockTime = gst::ClockTime::from_mseconds(100);

/// Decodes into interleaved mono samples of `format` at `rate`, calling
/// `on_buffer` with each buffer's timestamp and raw bytes.
pub(crate) fn decode_audio(
    events: EventSource,
    format: &str,
    rate: u32,
    name: &str,
    mut on_buffer: impl FnMut(gst::ClockTime, &[u8]) -> Result<()>,
) -> Result<()> {
    let Some(events) = with_samples(events)? else {
        return Ok(());
    };
    let pipeline = launch(
        &format!(
            "appsrc name=audio {} ! decodebin3 ! audioconvert ! audioresample ! \
             audio/x-raw,format={format},layout=interleaved,channels=1,rate={rate} ! \
             appsink name=sink sync=false",
            source_properties()
        ),
        name,
    )?;
    let source = app_source(&pipeline, "audio")?;
    let sink = app_sink(&pipeline, "sink")?;
    let bus = pipeline
        .bus()
        .with_context(|| format!("{name} pipeline has no bus"))?;
    pipeline
        .set_state(gst::State::Playing)
        .with_context(|| format!("start {name} pipeline"))?;
    let (failure_sender, failure_receiver) = std::sync::mpsc::channel();
    let feeder = std::thread::Builder::new()
        .name(format!("{name}-audio"))
        .spawn(move || {
            if let Err(error) = run_feeder(|| feed_audio(&source, events)) {
                let _ = failure_sender.send(error);
            }
        })
        .with_context(|| format!("spawn {name} feeder"))?;
    let decoded = pull_audio(&sink, &bus, &failure_receiver, name, &mut on_buffer);
    // Unblocks a feeder still pushing into a stopped pipeline.
    let _ = pipeline.set_state(gst::State::Null);
    feeder
        .join()
        .map_err(|_| anyhow!("{name} feeder panicked"))?;
    decoded
}

/// A feeder that fails leaves `appsrc` without EOS, so `appsink` alone would
/// wait forever.
fn pull_audio(
    sink: &AppSink,
    bus: &gst::Bus,
    failure_receiver: &std::sync::mpsc::Receiver<anyhow::Error>,
    name: &str,
    on_buffer: &mut impl FnMut(gst::ClockTime, &[u8]) -> Result<()>,
) -> Result<()> {
    loop {
        if let Some(sample) = sink.try_pull_sample(PULL_TIMEOUT) {
            let buffer = sample
                .buffer()
                .with_context(|| format!("{name} sample without a buffer"))?;
            let pts = buffer.pts().context("decoded audio without a timestamp")?;
            let map = buffer
                .map_readable()
                .map_err(|_| anyhow!("cannot read decoded audio"))?;
            on_buffer(pts, map.as_slice())?;
            continue;
        }
        if let Ok(error) = failure_receiver.try_recv() {
            return Err(error.context(format!("feed {name} audio")));
        }
        if let Some(message) = bus.pop_filtered(&[gst::MessageType::Error])
            && let gst::MessageView::Error(error) = message.view()
        {
            bail!(
                "{name} pipeline error: {} ({:?})",
                error.error(),
                error.debug()
            );
        }
        if sink.is_eos() {
            return Ok(());
        }
    }
}

/// 16-bit mono PCM at a source's sample rate. `samples[i]` is timeline sample
/// `start + i`: time before the first sample is not stored and gaps between
/// samples are zeros.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pcm {
    pub start: u64,
    pub samples: Vec<i16>,
}

/// Decodes an audio source whose timestamps are on a shared timeline into
/// 16-bit mono PCM at `sample_rate`. Blocks until the whole source is read.
/// Returns empty samples for a source without audio samples, and fails when
/// the source or the decoder fails or the timeline spans more than 6 hours.
pub fn decode_pcm(events: EventSource, sample_rate: u32) -> Result<Pcm> {
    let max_samples = u128::from(sample_rate) * u128::from(MAX_PCM_SECONDS);
    let mut decoded: Option<Pcm> = None;
    decode_audio(events, "S16LE", sample_rate, "pcm", |pts, bytes| {
        let index =
            (u128::from(pts.nseconds()) * u128::from(sample_rate) / NANOS_PER_SECOND) as u64;
        let (samples, _) = bytes.as_chunks::<2>();
        let pcm = decoded.get_or_insert_with(|| Pcm {
            start: index,
            samples: Vec::new(),
        });
        if index < pcm.start {
            let missing = pcm.start - index;
            let new_len = u128::from(missing) + pcm.samples.len() as u128;
            ensure!(new_len <= max_samples, "audio timeline exceeds 6 hours");
            let missing = missing as usize;
            let mut shifted = vec![0i16; missing];
            shifted.extend_from_slice(&pcm.samples);
            pcm.samples = shifted;
            pcm.start = index;
        }
        let first = (index - pcm.start) as usize;
        let end = first.saturating_add(samples.len());
        ensure!(end as u128 <= max_samples, "audio timeline exceeds 6 hours");
        if end > pcm.samples.len() {
            pcm.samples.resize(end, 0);
        }
        for (offset, bytes) in samples.iter().enumerate() {
            pcm.samples[first + offset] = i16::from_le_bytes(*bytes);
        }
        Ok(())
    })?;
    Ok(decoded.unwrap_or(Pcm {
        start: 0,
        samples: Vec::new(),
    }))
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
    fn places_a_shifted_source_at_its_start() {
        // Arrange: the fixture audio 2 s later on the shared timeline
        let shift = Timestamp::from_millis(2_000);
        let on_time = decode_pcm(source(audio_events()).unwrap(), RATE).unwrap();
        let events = source(shifted(audio_events(), shift)).unwrap();

        // Act
        let pcm = decode_pcm(events, RATE).unwrap();

        // Assert: the start moves by the shift and no leading silence is stored
        let expected = on_time.start + sample_index(shift) as u64;
        assert!(
            pcm.start.abs_diff(expected) <= FRAME_SAMPLES as u64,
            "start {}, expected about {expected}",
            pcm.start
        );
        assert_eq!(pcm.samples, on_time.samples);
    }

    #[test]
    fn leaves_a_gap_between_two_runs_silent() {
        // Arrange: the fixture audio twice, with a 1 s gap after the first run
        let first = decode_pcm(source(audio_events()).unwrap(), RATE).unwrap();
        let gap_samples = sample_index(GAP) as u64;
        let gap_start = first.samples.len() + gap_samples as usize;
        let shift = Timestamp::from_micros(gap_start as u64 * 1_000_000 / u64::from(RATE));
        let second = shifted(audio_events(), shift)
            .into_iter()
            .filter(|event| matches!(event, MediaEvent::Audio(_)));
        let events = source(audio_events().into_iter().chain(second).collect()).unwrap();

        // Act
        let pcm = decode_pcm(events, RATE).unwrap();

        // Assert: zeros in the gap and the total length ends with the second run
        assert!(
            pcm.samples[first.samples.len()..gap_start]
                .iter()
                .all(|&sample| sample == 0),
            "gap between {} and {gap_start} is not silent",
            first.samples.len()
        );
        let expected_end = gap_start + first.samples.len();
        assert!(
            pcm.samples.len().abs_diff(expected_end) <= FRAME_SAMPLES,
            "length {}, expected about {expected_end}",
            pcm.samples.len()
        );
        assert!(
            pcm.samples[gap_start..]
                .iter()
                .any(|&sample| sample.abs() > 1_000)
        );
    }

    #[test]
    fn keeps_a_thirty_day_shift_in_the_start() {
        // Arrange: the fixture audio shifted 30 days later
        let shift = Timestamp::from_micros(30 * 24 * 60 * 60 * 1_000_000);
        let on_time = decode_pcm(source(audio_events()).unwrap(), RATE).unwrap();
        let events = source(shifted(audio_events(), shift)).unwrap();

        // Act
        let pcm = decode_pcm(events, RATE).unwrap();

        // Assert: the shift only moves start, not the stored samples
        let expected = on_time.start + sample_index(shift) as u64;
        assert!(
            pcm.start.abs_diff(expected) <= FRAME_SAMPLES as u64,
            "start {}, expected about {expected}",
            pcm.start
        );
        assert_eq!(pcm.samples, on_time.samples);
    }

    #[test]
    fn rejects_a_timeline_longer_than_six_hours() {
        // Arrange: two runs seven hours apart
        let shift = Timestamp::from_micros(7 * 60 * 60 * 1_000_000);
        let events: Vec<MediaEvent> = audio_events()
            .into_iter()
            .chain(shifted(audio_events(), shift))
            .collect();

        // Act
        let error = decode_pcm(source(events).unwrap(), RATE).unwrap_err();

        // Assert
        assert!(error.to_string().contains("6 hours"), "{error:#}");
    }

    #[test]
    fn rejects_a_timestamp_out_of_range() {
        // Arrange: a timestamp whose nanosecond form overflows
        let events = shifted(audio_events(), Timestamp::from_micros(u64::MAX / 2));
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(decode_pcm(source(events).unwrap(), RATE));
        });

        // Act / Assert: fails quickly instead of hanging
        let result = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("decode_pcm did not finish");
        assert!(result.is_err());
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
        assert_eq!(pcm.start, 0);
        assert!(pcm.samples.is_empty());
    }

    #[test]
    fn rejects_a_source_that_fails() {
        // Arrange
        let events: EventSource = Box::new(std::iter::once(Err(anyhow!("broken file"))));

        // Act / Assert
        assert!(decode_pcm(events, RATE).is_err());
    }
}

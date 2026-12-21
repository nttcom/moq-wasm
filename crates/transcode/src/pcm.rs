use anyhow::{Context, Result, anyhow, bail};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::AppSink;

use crate::compositor::{EventSource, feed_audio, source_properties, with_samples};
use crate::pipeline::{app_sink, app_source, launch};

const NANOS_PER_SECOND: u128 = 1_000_000_000;
const PULL_TIMEOUT: gst::ClockTime = gst::ClockTime::from_mseconds(100);

/// Decodes into interleaved mono samples of `format` at `rate`, calling
/// `on_buffer` with each buffer's timestamp and raw bytes.
pub(crate) fn decode_audio(
    events: EventSource,
    format: &str,
    rate: u32,
    name: &str,
    mut on_buffer: impl FnMut(gst::ClockTime, &[u8]),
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
            if let Err(error) = feed_audio(&source, events) {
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
    on_buffer: &mut impl FnMut(gst::ClockTime, &[u8]),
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
            on_buffer(pts, map.as_slice());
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

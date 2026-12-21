use anyhow::{Context, Result, anyhow, bail};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::{AppSink, AppSrc};
use mediapack::VideoSample;

use crate::compositor::{EventSource, feed_audio, source_properties, with_samples};

const PULL_TIMEOUT: gst::ClockTime = gst::ClockTime::from_mseconds(100);

pub(crate) fn launch(description: &str, name: &str) -> Result<gst::Pipeline> {
    gst::init()?;
    gst::parse::launch(description)
        .with_context(|| format!("build {name} pipeline"))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("{name} description did not produce a pipeline"))
}

pub(crate) fn app_source(pipeline: &gst::Pipeline, name: &str) -> Result<AppSrc> {
    pipeline
        .by_name(name)
        .with_context(|| format!("missing appsrc {name}"))?
        .downcast::<AppSrc>()
        .map_err(|_| anyhow!("{name} is not an appsrc"))
}

pub(crate) fn app_sink(pipeline: &gst::Pipeline, name: &str) -> Result<AppSink> {
    pipeline
        .by_name(name)
        .with_context(|| format!("missing appsink {name}"))?
        .downcast::<AppSink>()
        .map_err(|_| anyhow!("{name} is not an appsink"))
}

/// Decodes an audio source whose timestamps are on a shared timeline into
/// interleaved mono samples of `format` at `rate`, calling `on_buffer` with
/// each buffer's timestamp and raw bytes. A source without audio samples
/// yields no buffers. Fails when the source or the decoder fails.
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

pub(crate) fn end_of_stream(source: &AppSrc) -> Result<()> {
    source
        .end_of_stream()
        .map(|_| ())
        .map_err(|error| anyhow!("signal end of stream: {error:?}"))
}

pub(crate) fn video_buffer(
    sample: &VideoSample,
    duration: Option<gst::ClockTime>,
) -> Result<gst::Buffer> {
    let mut buffer = gst::Buffer::from_slice(sample.data.clone());
    {
        let buffer = buffer
            .get_mut()
            .ok_or_else(|| anyhow!("fresh buffer is shared"))?;
        buffer.set_pts(gst::ClockTime::from_useconds(sample.pts.micros()));
        buffer.set_dts(gst::ClockTime::from_useconds(sample.dts.micros()));
        buffer.set_duration(duration);
        if !sample.is_keyframe {
            buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
        }
    }
    Ok(buffer)
}

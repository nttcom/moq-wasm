use anyhow::{Context, Result, anyhow};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::{AppSink, AppSrc};
use mediapack::{MediaEvent, Timestamp, VideoSample};

use crate::compositor::EventSource;

/// Converts a timeline timestamp to a GStreamer clock time, rejecting values
/// whose nanosecond form cannot be added to safely.
pub(crate) fn clock_time(timestamp: Timestamp) -> Result<gst::ClockTime> {
    let nanos = timestamp
        .micros()
        .checked_mul(1_000)
        .filter(|nanos| *nanos <= i64::MAX as u64)
        .context("timestamp out of range")?;
    Ok(gst::ClockTime::from_nseconds(nanos))
}

/// `events` without the samples whose timestamps [`clock_time`] rejects, which
/// would fail the rest of the source with them.
pub(crate) fn within_clock(events: EventSource) -> EventSource {
    samples_within(events, |timestamp| clock_time(timestamp).is_ok())
}

/// `events` without the samples that have a timestamp `within` rejects.
pub(crate) fn samples_within(
    events: EventSource,
    within: impl Fn(Timestamp) -> bool + Send + 'static,
) -> EventSource {
    Box::new(events.filter(move |event| match event {
        Ok(MediaEvent::Video(sample)) => within(sample.pts) && within(sample.dts),
        Ok(MediaEvent::Audio(sample)) => within(sample.pts),
        _ => true,
    }))
}

/// Runs a feeder's work, turning a panic into an error so the pull loop ends
/// instead of waiting for an end of stream that never arrives.
pub(crate) fn run_feeder(feed: impl FnOnce() -> Result<()>) -> Result<()> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(feed)) {
        Ok(result) => result,
        Err(panic) => Err(anyhow!(
            "feeder panicked: {}",
            panic_message(panic.as_ref())
        )),
    }
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = panic.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = panic.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic".to_string()
    }
}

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

pub(crate) fn end_of_stream(source: &AppSrc) -> Result<()> {
    source
        .end_of_stream()
        .map(|_| ())
        .map_err(|error| anyhow!("signal end of stream: {error:?}"))
}

pub(crate) fn bus_error(name: &str, error: &gst::message::Error) -> anyhow::Error {
    anyhow!(
        "{name} pipeline error: {} ({:?})",
        error.error(),
        error.debug()
    )
}

/// A feeder that fails leaves `appsrc` without EOS, so `appsink` alone would
/// wait forever.
pub(crate) fn check_failure(
    bus: &gst::Bus,
    failure_receiver: &std::sync::mpsc::Receiver<anyhow::Error>,
    name: &str,
    feed_context: &str,
) -> Result<()> {
    if let Ok(error) = failure_receiver.try_recv() {
        return Err(error.context(feed_context.to_string()));
    }
    if let Some(message) = bus.pop_filtered(&[gst::MessageType::Error])
        && let gst::MessageView::Error(error) = message.view()
    {
        return Err(bus_error(name, error));
    }
    Ok(())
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
        buffer.set_pts(clock_time(sample.pts)?);
        buffer.set_dts(clock_time(sample.dts)?);
        buffer.set_duration(duration);
        if !sample.is_keyframe {
            buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
        }
    }
    Ok(buffer)
}

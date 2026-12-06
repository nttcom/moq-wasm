use anyhow::{Context, Result, anyhow};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::{AppSink, AppSrc};
use mediapack::VideoSample;

/// Initializes GStreamer and builds the `name` pipeline from `description`.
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

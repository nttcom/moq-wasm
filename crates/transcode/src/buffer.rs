use anyhow::{Result, anyhow};
use gstreamer as gst;
use mediapack::{VideoSample, raw_video::RawVideoFrame};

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

/// GStreamer's Y42B layout is the planes back to back, as `RawVideoFrame`
/// holds them, when the width is a multiple of 8.
pub(crate) fn raw_video_buffer(frame: &RawVideoFrame) -> Result<gst::Buffer> {
    let mut buffer = gst::Buffer::from_slice(frame.data.clone());
    buffer
        .get_mut()
        .ok_or_else(|| anyhow!("fresh buffer is shared"))?
        .set_pts(gst::ClockTime::from_useconds(frame.pts.micros()));
    Ok(buffer)
}

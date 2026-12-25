use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::{AppSink, AppSrc};
use mediapack::MediaEvent;

use crate::compositor::{EventSource, push, source_properties, video_caps, with_samples};
use crate::pipeline::{
    app_sink, app_source, check_failure, end_of_stream, launch, run_feeder, video_buffer,
};

const PULL_TIMEOUT: gst::ClockTime = gst::ClockTime::from_mseconds(100);
const JPEG_QUALITY: i32 = 85;
const LUMA_WIDTH: u32 = 64;
const LUMA_HEIGHT: u32 = 36;
const LUMA_BYTES: usize = (LUMA_WIDTH * LUMA_HEIGHT) as usize;

/// One frame sampled from a video source.
#[derive(Debug)]
pub struct SampledFrame {
    /// Presentation time on the input's timeline, in microseconds.
    pub timestamp_us: u64,
    /// JPEG, scaled so the longer side is at most `max_side` px, aspect kept.
    pub jpeg: Vec<u8>,
    /// 64x36 8-bit grayscale thumbnail (row-major, 2304 bytes) for cheap near-duplicate checks.
    pub luma: Vec<u8>,
}

/// Decodes a video event source and returns one frame per non-empty `interval` slot.
/// For each interval slot it takes the first decoded frame at or after the slot
/// start (slot k starts at first_pts + k*interval); slots with no frames get no frame,
/// and no more than 2,160 frames are returned.
/// Output ignores pixel aspect ratio.
/// The luma thumbnail is stretched to 64x36.
/// Blocks until the whole source is read. Returns an empty Vec for a source
/// without video frames. Fails when the source or the decoder fails.
pub fn sample_frames(
    events: EventSource,
    interval: Duration,
    max_side: u32,
) -> Result<Vec<SampledFrame>> {
    let interval_us = interval.as_micros();
    ensure!(interval_us > 0, "sampling interval must be at least 1 us");
    ensure!(max_side > 0, "max_side must be positive");
    let Some(events) = with_samples(events)? else {
        return Ok(Vec::new());
    };
    let pipeline = launch(
        &format!(
            "appsrc name=video {} ! decodebin3 ! identity name=gate ! videoconvert name=convert ! \
             video/x-raw,format=I420 ! tee name=split \
             split. ! queue ! videoscale ! capsfilter name=jpeg_caps caps=\"video/x-raw\" ! \
             videoconvert ! video/x-raw,format=RGBx ! videoconvert ! \
             video/x-raw,format=I420,colorimetry=1:4:0:0 ! \
             jpegenc quality={JPEG_QUALITY} ! appsink name=jpeg sync=false \
             split. ! queue ! videoscale ! videoconvert ! \
             video/x-raw,format=GRAY8,width={LUMA_WIDTH},height={LUMA_HEIGHT} ! \
             appsink name=luma sync=false",
            source_properties()
        ),
        "frames",
    )?;
    let source = app_source(&pipeline, "video")?;
    let jpeg_sink = app_sink(&pipeline, "jpeg")?;
    let luma_sink = app_sink(&pipeline, "luma")?;
    let bus = pipeline.bus().context("frames pipeline has no bus")?;
    let jpeg_caps = pipeline
        .by_name("jpeg_caps")
        .context("missing jpeg capsfilter")?;
    let gate = pipeline
        .by_name("gate")
        .context("missing identity gate element")?;
    let gate_src = gate
        .static_pad("src")
        .context("identity gate has no src pad")?;
    let probe_error = Arc::new(Mutex::new(None::<String>));
    install_gate_probe(
        &gate_src,
        jpeg_caps,
        interval_us,
        max_side,
        probe_error.clone(),
    )?;
    if let Err(error) = pipeline.set_state(gst::State::Playing) {
        let _ = pipeline.set_state(gst::State::Null);
        return Err(error).context("start frames pipeline");
    }
    let (failure_sender, failure_receiver) = std::sync::mpsc::channel();
    let feeder = match std::thread::Builder::new()
        .name("frames-video".to_string())
        .spawn(move || {
            if let Err(error) = run_feeder(|| feed_video_samples(&source, events)) {
                let _ = failure_sender.send(error);
            }
        }) {
        Ok(feeder) => feeder,
        Err(error) => {
            let _ = pipeline.set_state(gst::State::Null);
            return Err(error).context("spawn frames feeder");
        }
    };
    let sampled = pull_frames(
        &jpeg_sink,
        &luma_sink,
        &bus,
        &failure_receiver,
        &probe_error,
    );
    // Unblocks a feeder still pushing into a stopped pipeline.
    let _ = pipeline.set_state(gst::State::Null);
    feeder
        .join()
        .map_err(|_| anyhow!("frames feeder panicked"))?;
    sampled
}

fn feed_video_samples(source: &AppSrc, events: EventSource) -> Result<()> {
    let mut next_caps = None;
    for event in events {
        match event? {
            MediaEvent::VideoConfig(config) => next_caps = Some(video_caps(&config)),
            MediaEvent::Video(sample) => {
                if let Some(caps) = next_caps.take() {
                    source.set_caps(Some(&caps));
                }
                ensure!(source.caps().is_some(), "video sample before a VideoConfig");
                push(source, video_buffer(&sample, None)?)?;
            }
            MediaEvent::Streams(_) => {}
            MediaEvent::AudioConfig(_) | MediaEvent::Audio(_) => bail!("audio on a video source"),
        }
    }
    end_of_stream(source)
}

struct GateState {
    selector: SlotSelector,
    size: Option<(u32, u32)>,
}

fn install_gate_probe(
    pad: &gst::Pad,
    jpeg_caps: gst::Element,
    interval_us: u128,
    max_side: u32,
    error: Arc<Mutex<Option<String>>>,
) -> Result<()> {
    let state = Mutex::new(GateState {
        selector: SlotSelector::new(interval_us),
        size: None,
    });
    pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        let Some(gst::PadProbeData::Buffer(buffer)) = &info.data else {
            return gst::PadProbeReturn::Ok;
        };
        let Some(pts) = buffer.pts() else {
            *error.lock().expect("gate error lock") =
                Some("decoded video frame without a timestamp".to_string());
            return gst::PadProbeReturn::Drop;
        };
        let mut state = state.lock().expect("gate state lock");
        if !state.selector.accepts(pts.useconds()) {
            return gst::PadProbeReturn::Drop;
        }
        let Some((width, height)) = pad.current_caps().as_deref().and_then(video_dimensions) else {
            *error.lock().expect("gate error lock") =
                Some("decoded video frame without width and height".to_string());
            return gst::PadProbeReturn::Drop;
        };
        let target = scaled_size(width, height, max_side);
        if state.size != Some(target) {
            let caps = gst::Caps::builder("video/x-raw")
                .field("width", target.0 as i32)
                .field("height", target.1 as i32)
                .build();
            jpeg_caps.set_property("caps", &caps);
            state.size = Some(target);
        }
        gst::PadProbeReturn::Ok
    })
    .context("install frame gate probe")?;
    Ok(())
}

fn video_dimensions(caps: &gst::CapsRef) -> Option<(u32, u32)> {
    let structure = caps.structure(0)?;
    let width = structure.get::<i32>("width").ok()?;
    let height = structure.get::<i32>("height").ok()?;
    (width > 0 && height > 0).then_some((width as u32, height as u32))
}

fn scaled_size(width: u32, height: u32, max_side: u32) -> (u32, u32) {
    let longer = width.max(height);
    if longer <= max_side {
        return (width, height);
    }
    let scale = |side: u32| {
        let scaled =
            (u64::from(side) * u64::from(max_side) + u64::from(longer) / 2) / u64::from(longer);
        (scaled as u32).max(1)
    };
    (scale(width), scale(height))
}

fn pull_frames(
    jpeg_sink: &AppSink,
    luma_sink: &AppSink,
    bus: &gst::Bus,
    failure_receiver: &std::sync::mpsc::Receiver<anyhow::Error>,
    probe_error: &Arc<Mutex<Option<String>>>,
) -> Result<Vec<SampledFrame>> {
    let mut frames = Vec::new();
    let mut jpeg_pending: Option<gst::Sample> = None;
    let mut luma_pending: Option<gst::Sample> = None;
    loop {
        if jpeg_pending.is_none() {
            jpeg_pending = jpeg_sink.try_pull_sample(PULL_TIMEOUT);
        }
        if luma_pending.is_none() {
            luma_pending = luma_sink.try_pull_sample(PULL_TIMEOUT);
        }
        if jpeg_pending.is_some() && luma_pending.is_some() {
            let jpeg = jpeg_pending.take().context("missing jpeg sample")?;
            let luma = luma_pending.take().context("missing luma sample")?;
            frames.push(sampled_frame(&jpeg, &luma)?);
            continue;
        }
        if let Some(message) = probe_error.lock().expect("gate error lock").take() {
            return Err(anyhow!(message));
        }
        check_failure(bus, failure_receiver, "frames", "feed video frames")?;
        if jpeg_sink.is_eos() && luma_sink.is_eos() {
            if jpeg_pending.is_some() || luma_pending.is_some() {
                bail!("unpaired sample at end of frames pipeline");
            }
            return Ok(frames);
        }
    }
}

fn sampled_frame(jpeg: &gst::Sample, luma: &gst::Sample) -> Result<SampledFrame> {
    let jpeg_buffer = jpeg.buffer().context("jpeg sample without a buffer")?;
    let luma_buffer = luma.buffer().context("luma sample without a buffer")?;
    let jpeg_pts = jpeg_buffer
        .pts()
        .context("decoded frame without a timestamp")?;
    let luma_pts = luma_buffer
        .pts()
        .context("luma frame without a timestamp")?;
    ensure!(
        jpeg_pts == luma_pts,
        "jpeg frame at {jpeg_pts:?} and luma frame at {luma_pts:?} differ"
    );
    let timestamp_us = jpeg_pts.useconds();
    let jpeg_map = jpeg_buffer
        .map_readable()
        .map_err(|_| anyhow!("cannot read encoded jpeg"))?;
    let luma_map = luma_buffer
        .map_readable()
        .map_err(|_| anyhow!("cannot read luma thumbnail"))?;
    ensure!(
        luma_map.as_slice().len() == LUMA_BYTES,
        "luma thumbnail has {} bytes, expected {LUMA_BYTES}",
        luma_map.as_slice().len()
    );
    Ok(SampledFrame {
        timestamp_us,
        jpeg: jpeg_map.as_slice().to_vec(),
        luma: luma_map.as_slice().to_vec(),
    })
}

/// Frames taken from one source, 6 hours at 10 s intervals: they are all held
/// in memory, and the publisher's timestamps decide how many slots there are.
const MAX_FRAMES: usize = 2_160;

struct SlotSelector {
    accepted: usize,
    first_pts: Option<u64>,
    next_slot_us: u128,
    interval_us: u128,
}

impl SlotSelector {
    fn new(interval_us: u128) -> Self {
        Self {
            accepted: 0,
            first_pts: None,
            next_slot_us: 0,
            interval_us,
        }
    }

    fn accepts(&mut self, pts_us: u64) -> bool {
        if self.accepted == MAX_FRAMES {
            return false;
        }
        let Some(first) = self.first_pts else {
            self.first_pts = Some(pts_us);
            self.next_slot_us = u128::from(pts_us) + self.interval_us;
            self.accepted += 1;
            return true;
        };
        if u128::from(pts_us) < self.next_slot_us {
            return false;
        }
        let elapsed = u128::from(pts_us) - u128::from(first);
        let slot = elapsed / self.interval_us + 1;
        self.next_slot_us = u128::from(first) + slot * self.interval_us;
        self.accepted += 1;
        true
    }
}

#[cfg(test)]
fn select_slot_frames(pts_us: &[u64], interval_us: u128) -> Vec<usize> {
    let mut selector = SlotSelector::new(interval_us);
    pts_us
        .iter()
        .enumerate()
        .filter_map(|(index, &pts)| selector.accepts(pts).then_some(index))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use mediapack::{MediaEvent, Timestamp, loc::VideoCodec};
    use proptest::prelude::*;

    use super::*;
    use crate::test_support::{
        decode_in_software, shifted, source, synthetic_video_events,
        synthetic_video_events_with_pattern,
    };

    const FRAMES: usize = 150;
    const SHIFT: Timestamp = Timestamp::from_millis(1_000);
    const INTERVAL: Duration = Duration::from_secs(2);
    const INTERVAL_US: u64 = 2_000_000;
    const MAX_SIDE: u32 = 80;
    const EXPECTED_JPEG_SIZE: (u32, u32) = (80, 45);
    const FRAME_DURATION_US: u64 = 33_334;

    fn first_video_pts(events: &[MediaEvent]) -> u64 {
        events
            .iter()
            .find_map(|event| match event {
                MediaEvent::Video(sample) => Some(sample.pts.micros()),
                _ => None,
            })
            .expect("synthetic video has a frame")
    }

    fn decode_jpeg_dimensions(jpeg: &[u8]) -> (u32, u32) {
        let pipeline = launch(
            "appsrc name=src caps=\"image/jpeg\" ! jpegdec ! videoconvert ! \
             video/x-raw,format=GRAY8 ! appsink name=sink sync=false",
            "jpeg-test",
        )
        .unwrap();
        let source = app_source(&pipeline, "src").unwrap();
        let sink = app_sink(&pipeline, "sink").unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        source
            .push_buffer(gst::Buffer::from_slice(jpeg.to_vec()))
            .unwrap();
        source.end_of_stream().unwrap();
        let sample = sink
            .try_pull_sample(gst::ClockTime::from_seconds(5))
            .expect("jpeg decoded");
        let caps = sample.caps().expect("decoded jpeg has caps");
        let structure = caps.structure(0).expect("decoded jpeg caps structure");
        let width = structure.get::<i32>("width").unwrap() as u32;
        let height = structure.get::<i32>("height").unwrap() as u32;
        pipeline.set_state(gst::State::Null).unwrap();
        (width, height)
    }

    fn decode_jpeg_mean_luma(jpeg: &[u8]) -> f32 {
        let pipeline = launch(
            "appsrc name=src caps=\"image/jpeg\" ! jpegdec ! videoconvert ! \
             video/x-raw,format=GRAY8 ! appsink name=sink sync=false",
            "jpeg-luma-test",
        )
        .unwrap();
        let source = app_source(&pipeline, "src").unwrap();
        let sink = app_sink(&pipeline, "sink").unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        source
            .push_buffer(gst::Buffer::from_slice(jpeg.to_vec()))
            .unwrap();
        source.end_of_stream().unwrap();
        let sample = sink
            .try_pull_sample(gst::ClockTime::from_seconds(5))
            .expect("jpeg decoded");
        let buffer = sample.buffer().expect("jpeg buffer");
        let map = buffer.map_readable().expect("readable jpeg luma");
        let sum: u64 = map.as_slice().iter().map(|&value| u64::from(value)).sum();
        let mean = sum as f32 / map.as_slice().len() as f32;
        pipeline.set_state(gst::State::Null).unwrap();
        mean
    }

    fn sampled_mean_luma(pattern: &str) -> f32 {
        decode_in_software();
        let events = synthetic_video_events_with_pattern(VideoCodec::H264, 1, pattern);
        let frames = sample_frames(source(events).unwrap(), INTERVAL, MAX_SIDE).unwrap();
        assert_eq!(frames.len(), 1, "{pattern}");
        decode_jpeg_mean_luma(&frames[0].jpeg)
    }

    #[test]
    fn writes_full_range_jpeg_luma() {
        // Arrange / Act: white and black 160x90 clips encode as BT.601 limited range
        let white = sampled_mean_luma("white");
        let black = sampled_mean_luma("black");

        // Assert: the JPEG carries full-range black and white
        assert!(white > 245.0, "white mean luma {white}");
        assert!(black < 10.0, "black mean luma {black}");
    }

    fn assert_sampled(codec: VideoCodec, frames: &[SampledFrame], first_pts: u64) {
        assert_eq!(frames.len(), 3, "{codec:?}");
        assert_eq!(frames[0].timestamp_us, first_pts, "{codec:?}");
        for (slot, frame) in frames.iter().enumerate() {
            let slot_start = first_pts + slot as u64 * INTERVAL_US;
            assert!(
                frame.timestamp_us >= slot_start,
                "{codec:?} slot {slot}: timestamp {} before slot start {slot_start}",
                frame.timestamp_us
            );
            assert!(
                frame.timestamp_us < slot_start + FRAME_DURATION_US,
                "{codec:?} slot {slot}: timestamp {} at or after {}",
                frame.timestamp_us,
                slot_start + FRAME_DURATION_US
            );
            assert_eq!(
                decode_jpeg_dimensions(&frame.jpeg),
                EXPECTED_JPEG_SIZE,
                "{codec:?} slot {slot}"
            );
            assert_eq!(frame.luma.len(), LUMA_BYTES, "{codec:?} slot {slot}");
        }
    }

    #[test]
    fn a_source_yields_no_more_than_the_frame_limit() {
        // Arrange: 3,000 frames, each in its own 10 s slot
        let pts: Vec<u64> = (0..3_000).map(|index| index * 10_000_000).collect();

        // Act
        let selected = select_slot_frames(&pts, 10_000_000);

        // Assert
        assert_eq!(selected, (0..2_160).collect::<Vec<_>>());
    }

    #[test]
    fn samples_h264_at_two_second_intervals() {
        // Arrange
        decode_in_software();
        let events = shifted(synthetic_video_events(VideoCodec::H264, FRAMES), SHIFT);
        let first_pts = first_video_pts(&events);

        // Act
        let frames = sample_frames(source(events).unwrap(), INTERVAL, MAX_SIDE).unwrap();

        // Assert
        assert_sampled(VideoCodec::H264, &frames, first_pts);
    }

    #[test]
    fn samples_vp8_at_two_second_intervals() {
        // Arrange
        decode_in_software();
        let events = shifted(synthetic_video_events(VideoCodec::Vp8, FRAMES), SHIFT);
        let first_pts = first_video_pts(&events);

        // Act
        let frames = sample_frames(source(events).unwrap(), INTERVAL, MAX_SIDE).unwrap();

        // Assert
        assert_sampled(VideoCodec::Vp8, &frames, first_pts);
    }

    #[test]
    fn an_empty_source_has_no_frames() {
        // Arrange
        let events: EventSource = Box::new(std::iter::empty());

        // Act
        let frames = sample_frames(events, INTERVAL, MAX_SIDE).unwrap();

        // Assert
        assert!(frames.is_empty());
    }

    #[test]
    fn a_source_without_video_frames_has_no_frames() {
        // Arrange: a video configuration without any frame
        let events: Vec<MediaEvent> = synthetic_video_events(VideoCodec::H264, 1)
            .into_iter()
            .filter(|event| matches!(event, MediaEvent::VideoConfig(_)))
            .collect();

        // Act
        let frames = sample_frames(source(events).unwrap(), INTERVAL, MAX_SIDE).unwrap();

        // Assert
        assert!(frames.is_empty());
    }

    #[test]
    fn rejects_a_source_that_fails() {
        // Arrange
        let events: EventSource = Box::new(std::iter::once(Err(anyhow!("broken file"))));

        // Act / Assert
        assert!(sample_frames(events, INTERVAL, MAX_SIDE).is_err());
    }

    #[test]
    fn rejects_a_timestamp_out_of_range() {
        // Arrange: every frame at a timestamp whose nanosecond form overflows
        decode_in_software();
        let events = shifted(
            synthetic_video_events(VideoCodec::H264, 1),
            Timestamp::from_micros(u64::MAX / 2),
        );
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(sample_frames(source(events).unwrap(), INTERVAL, MAX_SIDE));
        });

        // Act / Assert: fails quickly instead of hanging
        let result = receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("sample_frames did not finish");
        assert!(result.is_err());
    }

    #[test]
    fn rejects_a_jump_out_of_range_inside_a_video_track() {
        // Arrange: the second frame jumps to a timestamp whose nanosecond form overflows
        decode_in_software();
        let mut seen = 0;
        let events: Vec<MediaEvent> = synthetic_video_events(VideoCodec::H264, 2)
            .into_iter()
            .map(|event| match event {
                MediaEvent::Video(mut sample) => {
                    if seen > 0 {
                        sample.pts = Timestamp::from_micros(u64::MAX / 2);
                        sample.dts = Timestamp::from_micros(u64::MAX / 2);
                    }
                    seen += 1;
                    MediaEvent::Video(sample)
                }
                other => other,
            })
            .collect();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(sample_frames(source(events).unwrap(), INTERVAL, MAX_SIDE));
        });

        // Act / Assert: fails quickly instead of hanging
        let result = receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("sample_frames did not finish");
        assert!(result.is_err());
    }

    fn pts_and_interval() -> impl Strategy<Value = (u64, Vec<u64>)> {
        (1u64..=1_000_000).prop_flat_map(|interval_us| {
            let start = prop_oneof![Just(0u64), Just(u64::MAX), 0u64..=1_000_000];
            let steps = prop::collection::vec(
                prop_oneof![
                    3 => Just(0i64),
                    2 => 1..=interval_us as i64,
                    2 => (interval_us as i64 + 1)..=(interval_us as i64 * 3),
                    2 => -(interval_us as i64)..=-1,
                ],
                0..=20,
            );
            (start, steps).prop_map(move |(start, steps)| {
                let mut pts = Vec::with_capacity(steps.len());
                let mut current = start;
                for step in steps {
                    pts.push(current);
                    current = current.saturating_add_signed(step);
                }
                (interval_us, pts)
            })
        })
    }

    proptest! {
        #[test]
        fn selects_the_first_frame_at_or_after_each_slot(
            (interval_us, pts) in pts_and_interval()
        ) {
            // Arrange
            let interval = u128::from(interval_us);

            // Act
            let selected = select_slot_frames(&pts, interval);

            // Assert
            if pts.is_empty() {
                prop_assert!(selected.is_empty());
            } else {
                let first = pts[0];
                for window in selected.windows(2) {
                    prop_assert!(pts[window[0]] <= pts[window[1]]);
                }
                let mut slots = BTreeMap::new();
                for &index in &selected {
                    let frame_pts = pts[index];
                    prop_assert!(frame_pts >= first);
                    let slot = (u128::from(frame_pts) - u128::from(first)) / interval;
                    prop_assert!(
                        slots.insert(slot, index).is_none(),
                        "slot {} has more than one frame",
                        slot
                    );
                    let slot_start = u128::from(first) + slot * interval;
                    let first_at_or_after = pts
                        .iter()
                        .position(|&pts| u128::from(pts) >= slot_start)
                        .expect("chosen frame is at or after its slot start");
                    prop_assert_eq!(index, first_at_or_after);
                }
            }
        }

        #[test]
        fn selects_a_frame_for_every_slot_that_has_one(
            (interval_us, pts) in pts_and_interval()
        ) {
            // Arrange
            let interval = u128::from(interval_us);
            let first = pts.first().copied();

            // Act
            let selected = select_slot_frames(&pts, interval);

            // Assert: any unselected frame at or after the first has an earlier
            // selected frame in the same or a later slot
            if let Some(first) = first {
                for (j, &pts_j) in pts.iter().enumerate() {
                    if selected.contains(&j) || pts_j < first {
                        continue;
                    }
                    let slot_j = (u128::from(pts_j) - u128::from(first)) / interval;
                    let covered = selected.iter().any(|&i| {
                        i < j && (u128::from(pts[i]) - u128::from(first)) / interval >= slot_j
                    });
                    prop_assert!(
                        covered,
                        "unselected frame {} at {} (slot {}) has no earlier selected frame in \
                         that slot or later; selected {:?}",
                        j,
                        pts_j,
                        slot_j,
                        selected
                    );
                }
            }
        }
    }
}

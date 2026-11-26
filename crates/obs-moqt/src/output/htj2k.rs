use std::{
    ffi::{CStr, c_void},
    slice,
    sync::{Arc, atomic::Ordering},
};

use anyhow::Result;
use broadcast::{
    Broadcast, BroadcastWriter, PushOutcome, RenditionConfig, RenditionKeyframes, RenditionTrack,
    SourceTracks,
};
use mediapack::{
    MediaEvent, StreamSet, VideoConfig,
    htj2k::{Htj2kConfig, Htj2kSampling},
    raw_video::{RawVideoFormat, RawVideoFrame},
};
use tokio::{sync::mpsc, task::JoinHandle};
use transcode::htj2k::{EncodePipeline, EncodedFrame, PROXY_SCALE};

use super::{Publish, Shared, contain_panic, output, output_info, register_output};
use crate::{
    libobs::{
        OBS_OUTPUT_DISCONNECTED, OBS_OUTPUT_VIDEO, ObsData, ObsOutput, ObsOutputInfo, VIDEO_CS_709,
        VIDEO_FORMAT_I422, VIDEO_RANGE_PARTIAL, VideoData, VideoScaleInfo,
        obs_output_can_begin_data_capture, obs_output_get_height, obs_output_get_settings,
        obs_output_get_width, obs_output_set_video_conversion,
    },
    raw_video_input::RawVideoInput,
};

/// The track names the HTJ2K editor and `clip-export` read, as
/// `ingest-gateway` publishes them for an RFC 4175 camera.
const FULL_TRACK_NAME: &str = "full";
const PROXY_TRACK_NAME: &str = "proxy";
/// OBS's frames waiting for the encode pipeline; a frame that finds the
/// queue full is dropped, so OBS's video thread never waits.
const FRAME_QUEUE_CAPACITY: usize = 2;

/// `moqt_htj2k_output`: OBS's composited picture, converted by libobs to BT.709
/// limited range 4:2:2, as HTJ2K full and proxy tracks. Video only. Its
/// settings are its own, the five `moqt_service` ones, and the dock starts
/// it.
pub(super) fn register() {
    register_output(&ObsOutputInfo {
        flags: OBS_OUTPUT_VIDEO,
        raw_video: Some(raw_video),
        ..output_info::<Htj2k>(c"moqt_htj2k_output")
    });
}

struct Htj2k {
    broadcast: Broadcast,
    format: RawVideoFormat,
    input: RawVideoInput,
    frame_sender: mpsc::Sender<RawVideoFrame>,
    _publish_task: Htj2kPublishTask,
}

impl Publish for Htj2k {
    const NAME: &'static CStr = c"MoQT HTJ2K Output";

    unsafe fn settings(output: *mut ObsOutput) -> *mut ObsData {
        // SAFETY: the caller's contract.
        unsafe { obs_output_get_settings(output) }
    }

    unsafe fn prepare(output: *mut ObsOutput) -> bool {
        // SAFETY: the caller's contract; libobs copies the conversion.
        unsafe {
            let conversion = VideoScaleInfo {
                format: VIDEO_FORMAT_I422,
                width: obs_output_get_width(output),
                height: obs_output_get_height(output),
                range: VIDEO_RANGE_PARTIAL,
                colorspace: VIDEO_CS_709,
            };
            obs_output_set_video_conversion(output, &conversion);
            obs_output_can_begin_data_capture(output, 0)
        }
    }

    fn open(broadcast: Broadcast, output: &Arc<Shared<Self>>) -> Result<Self> {
        // SAFETY: `output` is live until `destroy`, which joins the task that
        // calls this first.
        let format = unsafe {
            RawVideoFormat::new(
                obs_output_get_width(output.output.0),
                obs_output_get_height(output.output.0),
            )?
        };
        let pipeline = EncodePipeline::run(format)?;
        let (frame_sender, frame_receiver) = mpsc::channel(FRAME_QUEUE_CAPACITY);
        let publish_task = Htj2kPublishTask::run(
            broadcast.clone(),
            format,
            pipeline,
            frame_receiver,
            output.clone(),
        )?;
        Ok(Self {
            broadcast,
            format,
            input: RawVideoInput::new(format),
            frame_sender,
            _publish_task: publish_task,
        })
    }

    fn broadcast(&self) -> &Broadcast {
        &self.broadcast
    }
}

impl Htj2k {
    /// Copies the frame's planes into one planar frame and queues it. False
    /// when the frame is dropped.
    fn queue(&mut self, frame: &VideoData) -> bool {
        let height = self.format.height as usize;
        let linesizes = [0, 1, 2].map(|plane| frame.linesize[plane] as usize);
        // SAFETY: libobs gives an I422 frame of the conversion's size, whose
        // plane holds `height` rows of `linesize` bytes, for the duration of
        // the `raw_video` callback.
        let planes = [0, 1, 2].map(|plane| unsafe {
            slice::from_raw_parts(frame.data[plane], linesizes[plane] * height)
        });
        let frame = self.input.frame(planes, linesizes, frame.timestamp);
        // A closed queue means the publish task failed and stopped the output.
        self.frame_sender.try_send(frame).is_ok()
    }
}

/// Encodes the queued frames and writes them to the full and proxy tracks;
/// stops the output when the broadcast fails.
struct Htj2kPublishTask {
    handle: JoinHandle<()>,
}

impl Htj2kPublishTask {
    fn run(
        broadcast: Broadcast,
        format: RawVideoFormat,
        mut pipeline: EncodePipeline,
        mut frame_receiver: mpsc::Receiver<RawVideoFrame>,
        output: Arc<Shared<Htj2k>>,
    ) -> Result<Self> {
        let proxy_format =
            RawVideoFormat::new(format.width / PROXY_SCALE, format.height / PROXY_SCALE)?;
        let track_namespace = broadcast.namespace().join("/");
        let mut writer = BroadcastWriter::run(
            broadcast,
            SourceTracks {
                video: FULL_TRACK_NAME.to_string(),
                video_label: format!("Full {}x{}", format.width, format.height),
                audio: format!("{FULL_TRACK_NAME}_audio"),
                audio_label: "Audio".to_string(),
                cmaf: false,
                switching_set: FULL_TRACK_NAME.to_string(),
                ..SourceTracks::default()
            },
        );
        let mut proxy_track = RenditionTrack::new(
            &writer,
            RenditionConfig {
                track: PROXY_TRACK_NAME.to_string(),
                label: format!("Proxy {}x{}", proxy_format.width, proxy_format.height),
                bitrate: None,
                framerate: None,
                cmaf: false,
                keyframes: RenditionKeyframes::SameFrames,
            },
        );
        writer.push(MediaEvent::Streams(StreamSet {
            has_video: true,
            has_audio: false,
        }))?;
        writer.push(config(format))?;
        let handle = tokio::spawn(async move {
            let result = async {
                proxy_track.push(config(proxy_format)).await?;
                loop {
                    tokio::select! {
                        frame = frame_receiver.recv() => {
                            let Some(frame) = frame else { return Ok(()) };
                            if !pipeline.push(frame) {
                                output.dropped_frames.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Some(encoded) = pipeline.next() => {
                            write(&mut writer, &mut proxy_track, encoded?, &output).await?;
                        }
                    }
                }
            }
            .await;
            if let Err(error) = result {
                output.fail(OBS_OUTPUT_DISCONNECTED, &track_namespace, &error);
            }
        });
        Ok(Self { handle })
    }
}

impl Drop for Htj2kPublishTask {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn config(format: RawVideoFormat) -> MediaEvent {
    MediaEvent::VideoConfig(VideoConfig::Htj2k(Htj2kConfig {
        width: format.width,
        height: format.height,
        sampling: Htj2kSampling::YCbCr422,
    }))
}

async fn write(
    writer: &mut BroadcastWriter,
    proxy_track: &mut RenditionTrack,
    encoded: EncodedFrame,
    output: &Shared<Htj2k>,
) -> Result<()> {
    let bytes = encoded.full.data.len() + encoded.proxy.data.len();
    if writer.push(MediaEvent::Video(encoded.full))? == PushOutcome::Dropped {
        output.dropped_frames.fetch_add(1, Ordering::Relaxed);
    }
    proxy_track.push(MediaEvent::Video(encoded.proxy)).await?;
    output
        .total_bytes
        .fetch_add(bytes as u64, Ordering::Relaxed);
    Ok(())
}

impl Shared<Htj2k> {
    fn raw_video(&self, frame: &VideoData) {
        self.deliver(OBS_OUTPUT_DISCONNECTED, |state| {
            if !state.queue(frame) {
                self.dropped_frames.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        });
    }
}

unsafe extern "C" fn raw_video(data: *mut c_void, frame: *mut VideoData) {
    let output = unsafe { output::<Htj2k>(data) };
    let frame = unsafe { &*frame };
    contain_panic((), || output.shared.raw_video(frame));
}

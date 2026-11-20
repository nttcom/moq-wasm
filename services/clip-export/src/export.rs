use std::time::Duration;

use anyhow::{Context, Result, bail};
use broadcast::{
    Broadcast, BroadcastWriter, MoqtTarget, RelayConnection, SourceTracks, VIDEO_TRACK_NAME,
};
use mediapack::{
    MediaEvent, Timestamp, VideoConfig, VideoSample,
    loc::{self, LocObject, VideoCodec},
};
use moqt::{CertificateVerification, ClientConfig, client, object::Location};
use tokio::{
    sync::mpsc,
    task::{self, JoinHandle},
    time::{Instant, sleep, sleep_until, timeout},
};
use transcode::{Rendition, TranscodeInput, Transcoder};

use crate::clip::{ClipRequest, ClipState};

/// The ingest's full-size HTJ2K track of a camera.
const FULL_TRACK_NAME: &str = "full";
/// Every HTJ2K frame decodes on its own, but an H.264 keyframe per frame
/// would multiply the clip's size, so the encoder keys every 2 seconds.
const KEYFRAME_INTERVAL: Duration = Duration::from_secs(2);
/// Bits per pixel and frame of the H.264 clip, at 30 frames per second about
/// 6 Mbps for 1080p.
const BITS_PER_PIXEL: f64 = 0.1;
const NOMINAL_FRAMERATE: f64 = 30.0;
const SAMPLE_QUEUE_CAPACITY: usize = 8;
/// How long an encoded clip waits for its first viewer.
const VIEWER_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// The clip's broadcast stays up this long after its last frame, so the
/// relay delivers the tail before the broadcast ends.
const TAIL: Duration = Duration::from_secs(3);

/// FETCHes the requested frames, re-encodes them to H.264 and plays them
/// once as the live broadcast `clip_namespace`, from its first subscriber on.
pub(crate) async fn export_clip(
    target: &MoqtTarget,
    camera: &[String],
    request: &ClipRequest,
    clip_namespace: Vec<String>,
    mut report: impl FnMut(ClipState),
) -> Result<()> {
    let events = encode(target, camera, request).await?;
    report(ClipState::Ready);
    play(target, clip_namespace, events, report).await
}

async fn encode(
    target: &MoqtTarget,
    camera: &[String],
    request: &ClipRequest,
) -> Result<Vec<MediaEvent>> {
    let session = client::Session::connect(
        &target.url,
        &ClientConfig {
            certificate_verification: CertificateVerification::native_roots_or_disabled(
                target.verify_certificate,
            ),
            authorization_token: target.auth_token.clone().map(Into::into),
            ..ClientConfig::default()
        },
    )
    .await
    .context("connect to the relay")?;
    // FETCH's end object is the last one plus 1 (draft-14 §9.16).
    let end = Location {
        group_id: request.end.group,
        object_id: request.end.object + 1,
    };
    let fetch = session
        .fetch(camera, FULL_TRACK_NAME, request.start.into(), end)
        .await
        .context("FETCH the full track")?;
    let mut demuxer = loc::Demuxer::video(VideoCodec::Htj2k);
    let mut encoder: Option<ClipEncoder> = None;
    let mut keyframes = KeyframeSchedule::default();
    let mut frames = 0_u64;
    while let Some(object) = fetch.next().await? {
        if object.status.is_some() {
            continue;
        }
        let object = LocObject {
            extensions: loc::from_extension_headers(&object.extension_headers),
            payload: object.payload,
        };
        for event in demuxer.push(&object)? {
            match event {
                MediaEvent::VideoConfig(config) if encoder.is_none() => {
                    encoder = Some(ClipEncoder::run(config).await?);
                }
                MediaEvent::Video(mut sample) => {
                    let Some(encoder) = &encoder else {
                        bail!("a frame arrived before the track's configuration");
                    };
                    sample.is_keyframe = keyframes.starts_group(sample.pts);
                    encoder.push(sample).await?;
                    frames += 1;
                }
                _ => {}
            }
        }
    }
    session.close().await;
    let Some(encoder) = encoder else {
        bail!("the FETCH returned no frames");
    };
    let events = encoder.finish().await?;
    tracing::info!(frames, "clip encoded");
    Ok(events)
}

/// A transcoder to H.264 at the source size, fed from a blocking thread
/// since its input blocks while the pipeline is full.
struct ClipEncoder {
    transcoder: Transcoder,
    sample_sender: mpsc::Sender<VideoSample>,
    feeder: JoinHandle<Result<()>>,
}

impl ClipEncoder {
    async fn run(source: VideoConfig) -> Result<Self> {
        let VideoConfig::Htj2k(size) = source else {
            bail!("the full track is not HTJ2K");
        };
        let rendition = Rendition {
            name: "clip".to_owned(),
            width: size.width,
            height: size.height,
            bitrate_kbps: (f64::from(size.width * size.height) * NOMINAL_FRAMERATE * BITS_PER_PIXEL
                / 1000.0) as u32,
        };
        // Building the pipeline loads the GStreamer plugins.
        let transcoder =
            task::spawn_blocking(move || Transcoder::new(&source, &[rendition])).await??;
        let (sample_sender, sample_receiver) = mpsc::channel(SAMPLE_QUEUE_CAPACITY);
        let feeder = feed(transcoder.input(), sample_receiver);
        Ok(Self {
            transcoder,
            sample_sender,
            feeder,
        })
    }

    async fn push(&self, sample: VideoSample) -> Result<()> {
        self.sample_sender
            .send(sample)
            .await
            .context("the transcoder stopped taking frames")
    }

    async fn finish(mut self) -> Result<Vec<MediaEvent>> {
        drop(self.sample_sender);
        self.feeder.await??;
        let mut events = Vec::new();
        while let Some(output) = self.transcoder.next().await {
            events.push(output?.event);
        }
        Ok(events)
    }
}

fn feed(
    input: TranscodeInput,
    mut sample_receiver: mpsc::Receiver<VideoSample>,
) -> JoinHandle<Result<()>> {
    task::spawn_blocking(move || {
        while let Some(sample) = sample_receiver.blocking_recv() {
            input.push(&sample)?;
        }
        input.finish()
    })
}

/// Starts a group with the first frame and with the first frame
/// `KEYFRAME_INTERVAL` after the current group's start.
#[derive(Default)]
struct KeyframeSchedule {
    start: Option<Timestamp>,
}

impl KeyframeSchedule {
    fn starts_group(&mut self, pts: Timestamp) -> bool {
        let starts = self.start.is_none_or(|start| {
            pts.saturating_sub(start).micros() >= KEYFRAME_INTERVAL.as_micros() as u64
        });
        if starts {
            self.start = Some(pts);
        }
        starts
    }
}

async fn play(
    target: &MoqtTarget,
    namespace: Vec<String>,
    events: Vec<MediaEvent>,
    mut report: impl FnMut(ClipState),
) -> Result<()> {
    let broadcast = Broadcast::new(RelayConnection::new(Some(target.clone())), namespace);
    let (demand_sender, mut demand_receiver) = mpsc::unbounded_channel();
    let mut writer = BroadcastWriter::run(
        broadcast,
        SourceTracks {
            demand_sender: Some(demand_sender),
            ..SourceTracks::default()
        },
    );
    let (configs, frames): (Vec<MediaEvent>, Vec<MediaEvent>) = events
        .into_iter()
        .partition(|event| !matches!(event, MediaEvent::Video(_)));
    for event in configs {
        writer.push(event)?;
    }
    // The catalog now lists the video; its first frame waits for a
    // subscriber, so the viewer gets the clip from its first keyframe.
    timeout(VIEWER_TIMEOUT, async {
        while let Some(demand) = demand_receiver.recv().await {
            if demand.wanted && demand.track_name.starts_with(VIDEO_TRACK_NAME) {
                return Ok(());
            }
        }
        bail!("the clip's broadcast ended before a viewer came")
    })
    .await
    .context("no viewer subscribed to the clip")??;
    report(ClipState::Playing);
    let origin = Instant::now();
    for event in frames {
        if let MediaEvent::Video(sample) = &event {
            sleep_until(origin + Duration::from_micros(sample.pts.micros())).await;
        }
        writer.push(event)?;
    }
    sleep(TAIL).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_the_first_frame_and_every_two_seconds_after_a_key() {
        // Arrange
        let mut schedule = KeyframeSchedule::default();
        let millis = [0, 1_000, 1_999, 2_000, 3_000, 4_033];

        // Act
        let keys: Vec<bool> = millis
            .iter()
            .map(|&millis| schedule.starts_group(Timestamp::from_millis(millis)))
            .collect();

        // Assert
        assert_eq!(keys, [true, false, false, true, false, true]);
    }
}

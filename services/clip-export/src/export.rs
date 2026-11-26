use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use broadcast::{
    Broadcast, BroadcastWriter, MoqtTarget, RelayConnection, SourceTracks, VIDEO_TRACK_NAME,
};
use mediapack::{MediaEvent, Timestamp, raw_video::RawVideoFormat};
use moqt::{CertificateVerification, ClientConfig, client, object::Location};
use tokio::{
    sync::mpsc,
    task,
    time::{Instant, sleep, sleep_until, timeout},
};
use transcode::{Rendition, Transcoder};

use crate::{
    picture::Sprite,
    program::{Program, Segment},
    render::{SegmentFrames, render, total_frames},
};

/// The ingest's full-size HTJ2K track of a camera.
const FULL_TRACK_NAME: &str = "full";
const OUTPUT_WIDTH: u32 = 1920;
const OUTPUT_HEIGHT: u32 = 1080;
const FRAMERATE: u32 = 30;
const FRAME_MICROS: u64 = 1_000_000 / FRAMERATE as u64;
/// An H.264 keyframe every 2 seconds of the output.
const KEYFRAME_INTERVAL_FRAMES: u64 = 2 * FRAMERATE as u64;
const BITRATE_KBPS: u32 = 8_000;
/// How long an encoded clip waits for its first viewer.
const VIEWER_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// The clip's broadcast stays up this long after its last frame, so the
/// relay delivers the tail before the broadcast ends.
const TAIL: Duration = Duration::from_secs(3);

/// FETCHes the program's segments and composites them into H.264, reporting
/// the frames rendered so far and the clip's length in frames.
pub(crate) async fn encode_program(
    target: &MoqtTarget,
    program: &Program,
    progress: impl FnMut(u64, u64) + Send + 'static,
) -> Result<Vec<MediaEvent>> {
    let sprites = program
        .overlays
        .iter()
        .map(|overlay| {
            let rgba = BASE64
                .decode(&overlay.rgba)
                .context("overlay RGBA is not Base64")?;
            Sprite::from_rgba(overlay.x, overlay.y, overlay.width, overlay.height, &rgba)
        })
        .collect::<Result<Vec<_>>>()?;
    let segments = fetch_segments(target, &program.segments).await?;
    encode(segments, sprites, progress).await
}

pub(crate) async fn connect(target: &MoqtTarget) -> Result<client::Session> {
    let config = ClientConfig {
        certificate_verification: CertificateVerification::native_roots_or_disabled(
            target.verify_certificate,
        ),
        authorization_token: target.auth_token.clone().map(Into::into),
        ..ClientConfig::default()
    };
    client::Session::connect(&target.url, &config)
        .await
        .with_context(|| format!("connect to {}", target.url))
}

async fn fetch_segments(target: &MoqtTarget, segments: &[Segment]) -> Result<Vec<SegmentFrames>> {
    let session = connect(target).await?;
    let mut fetched = Vec::with_capacity(segments.len());
    for segment in segments {
        let camera: Vec<&str> = segment
            .camera
            .split('/')
            .filter(|part| !part.is_empty())
            .collect();
        // FETCH's end object is the last one plus 1 (draft-14 §9.16).
        let end = Location {
            group_id: segment.end.group,
            object_id: segment.end.object + 1,
        };
        let fetch = session
            .fetch(&camera, FULL_TRACK_NAME, segment.start.into(), end)
            .await
            .with_context(|| format!("FETCH {}/{FULL_TRACK_NAME}", segment.camera))?;
        let mut codestreams = Vec::new();
        while let Some(object) = fetch.next().await? {
            if object.status.is_none() {
                codestreams.push(object.payload);
            }
        }
        if codestreams.is_empty() {
            bail!("the FETCH of {} returned no frames", segment.camera);
        }
        fetched.push(SegmentFrames {
            segment: segment.clone(),
            codestreams,
        });
    }
    session.close().await;
    Ok(fetched)
}

/// Renders on a blocking thread, since the transcoder's input blocks while
/// its pipeline is full, and collects the H.264 events meanwhile.
async fn encode(
    segments: Vec<SegmentFrames>,
    sprites: Vec<Sprite>,
    mut progress: impl FnMut(u64, u64) + Send + 'static,
) -> Result<Vec<MediaEvent>> {
    let total = total_frames(&segments) as u64;
    let format = RawVideoFormat::new(OUTPUT_WIDTH, OUTPUT_HEIGHT)?;
    let rendition = Rendition {
        name: "highlight".to_owned(),
        width: OUTPUT_WIDTH,
        height: OUTPUT_HEIGHT,
        bitrate_kbps: BITRATE_KBPS,
    };
    let mut transcoder =
        task::spawn_blocking(move || Transcoder::from_raw(format, FRAMERATE, &[rendition]))
            .await??;
    let input = transcoder.input();
    let renderer = task::spawn_blocking(move || -> Result<u64> {
        let mut frames = 0_u64;
        render(&segments, &sprites, format, |picture| {
            let pts = Timestamp::from_micros(frames * FRAME_MICROS);
            input.push_raw(
                &picture.into_frame(pts),
                frames.is_multiple_of(KEYFRAME_INTERVAL_FRAMES),
            )?;
            frames += 1;
            if frames.is_multiple_of(FRAMERATE as u64) || frames == total {
                progress(frames, total);
            }
            Ok(())
        })?;
        input.finish()?;
        Ok(frames)
    });
    let mut events = Vec::new();
    while let Some(output) = transcoder.next().await {
        events.push(output?.event);
    }
    let frames = renderer.await??;
    tracing::info!(frames, "highlight encoded");
    Ok(events)
}

/// Plays the encoded clip once as the live broadcast `namespace`, from its
/// first subscriber on; `on_playing` is called when that subscriber comes.
pub(crate) async fn play(
    target: &MoqtTarget,
    namespace: Vec<String>,
    events: &[MediaEvent],
    on_playing: impl FnOnce(),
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
    let (configs, frames): (Vec<&MediaEvent>, Vec<&MediaEvent>) = events
        .iter()
        .partition(|event| !matches!(event, MediaEvent::Video(_)));
    for event in configs {
        writer.push(event.clone())?;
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
    on_playing();
    let origin = Instant::now();
    for event in frames {
        if let MediaEvent::Video(sample) = event {
            sleep_until(origin + Duration::from_micros(sample.pts.micros())).await;
        }
        writer.push(event.clone())?;
    }
    sleep(TAIL).await;
    Ok(())
}

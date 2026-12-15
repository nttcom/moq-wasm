mod arrival_clamp;
mod onvif;
mod rtsp_source;

use self::arrival_clamp::ArrivalClamp;
use crate::RelayArgs;
use anyhow::{Context, Result, anyhow, bail};
use broadcast::{Broadcast, BroadcastWriter, SourceTracks};
use clap::ArgGroup;
use mediapack::MediaEvent;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
};

const RTSP_EVENT_CAPACITY: usize = 64;
const RTSP_RETRY_MIN_DELAY: Duration = Duration::from_secs(1);
const RTSP_RETRY_MAX_DELAY: Duration = Duration::from_secs(30);

#[derive(clap::Args, Debug)]
#[command(group(
    ArgGroup::new("source")
        .args(["rtsp_url", "onvif_ip"])
        .required(true)
        .multiple(true)
))]
pub(crate) struct Args {
    #[command(flatten)]
    relay: RelayArgs,

    /// RTSP stream to publish as profile 1 in place of the ONVIF camera's profiles; put credentials in the URL
    #[arg(long, value_name = "URL")]
    rtsp_url: Option<String>,

    #[command(flatten)]
    onvif: onvif::OnvifArgs,

    /// Track namespace for publishing media (slash-separated)
    #[arg(long, default_value = "anon/onvif/client")]
    publish_namespace: String,

    /// Track name prefix for video streams
    #[arg(long, default_value = "video")]
    video_track: String,

    /// Track name prefix for audio streams
    #[arg(long, default_value = "audio")]
    audio_track: String,

    /// Dump the first keyframe AnnexB payload of profile 1 for ffprobe (default: /tmp/moqt-onvif-keyframe.h264)
    #[arg(
        long,
        value_name = "PATH",
        num_args = 0..=1,
        default_missing_value = "/tmp/moqt-onvif-keyframe.h264"
    )]
    dump_keyframe: Option<PathBuf>,
}

struct ProfileSource {
    tracks: SourceTracks,
    rtsp_url: String,
}

pub(crate) async fn run(args: Args) -> Result<()> {
    let target = args
        .relay
        .relay_target()
        .context("--moqt-url is required")?;
    let publish_namespace = parse_namespace(&args.publish_namespace);
    if publish_namespace.is_empty() {
        bail!("publish namespace is required");
    }
    let camera = args.onvif.target()?;
    let sources = match (&args.rtsp_url, &camera) {
        (Some(rtsp_url), _) => vec![ProfileSource {
            tracks: profile_tracks(&args, 1, "RTSP"),
            rtsp_url: rtsp_url.clone(),
        }],
        (None, Some(camera)) => camera_sources(&args, camera).await?,
        (None, None) => unreachable!("clap requires --rtsp-url or --onvif-ip"),
    };

    let relay = target.connect(None).await?;
    let session = &relay.session;
    let mut commands = match camera {
        Some(camera) => Some(onvif::follow_commands(session, &args.onvif, camera).await?),
        None => None,
    };
    let broadcast = Broadcast::new(session, publish_namespace);

    tokio::select! {
        result = publish_profiles(broadcast, sources, args.dump_keyframe) => result,
        result = commands_finished(&mut commands) => result,
    }
}

async fn commands_finished(commands: &mut Option<onvif::CommandSubscriber>) -> Result<()> {
    match commands {
        Some(commands) => commands.finished().await,
        None => std::future::pending().await,
    }
}

/// Starts every profile on the first SUBSCRIBE to the catalog or a profile
/// track; fails once the relay has ended every profile.
async fn publish_profiles(
    broadcast: Broadcast,
    sources: Vec<ProfileSource>,
    mut dump_keyframe: Option<PathBuf>,
) -> Result<()> {
    let track_names: Vec<String> = sources
        .iter()
        .flat_map(|source| {
            std::iter::once(source.tracks.video.clone()).chain(source.tracks.audio.clone())
        })
        .collect();
    broadcast.declare_tracks(&track_names).await?;
    tracing::info!(
        track_namespace = %broadcast.namespace().join("/"),
        "waiting for the first subscriber"
    );
    broadcast.wait_for_subscriber().await?;

    let mut profiles = JoinSet::new();
    for source in sources {
        profiles.spawn(publish_profile(
            broadcast.clone(),
            source,
            dump_keyframe.take(),
        ));
    }
    while let Some(result) = profiles.join_next().await {
        if let Err(err) = result.context("profile task").and_then(|ended| ended) {
            tracing::warn!(error = format!("{err:#}"), "profile ended");
        }
    }
    bail!("every profile has ended")
}

/// Publishes one profile for as long as the relay accepts it, reconnecting to
/// the camera whenever its RTSP stream ends.
async fn publish_profile(
    broadcast: Broadcast,
    source: ProfileSource,
    mut dump_keyframe: Option<PathBuf>,
) -> Result<()> {
    let mut retry_delay = RTSP_RETRY_MIN_DELAY;
    loop {
        tracing::info!(
            track_name = %source.tracks.video,
            url = %redact_rtsp_url(&source.rtsp_url),
            "starting RTSP"
        );
        let started = Instant::now();
        match play_rtsp(&broadcast, &source, &mut dump_keyframe).await? {
            Ok(()) => tracing::warn!(track_name = %source.tracks.video, "RTSP ended"),
            Err(err) => tracing::warn!(
                track_name = %source.tracks.video,
                error = format!("{err:#}"),
                "RTSP failed"
            ),
        }
        if started.elapsed() >= RTSP_RETRY_MAX_DELAY {
            retry_delay = RTSP_RETRY_MIN_DELAY;
        }
        tracing::info!(
            track_name = %source.tracks.video,
            retry_delay_ms = retry_delay.as_millis() as u64,
            "reconnecting RTSP"
        );
        tokio::time::sleep(retry_delay).await;
        retry_delay = (retry_delay * 2).min(RTSP_RETRY_MAX_DELAY);
    }
}

/// Plays one RTSP session into a fresh writer, so a reconnected stream gets a
/// new capture origin for its restarted timestamps. The outer error is the
/// relay's and ends the profile; the inner one is the camera's and triggers a
/// reconnect.
async fn play_rtsp(
    broadcast: &Broadcast,
    source: &ProfileSource,
    dump_keyframe: &mut Option<PathBuf>,
) -> Result<Result<()>> {
    let (event_sender, mut event_receiver) = mpsc::channel(RTSP_EVENT_CAPACITY);
    let (rtsp_result_sender, rtsp_result) = oneshot::channel();
    let rtsp_url = source.rtsp_url.clone();
    // A thread rather than spawn_blocking, which the runtime would wait for on
    // exit while GStreamer still plays.
    std::thread::spawn(move || {
        let _ = rtsp_result_sender.send(rtsp_source::run(&rtsp_url, event_sender));
    });
    let mut writer = BroadcastWriter::run(broadcast.clone(), source.tracks.clone());
    let mut clamp = ArrivalClamp::default();
    while let Some(mut event) = event_receiver.recv().await {
        clamp.apply(&mut event, wall_clock_micros());
        if let (Some(path), MediaEvent::Video(sample)) = (&*dump_keyframe, &event)
            && sample.is_keyframe
        {
            std::fs::write(path, &sample.data)
                .with_context(|| format!("write keyframe payload to {}", path.display()))?;
            tracing::info!(
                file_path = %path.display(),
                "RTSP keyframe payload dumped for ffprobe"
            );
            *dump_keyframe = None;
        }
        writer.push(event)?;
    }
    Ok(rtsp_result
        .await
        .unwrap_or_else(|_| Err(anyhow!("RTSP thread exited"))))
}

fn wall_clock_micros() -> i64 {
    moqt::executor::system_time().as_micros() as i64
}

fn profile_tracks(args: &Args, profile_index: usize, label: &str) -> SourceTracks {
    SourceTracks {
        video: format!("{}/profile_{profile_index}", args.video_track),
        video_label: label.to_string(),
        audio: Some(format!("{}/profile_{profile_index}", args.audio_track)),
        audio_label: format!("{label} audio"),
        ..SourceTracks::default()
    }
}

async fn camera_sources(args: &Args, camera: &onvif::Target) -> Result<Vec<ProfileSource>> {
    let profiles = onvif::fetch_profiles(camera).await?;
    Ok(profiles
        .into_iter()
        .enumerate()
        .map(|(index, profile)| {
            let tracks = profile_tracks(args, index + 1, &profile.label);
            tracing::info!(
                profile_token = %profile.token,
                profile_name = %profile.label,
                video_track_name = %tracks.video,
                audio_track_name = tracks.audio.as_deref().unwrap_or_default(),
                url = %redact_rtsp_url(&profile.rtsp_url),
                "MoQ media tracks mapped"
            );
            ProfileSource {
                tracks,
                rtsp_url: profile.rtsp_url,
            }
        })
        .collect())
}

fn redact_rtsp_url(uri: &str) -> String {
    for prefix in ["rtsp://", "rtsps://"] {
        if let Some(rest) = uri.strip_prefix(prefix) {
            let Some((creds, host)) = rest.split_once('@') else {
                return uri.to_string();
            };
            let Some((user, _)) = creds.split_once(':') else {
                return uri.to_string();
            };
            return format!("{prefix}{user}:***@{host}");
        }
    }
    uri.to_string()
}

fn parse_namespace(value: &str) -> Vec<String> {
    value
        .split('/')
        .filter(|part| !part.trim().is_empty())
        .map(|part| part.trim().to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TEST_TIMEOUT, TestRelay};
    use moqt::{TrackName, TrackNamespace, subscribe::SubscribeOption};

    #[tokio::test]
    async fn a_subscribe_for_a_declared_profile_track_wakes_the_waiting_broadcast() {
        // Arrange
        let relay = TestRelay::spawn("declared-profile");
        let session = relay.target().connect(None).await.unwrap();
        let broadcast = Broadcast::new(&session.session, vec!["cam".to_string()]);
        broadcast
            .declare_tracks(&["video/profile_1".to_string()])
            .await
            .unwrap();
        let relay_session = relay.session.await.unwrap();

        // Act
        let subscribe = tokio::spawn(async move {
            relay_session
                .subscriber()
                .subscribe(
                    TrackNamespace::from(["cam"]),
                    TrackName::from("video/profile_1"),
                    SubscribeOption::default(),
                )
                .await
                .is_ok()
        });
        let waited = tokio::time::timeout(TEST_TIMEOUT, broadcast.wait_for_subscriber()).await;

        // Assert
        assert!(waited.is_ok_and(|waited| waited.is_ok()));
        assert!(subscribe.await.unwrap());
    }
}

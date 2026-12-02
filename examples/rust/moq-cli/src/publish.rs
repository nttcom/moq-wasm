use std::{
    convert::Infallible,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow};
use moq_wasm::{
    Session,
    media::{self, AnnexBSplitter, MediaSource, MediaSourceOptions, TrackKind},
};
use tokio::{io::AsyncReadExt, time::Instant};
use tracing::{info, warn};

use crate::cli::{Codec, PublishArgs};
use crate::track::Namespace;
use crate::transport::{connect_relay, run_until_closed};

const READ_BUFFER_BYTES: usize = 64 * 1024;
/// The session's reconnect limit. Past it the publisher exits, so that its
/// supervisor restarts it on a new session that publishes the video again.
const UNSUBSCRIBED_LIMIT: Duration = Duration::from_secs(60);

pub async fn run(args: PublishArgs) -> Result<()> {
    let session = connect_relay(&args.relay).await?;
    run_until_closed(
        &session,
        publish_stdin(&session, &args.namespace, args.codec),
    )
    .await
}

/// Publishes stdin as the `video` track of an MSF broadcast in `namespace`.
async fn publish_stdin(session: &Session, namespace: &Namespace, codec: Codec) -> Result<()> {
    let broadcast = media::create_broadcast(session, &namespace.0)
        .announce()
        .await
        .context("failed to publish the namespace")?;
    info!(track_namespace = %namespace.0.join("/"), "broadcast started");
    // The stream has keyframes only where the encoder put them, so its
    // tracks are sent and cached at the relay even while nobody subscribes.
    let source = broadcast.add_media_source(MediaSourceOptions {
        on_demand: false,
        ..MediaSourceOptions::new("Video")
    });
    // The catalog lists an `audio` placeholder next to `video` until an audio
    // configuration arrives; this publisher sends video only.
    source
        .remove_track(TrackKind::Audio)
        .await
        .context("failed to remove the audio track")?;
    let codec = codec.codec_family();
    source.configure_video(codec)?;
    let mut splitter = AnnexBSplitter::new(codec)?;
    let mut video_started = false;
    // Wall clock at the start plus monotonic elapsed time: a Unix time that cannot run backwards.
    let started = Instant::now();
    let started_unix_micros = SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros() as u64;
    let mut stamps = ArrivalStamps::default();

    let mut reader = tokio::io::stdin();
    let mut read_buf = vec![0u8; READ_BUFFER_BYTES];
    // Keeps the listener registered while the loop body pushes frames: tokio
    // drops a SIGINT that arrives while none is registered.
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let unsubscribed = fail_once_unsubscribed_for(&source, namespace, UNSUBSCRIBED_LIMIT);
    tokio::pin!(unsubscribed);

    loop {
        let read = tokio::select! {
            result = reader.read(&mut read_buf) => result?,
            _ = &mut ctrl_c => {
                info!("received ctrl-c, shutting down");
                break;
            }
            Err(error) = &mut unsubscribed, if video_started => return Err(error),
        };
        let access_units = if read == 0 {
            splitter.finish()
        } else {
            splitter.push(&read_buf[..read])
        }
        .context("failed to read the input; check --codec")?;
        let now = started_unix_micros + started.elapsed().as_micros() as u64;
        let timestamps = stamps.of_read(now, access_units.len());
        for (access_unit, timestamp) in access_units.into_iter().zip(timestamps) {
            source.push_video(access_unit, timestamp)?;
            if !video_started {
                info!("video started");
                video_started = true;
            }
        }
        if read == 0 {
            info!("input ended");
            break;
        }
    }
    broadcast.close().await
}

/// Fails once the relay has held no subscription to the video for `limit`:
/// the frames pushed meanwhile reach nobody.
async fn fail_once_unsubscribed_for(
    source: &MediaSource,
    namespace: &Namespace,
    limit: Duration,
) -> Result<Infallible> {
    let track_namespace = namespace.0.join("/");
    loop {
        tokio::time::timeout(limit, source.subscribed(TrackKind::Video))
            .await
            .map_err(|_| {
                anyhow!("the relay held no subscription to {track_namespace}/video for {limit:?}")
            })??;
        info!(%track_namespace, track_name = "video", "relay holds a subscription to the track");
        source.unsubscribed(TrackKind::Video).await?;
        warn!(%track_namespace, track_name = "video", "relay holds no subscription to the track");
    }
}

/// The stream has no timestamps, so an access unit takes the time its first bytes arrived (LOC
/// Timestamp, draft-ietf-moq-loc-04 §2.3.1: Unix time in µs). It does not mark where an access
/// unit ends either: one completes only in the read that brings the next one's first bytes, a
/// whole frame interval later.
#[derive(Default)]
struct ArrivalStamps {
    /// When the access unit still being read began.
    began: Option<u64>,
    last: Option<u64>,
}

impl ArrivalStamps {
    /// The timestamps of the `completed` access units that the read at `now` completed, each at
    /// least 1 µs after the one before.
    fn of_read(&mut self, now: u64, completed: usize) -> Vec<u64> {
        let began = self.began.unwrap_or(now);
        let stamps = (0..completed)
            .map(|index| {
                let arrived = if index == 0 { began } else { now };
                let micros = self.last.map_or(arrived, |last| arrived.max(last + 1));
                self.last = Some(micros);
                micros
            })
            .collect();
        self.began = Some(if completed > 0 { now } else { began });
        stamps
    }
}

#[cfg(test)]
mod tests {
    use moq_wasm::{CertificateVerification, ConnectOptions};
    use moqt::{
        Endpoint, NATIVE, SessionEvent, Version,
        server::{CertificateFiles, ServerConfig, write_self_signed_cert},
        subscribe::FilterType,
    };

    use super::*;

    const LIMIT: Duration = Duration::from_millis(300);

    /// Connects to a relay that takes the namespace and, when
    /// `takes_publishes`, every PUBLISH; otherwise it leaves each PUBLISH
    /// unanswered.
    async fn connect_to_fake_relay(name: &str, takes_publishes: bool) -> Session {
        let dir = std::env::temp_dir().join(format!("moq-cli-{name}-{}", std::process::id()));
        let CertificateFiles {
            cert_path,
            key_path,
        } = write_self_signed_cert(&dir, &["localhost", "127.0.0.1"]).unwrap();
        let endpoint = Endpoint::<NATIVE>::create_server(&ServerConfig {
            port: 0,
            cert_path,
            key_path,
            keep_alive_interval_sec: 5,
            versions: vec![Version::Draft14],
        })
        .unwrap();
        let url = format!("moqt://127.0.0.1:{}", endpoint.local_port().unwrap());
        tokio::spawn(async move {
            let handshake = endpoint.accept().await.unwrap().await.unwrap();
            let session = handshake.accept(&tracing::Span::current()).await.unwrap();
            let mut unanswered = Vec::new();
            while let Ok(event) = session.receive_event().await {
                match event {
                    SessionEvent::PublishNamespace(handler) => handler.ok().await.unwrap(),
                    SessionEvent::Publish(handler) if takes_publishes => {
                        handler.accept_data_receiver().await;
                        handler
                            .ok(0, FilterType::LargestObject, handler.forward)
                            .await
                            .unwrap();
                    }
                    SessionEvent::Publish(handler) => unanswered.push(handler),
                    _ => {}
                }
            }
        });
        let options = ConnectOptions {
            certificate_verification: CertificateVerification::Disabled,
            ..ConnectOptions::default()
        };
        moq_wasm::connect(&url, options).await.unwrap()
    }

    /// Runs the check on a video whose first keyframe was pushed to `session`.
    async fn check_pushed_video(session: &Session) -> Option<Result<Infallible>> {
        let namespace: Namespace = "anon/cam".parse().unwrap();
        let broadcast = media::create_broadcast(session, &namespace.0)
            .announce()
            .await
            .unwrap();
        let source = broadcast.add_media_source(MediaSourceOptions {
            on_demand: false,
            ..MediaSourceOptions::new("Video")
        });
        source.configure_video("vp8").unwrap();
        let vp8_keyframe: &[u8] = &[0x00, 0x00, 0x00, 0x9d, 0x01, 0x2a, 64, 0, 48, 0];
        source.push_video(vp8_keyframe.to_vec(), 0).unwrap();
        let checked = fail_once_unsubscribed_for(&source, &namespace, LIMIT);
        tokio::time::timeout(LIMIT * 4, checked).await.ok()
    }

    #[tokio::test]
    async fn a_video_the_relay_never_takes_fails_the_publisher_after_the_limit() {
        // Arrange
        let session = connect_to_fake_relay("unanswered", false).await;

        // Act
        let checked = check_pushed_video(&session).await;

        // Assert
        let error = checked.expect("the check must end").unwrap_err();
        assert!(
            error.to_string().contains("held no subscription"),
            "got {error:#}"
        );
    }

    #[tokio::test]
    async fn a_video_the_relay_takes_keeps_the_publisher_running() {
        // Arrange
        let session = connect_to_fake_relay("taken", true).await;

        // Act
        let checked = check_pushed_video(&session).await;

        // Assert
        assert!(checked.is_none());
    }

    #[test]
    fn an_access_unit_is_stamped_with_the_read_its_first_bytes_arrived_in() {
        // Arrange: a frame a second, each completed by the read that brings the next one
        let mut stamps = ArrivalStamps::default();

        // Act
        let first_read = stamps.of_read(1_000_000, 0);
        let second_read = stamps.of_read(2_000_000, 1);
        let third_read = stamps.of_read(3_000_000, 1);

        // Assert
        assert_eq!(first_read, Vec::<u64>::new());
        assert_eq!(second_read, vec![1_000_000]);
        assert_eq!(third_read, vec![2_000_000]);
    }

    #[test]
    fn access_units_completed_by_one_read_are_stamped_a_microsecond_apart() {
        // Arrange
        let mut stamps = ArrivalStamps::default();
        stamps.of_read(1_000_000, 0);

        // Act: the first began in the read before, the other two in this one
        let timestamps = stamps.of_read(2_000_000, 3);

        // Assert
        assert_eq!(timestamps, vec![1_000_000, 2_000_000, 2_000_001]);
    }

    #[test]
    fn a_read_that_completes_nothing_leaves_the_beginning_where_it_was() {
        // Arrange: a keyframe that takes three reads
        let mut stamps = ArrivalStamps::default();
        stamps.of_read(1_000_000, 0);
        stamps.of_read(1_010_000, 0);

        // Act
        let timestamps = stamps.of_read(2_000_000, 1);

        // Assert
        assert_eq!(timestamps, vec![1_000_000]);
    }
}

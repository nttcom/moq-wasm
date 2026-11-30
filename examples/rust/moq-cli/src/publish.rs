use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use moq_wasm::{
    Session,
    media::{self, AnnexBSplitter, MediaSourceOptions, TrackKind},
};
use tokio::{io::AsyncReadExt, time::Instant};
use tracing::info;

use crate::cli::{Codec, PublishArgs};
use crate::track::Namespace;
use crate::transport::{connect_relay, run_until_closed};

const READ_BUFFER_BYTES: usize = 64 * 1024;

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

    loop {
        let read = tokio::select! {
            result = reader.read(&mut read_buf) => result?,
            _ = &mut ctrl_c => {
                info!("received ctrl-c, shutting down");
                break;
            }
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
    use super::*;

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

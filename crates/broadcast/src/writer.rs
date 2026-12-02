use std::future::Future;

use anyhow::Result;
use mediapack::{AudioSample, MediaEvent, VideoSample};
use moqt::executor::{self, JoinHandle};

use crate::{
    broadcast::{Broadcast, SourceTracks},
    publish_queue::{PublishQueue, PushOutcome, QueueConsumer, Queued},
    track_publisher::{SharedTiming, TrackPublisher},
};

pub struct BroadcastWriter {
    broadcast: Broadcast,
    source_tracks: SourceTracks,
    timing: SharedTiming,
    queue: PublishQueue,
    _publish_task: JoinHandle,
}

impl BroadcastWriter {
    pub fn run(broadcast: Broadcast, source_tracks: SourceTracks) -> Self {
        let tracks = TrackPublisher::new(broadcast.clone(), source_tracks.clone());
        let timing = tracks.shared_timing();
        let (queue, consumer) =
            PublishQueue::open(broadcast.clone(), source_tracks.keyframe_requests.clone());
        Self {
            broadcast,
            source_tracks,
            timing,
            queue,
            _publish_task: executor::spawn(
                "broadcast-publish",
                publish_queued_events(consumer, tracks),
            ),
        }
    }

    /// Queues `event` for the publish task without waiting for the relay,
    /// or drops it as `PushOutcome::Dropped` says. Fails once the publish
    /// task stopped, and when codec configurations fill even the slots kept
    /// free for them.
    pub fn push(&mut self, event: MediaEvent) -> Result<PushOutcome> {
        // Take the capture origin here: the publish task reaches the first sample
        // only after connecting to the relay, which would stamp every sample into
        // the future.
        if let MediaEvent::Video(VideoSample { pts, .. })
        | MediaEvent::Audio(AudioSample { pts, .. }) = &event
        {
            self.timing.capture_origin(*pts);
        }
        // Number a keyframe's group here: the publish task reaches the sample
        // only after the relay takes those queued before, and a `FollowSource`
        // rendition looks the id up meanwhile.
        if let MediaEvent::Video(VideoSample {
            pts,
            is_keyframe: true,
            ..
        }) = &event
        {
            self.timing.alignment.keyframe(pts.micros());
        }
        self.queue.push(event)
    }

    /// `Broadcast::remove_track`, taken after the media pushed before it. The
    /// future does not borrow the writer, so media can be pushed meanwhile.
    pub fn remove_track(&self, track_name: &str) -> impl Future<Output = Result<()>> + use<> {
        self.queue.remove_track(track_name.to_string())
    }

    /// `remove_track`, or `Broadcast::remove_track` at once when the publish
    /// task has stopped, as after the relay refused a write.
    pub(crate) fn end_track(&self, track_name: &str) -> impl Future<Output = Result<()>> + use<> {
        remove_track_after(
            self.queue.queue_removal(track_name.to_string()),
            self.broadcast.clone(),
            track_name.to_string(),
        )
    }

    pub fn source_tracks(&self) -> &SourceTracks {
        &self.source_tracks
    }

    pub fn broadcast(&self) -> &Broadcast {
        &self.broadcast
    }

    pub(crate) fn shared_timing(&self) -> SharedTiming {
        self.timing.clone()
    }
}

/// Awaits `removal`, sent to the task that writes the track, or removes the
/// track from `broadcast` at once when that task has stopped and so never
/// takes it.
pub(crate) async fn remove_track_after(
    removal: impl Future<Output = Option<Result<()>>>,
    broadcast: Broadcast,
    track_name: String,
) -> Result<()> {
    match removal.await {
        Some(removed) => removed,
        None => broadcast.remove_track(&track_name).await,
    }
}

async fn publish_queued_events(mut consumer: QueueConsumer, mut tracks: TrackPublisher) {
    while let Some(queued) = consumer.event_receiver.recv().await {
        match queued {
            Queued::Event(event) => {
                if let Err(err) = tracks.push(&event).await {
                    // The oneshot hands the cause to one later push; the pushes after it get a bare
                    // "media publishing stopped", so log the cause here. The media of a
                    // closed broadcast is dropped as `Broadcast::close` says.
                    if !tracks.broadcast().is_closed().await {
                        tracing::error!(error = %format!("{err:#}"), "media publishing stopped");
                    }
                    let _ = consumer.failure_sender.send(err);
                    return;
                }
            }
            Queued::RemoveTrack {
                track_name,
                done_sender,
            } => {
                let _ = done_sender.send(tracks.remove_track(&track_name).await);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use mediapack::Timestamp;

    use super::*;
    use crate::test_support::{FakeRelay, keyframe_at, unwatched_broadcast, vp8_config};

    fn wall_clock_micros() -> u64 {
        executor::system_time().as_micros() as u64
    }

    #[tokio::test]
    async fn the_capture_origin_is_taken_when_the_first_sample_is_pushed() {
        // Arrange
        let broadcast = unwatched_broadcast("capture-origin", &["ns"]).await;
        let mut writer = BroadcastWriter::run(broadcast, SourceTracks::default());
        let pts = Timestamp::from_micros(1_500_000);

        // Act: without an await the publish task never runs, as while the relay holds it back
        let before = wall_clock_micros();
        writer.push(keyframe_at(pts.micros())).unwrap();
        let after = wall_clock_micros();
        let captured = writer
            .shared_timing()
            .seeded_capture_origin()
            .map(|origin| origin.saturating_add(pts));

        // Assert
        let captured = captured
            .expect("the push seeds the capture origin")
            .micros();
        assert!(
            (before..=after).contains(&captured),
            "{before} <= {captured} <= {after}"
        );
    }

    #[tokio::test]
    async fn push_reports_the_relay_failure_once_the_publish_task_has_stopped() {
        // Arrange: the relay has closed the session
        let mut relay = FakeRelay::spawn("writer-relay-gone");
        let broadcast = relay.broadcast(&["ns"]).await;
        relay.session().await.close().await;
        let ended = tokio::time::timeout(Duration::from_secs(5), broadcast.wait_for_subscriber())
            .await
            .expect("the broadcast sees the session end");
        assert!(ended.is_err());
        let mut writer = BroadcastWriter::run(broadcast, SourceTracks::default());

        // Act
        let queued = writer.push(MediaEvent::VideoConfig(vp8_config()));
        let err = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::task::yield_now().await;
                if let Err(err) = writer.push(keyframe_at(0)) {
                    return err;
                }
            }
        })
        .await
        .expect("the publish task stops on the failed catalog update");

        // Assert
        assert!(queued.is_ok());
        assert!(
            format!("{err:#}").contains("MoQ publisher disconnected"),
            "{err:#}"
        );
    }
}

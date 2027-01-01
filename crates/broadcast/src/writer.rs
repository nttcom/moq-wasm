use std::future::Future;

use anyhow::Result;
use mediapack::{AudioSample, MediaEvent, Timestamp, VideoSample};
use moqt::executor::{self, JoinHandle};
use tokio::sync::mpsc;

use crate::{
    broadcast::{Broadcast, SourceTracks},
    publish_queue::{PublishQueue, PushOutcome, QueueConsumer, Queued},
    track_publisher::{SharedTiming, TrackPublisher, wall_clock},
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
        self.push_arrived(event, wall_clock())
    }

    /// `push` for an event that reached the caller at `arrived_at` (Unix time) and
    /// waited before this call: the first sample fixes the capture origin there.
    pub fn push_arrived(
        &mut self,
        event: MediaEvent,
        arrived_at: Timestamp,
    ) -> Result<PushOutcome> {
        if let MediaEvent::Video(VideoSample { pts, .. })
        | MediaEvent::Audio(AudioSample { pts, .. }) = &event
        {
            self.timing.capture_origin(*pts, arrived_at);
        }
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

    /// Queues the end of the open audio-only group after the media pushed
    /// before it; the next audio sample opens a new group. Returns whether
    /// the end was queued.
    pub fn end_audio_group(&mut self) -> Result<bool> {
        self.queue.end_audio_group()
    }

    pub(crate) fn removal_sender(&self) -> mpsc::WeakSender<Queued> {
        self.queue.removal_sender()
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
        if let Err(err) = match queued {
            Queued::Event(event, _permit) => tracks.push(&event).await,
            Queued::EndAudioGroup => tracks.end_audio_group().await,
            Queued::RemoveTrack {
                track_name,
                done_sender,
            } => {
                let _ = done_sender.send(tracks.remove_track(&track_name).await);
                Ok(())
            }
        } {
            if !tracks.broadcast().is_closed() {
                tracing::error!(error = %format!("{err:#}"), "media publishing stopped");
            }
            let _ = consumer.failure_sender.send(err);
            return;
        }
    }
    if let Err(err) = tracks.finish_cmaf_video().await
        && !tracks.broadcast().is_closed()
    {
        tracing::warn!(
            error = %format!("{err:#}"),
            track_namespace = %tracks.broadcast().namespace().join("/"),
            "last CMAF video frame not sent"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytes::Bytes;
    use mediapack::{AudioConfig, Timestamp};
    use moqt::publish::{GroupBoundary, OutgoingObject};

    use super::*;
    use crate::test_support::{
        FakeRelay, TEST_TIMEOUT, capture_logs, cmaf_video_frames, keyframe_at, unwatched_broadcast,
        video_sample, vp8_config,
    };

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
    async fn a_sample_that_waited_is_captured_when_it_arrived() {
        // Arrange
        let broadcast = unwatched_broadcast("capture-origin-arrived", &["ns"]).await;
        let mut writer = BroadcastWriter::run(broadcast, SourceTracks::default());
        let pts = Timestamp::from_micros(1_500_000);
        let arrived_at = Timestamp::from_micros(1_700_000_000_000_000);

        // Act: without an await the publish task never runs, as while the relay holds it back
        writer
            .push_arrived(keyframe_at(pts.micros()), arrived_at)
            .unwrap();
        let captured = writer
            .shared_timing()
            .seeded_capture_origin()
            .map(|origin| origin.saturating_add(pts));

        // Assert
        assert_eq!(captured, Some(arrived_at));
    }

    async fn push_until_stopped(writer: &mut BroadcastWriter) -> anyhow::Error {
        tokio::time::timeout(TEST_TIMEOUT, async {
            loop {
                tokio::task::yield_now().await;
                if let Err(err) = writer.push(keyframe_at(0)) {
                    return err;
                }
            }
        })
        .await
        .expect("the publish task stops")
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
        let err = push_until_stopped(&mut writer).await;

        // Assert
        assert!(queued.is_ok());
        assert!(
            format!("{err:#}").contains("MoQ publisher disconnected"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn a_source_publishes_again_after_it_lost_the_relay() {
        // Arrange: the relay restarts, and takes no connection yet
        let mut relay = FakeRelay::spawn("writer-relay-lost");
        let (mut restarted, dialed, accept) =
            FakeRelay::spawn_holding_accept("writer-relay-restarted");
        let broadcast = relay.broadcast(&["live"]).await;
        let mut writer = BroadcastWriter::run(broadcast.clone(), SourceTracks::default());
        writer.push(MediaEvent::VideoConfig(vp8_config())).unwrap();
        relay.newest_catalog().await;
        let probe = || OutgoingObject::plain(GroupBoundary::Next, Bytes::from_static(b"probe"));
        broadcast.send_object("probe", probe()).await.unwrap();
        let _probe_subscription = relay.subscribe("live", "probe").await;
        let session = relay.session().await;
        session.go_away(restarted.url.clone()).await.unwrap();
        tokio::time::timeout(TEST_TIMEOUT, dialed)
            .await
            .expect("the publisher dials the restarted relay")
            .unwrap();
        session.close().await;

        // Act: media is published while no relay takes it
        tokio::time::timeout(TEST_TIMEOUT, async {
            while broadcast
                .send_object("probe", probe())
                .await
                .is_ok_and(|sent| sent)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the publisher sees the relay gone");
        writer.push(keyframe_at(40_000)).unwrap();
        // Queued after the keyframe, so this returns once that was published.
        writer.remove_track("absent").await.unwrap();
        accept.send(()).unwrap();
        let subscription = restarted.subscribe("live", "video_cmaf").await;
        writer.push(keyframe_at(80_000)).unwrap();
        writer.push(keyframe_at(120_000)).unwrap();

        // Assert
        restarted.first_object(&subscription).await;
    }

    #[tokio::test]
    async fn the_cmaf_video_carries_the_last_frame_once_the_writer_is_dropped() {
        // Arrange
        let mut relay = FakeRelay::spawn("writer-cmaf-last-frame");
        let broadcast = relay.broadcast(&["live"]).await;
        let mut writer = BroadcastWriter::run(broadcast.clone(), SourceTracks::default());
        writer.push(MediaEvent::VideoConfig(vp8_config())).unwrap();
        relay.newest_catalog().await;
        let subscription = relay.subscribe("live", "video_cmaf").await;
        writer.push(keyframe_at(40_000)).unwrap();
        writer
            .push(MediaEvent::Video(video_sample(80_000, false)))
            .unwrap();
        let timing = writer.shared_timing();

        // Act
        drop(writer);

        // Assert
        let fragments = relay.subscribed_objects(&subscription, 2).await;
        let group = timing.alignment.aligned(40_000).unwrap();
        let origin = timing.seeded_capture_origin().unwrap();
        assert_eq!(
            cmaf_video_frames(fragments, origin),
            [(group, 40), (group, 80)]
        );
    }

    #[tokio::test]
    async fn a_publish_failure_on_an_open_broadcast_is_logged_as_an_error() {
        // Arrange: a source without an audio track cannot publish audio
        let broadcast = unwatched_broadcast("writer-failure-log", &["ns"]).await;
        let source_tracks = SourceTracks {
            audio: None,
            ..SourceTracks::default()
        };
        let mut writer = BroadcastWriter::run(broadcast, source_tracks);
        let (logs, _guard) = capture_logs(tracing::Level::ERROR);

        // Act
        writer
            .push(MediaEvent::AudioConfig(AudioConfig::Opus {
                sample_rate: 48_000,
                channels: 1,
            }))
            .unwrap();
        push_until_stopped(&mut writer).await;

        // Assert
        let text = logs.text();
        assert!(text.contains("media publishing stopped"), "{text}");
        assert!(text.contains("the source has no audio track"), "{text}");
    }
}

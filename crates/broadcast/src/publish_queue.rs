use std::{future::Future, sync::Arc};

use anyhow::{Result, anyhow, bail};
use mediapack::MediaEvent;
use tokio::sync::{
    Notify, OwnedSemaphorePermit, Semaphore,
    mpsc::{self, error::TrySendError},
    oneshot,
};

use crate::broadcast::Broadcast;

const SAMPLES_PER_SECOND: usize = 77;
const CAPACITY: usize = 30 * SAMPLES_PER_SECOND;
const CONFIG_HEADROOM: usize = 8;
/// The sample bytes that may wait in the queue. The slots alone would hold
/// gigabytes of large keyframes.
const BYTE_CAPACITY: usize = 64 * 1024 * 1024;
const DROP_LOG_INTERVAL: u64 = 500;
const BACKLOG_WARN_DEPTH: usize = 3 * SAMPLES_PER_SECOND;
const BACKLOG_CLEARED_DEPTH: usize = BACKLOG_WARN_DEPTH / 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PushOutcome {
    Queued,
    /// Dropped because the queue was full (of samples or of their bytes) while
    /// the relay did not keep up, or, for a video frame, because it comes
    /// before the next keyframe that fits after such a drop, so that no
    /// subscriber gets a group it cannot decode.
    /// `SourceTracks::keyframe_requests`, when set, is notified when the
    /// dropping starts and for every dropped keyframe.
    Dropped,
    /// The frame holds no picture, as an H.264 or H.265 access unit without
    /// a slice, so nothing was published; its parameter sets go with the
    /// next keyframe.
    NoPicture,
}

pub(crate) struct PublishQueue {
    broadcast: Broadcast,
    keyframe_requests: Option<Arc<Notify>>,
    event_sender: mpsc::Sender<Queued>,
    free_bytes: Arc<Semaphore>,
    failure_receiver: oneshot::Receiver<anyhow::Error>,
    failure_cause: Option<String>,
    awaiting_keyframe: bool,
    backlog_reported: bool,
    dropped: DroppedSamples,
}

pub(crate) enum Queued {
    /// The permit holds a sample's share of `BYTE_CAPACITY` until the consumer
    /// drops it, after writing the event.
    Event(MediaEvent, Option<OwnedSemaphorePermit>),
    EndAudioGroup,
    RemoveTrack {
        track_name: String,
        done_sender: oneshot::Sender<Result<()>>,
    },
}

pub(crate) struct QueueConsumer {
    pub(crate) event_receiver: mpsc::Receiver<Queued>,
    pub(crate) failure_sender: oneshot::Sender<anyhow::Error>,
}

#[derive(Default)]
struct DroppedSamples {
    video: u64,
    audio: u64,
}

impl DroppedSamples {
    fn total(&self) -> u64 {
        self.video + self.audio
    }
}

impl PublishQueue {
    pub(crate) fn open(
        broadcast: Broadcast,
        keyframe_requests: Option<Arc<Notify>>,
    ) -> (Self, QueueConsumer) {
        let (event_sender, event_receiver) = mpsc::channel(CAPACITY);
        let (failure_sender, failure_receiver) = oneshot::channel();
        (
            Self {
                broadcast,
                keyframe_requests,
                event_sender,
                free_bytes: Arc::new(Semaphore::new(BYTE_CAPACITY)),
                failure_receiver,
                failure_cause: None,
                awaiting_keyframe: false,
                backlog_reported: false,
                dropped: DroppedSamples::default(),
            },
            QueueConsumer {
                event_receiver,
                failure_sender,
            },
        )
    }

    pub(crate) fn push(&mut self, event: MediaEvent) -> Result<PushOutcome> {
        if self.event_sender.is_closed() {
            return Err(self.failure());
        }
        self.report_backlog();
        let has_slot = self.event_sender.capacity() > CONFIG_HEADROOM;
        let sample_bytes = match &event {
            MediaEvent::Video(sample) => Some(sample.data.len()),
            MediaEvent::Audio(sample) => Some(sample.data.len()),
            _ => None,
        };
        let permit = sample_bytes.filter(|_| has_slot).and_then(|bytes| {
            let bytes = u32::try_from(bytes).ok()?;
            self.free_bytes.clone().try_acquire_many_owned(bytes).ok()
        });
        let has_room = permit.is_some();
        match &event {
            MediaEvent::Video(sample)
                if !has_room || (self.awaiting_keyframe && !sample.is_keyframe) =>
            {
                self.dropped.video += 1;
                self.record_drop(sample.is_keyframe);
                return Ok(PushOutcome::Dropped);
            }
            MediaEvent::Audio(_) if !has_room => {
                self.dropped.audio += 1;
                self.record_drop(false);
                return Ok(PushOutcome::Dropped);
            }
            MediaEvent::Streams(_) if !has_slot => return Ok(PushOutcome::Dropped),
            _ => {}
        }
        let resumes_video = self.awaiting_keyframe && matches!(&event, MediaEvent::Video(_));
        match self.event_sender.try_send(Queued::Event(event, permit)) {
            Ok(()) => {
                if resumes_video {
                    self.resume();
                }
                Ok(PushOutcome::Queued)
            }
            Err(TrySendError::Full(_)) => {
                bail!("publish queue full: the relay is not keeping up")
            }
            Err(TrySendError::Closed(_)) => Err(self.failure()),
        }
    }

    pub(crate) fn end_audio_group(&mut self) -> Result<bool> {
        if self.event_sender.is_closed() {
            return Err(self.failure());
        }
        if self.event_sender.capacity() <= CONFIG_HEADROOM {
            return Ok(false);
        }
        match self.event_sender.try_send(Queued::EndAudioGroup) {
            Ok(()) => Ok(true),
            Err(TrySendError::Full(_)) => Ok(false),
            Err(TrySendError::Closed(_)) => Err(self.failure()),
        }
    }

    pub(crate) fn remove_track(
        &self,
        track_name: String,
    ) -> impl Future<Output = Result<()>> + use<> {
        let removal = queue_removal(Some(self.event_sender.clone()), track_name);
        async move {
            removal
                .await
                .ok_or_else(|| anyhow!("media publishing stopped"))?
        }
    }

    pub(crate) fn removal_sender(&self) -> mpsc::WeakSender<Queued> {
        self.event_sender.downgrade()
    }

    fn report_backlog(&mut self) {
        let queued = CAPACITY - self.event_sender.capacity();
        if !self.backlog_reported && queued >= BACKLOG_WARN_DEPTH {
            self.backlog_reported = true;
            tracing::warn!(
                queued,
                capacity = CAPACITY,
                transport = ?self.broadcast.transport_stats(),
                "publish queue backlog: the relay is not keeping up, media is delivered late"
            );
        } else if self.backlog_reported && queued <= BACKLOG_CLEARED_DEPTH {
            self.backlog_reported = false;
            tracing::info!(queued, "publish queue backlog drained");
        }
    }

    fn record_drop(&mut self, dropped_keyframe: bool) {
        if (!self.awaiting_keyframe || dropped_keyframe)
            && let Some(requested) = &self.keyframe_requests
        {
            requested.notify_one();
        }
        if !self.awaiting_keyframe {
            tracing::warn!(
                capacity = CAPACITY,
                transport = ?self.broadcast.transport_stats(),
                "publish queue full: the relay is not keeping up, dropping media until a keyframe fits"
            );
        }
        self.awaiting_keyframe = true;
        if self.dropped.total().is_multiple_of(DROP_LOG_INTERVAL) {
            tracing::warn!(
                dropped_video = self.dropped.video,
                dropped_audio = self.dropped.audio,
                transport = ?self.broadcast.transport_stats(),
                "still dropping media: the publish queue is full"
            );
        }
    }

    fn resume(&mut self) {
        tracing::warn!(
            dropped_video = self.dropped.video,
            dropped_audio = self.dropped.audio,
            transport = ?self.broadcast.transport_stats(),
            "publishing resumed at a keyframe"
        );
        self.awaiting_keyframe = false;
        self.dropped = DroppedSamples::default();
    }

    fn failure(&mut self) -> anyhow::Error {
        if let Ok(cause) = self.failure_receiver.try_recv() {
            self.failure_cause = Some(format!("{cause:#}"));
            return cause.context("media publishing stopped");
        }
        match &self.failure_cause {
            Some(cause) => anyhow!("{cause}").context("media publishing stopped"),
            None => anyhow!("media publishing stopped"),
        }
    }
}

pub(crate) async fn queue_removal(
    event_sender: Option<mpsc::Sender<Queued>>,
    track_name: String,
) -> Option<Result<()>> {
    let (done_sender, done_receiver) = oneshot::channel();
    event_sender?
        .send(Queued::RemoveTrack {
            track_name,
            done_sender,
        })
        .await
        .ok()?;
    done_receiver.await.ok()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytes::Bytes;
    use mediapack::{
        AudioConfig, AudioSample, StreamSet, Timestamp, VideoSample, aac::AudioSpecificConfig,
    };

    use super::*;
    use crate::test_support::{TEST_TIMEOUT, unwatched_broadcast};

    const SAMPLE_SLOTS: usize = CAPACITY - CONFIG_HEADROOM;

    fn video(is_keyframe: bool) -> MediaEvent {
        MediaEvent::Video(VideoSample {
            data: Bytes::from_static(b"nal"),
            is_keyframe,
            pts: Timestamp::ZERO,
            dts: Timestamp::ZERO,
        })
    }

    fn audio() -> MediaEvent {
        MediaEvent::Audio(AudioSample {
            data: Bytes::from_static(b"aac"),
            pts: Timestamp::ZERO,
            audio_level: None,
        })
    }

    fn streams() -> MediaEvent {
        MediaEvent::Streams(StreamSet {
            has_video: true,
            has_audio: true,
        })
    }

    fn audio_config() -> MediaEvent {
        MediaEvent::AudioConfig(AudioConfig::Aac(AudioSpecificConfig::new(2, 48_000, 1)))
    }

    async fn open_queue(
        name: &str,
        keyframe_requests: Option<Arc<Notify>>,
    ) -> (PublishQueue, QueueConsumer) {
        PublishQueue::open(unwatched_broadcast(name, &["ns"]).await, keyframe_requests)
    }

    async fn stalled_queue(name: &str) -> (PublishQueue, QueueConsumer) {
        stalled_queue_requesting_keyframes(name, None).await
    }

    async fn stalled_queue_requesting_keyframes(
        name: &str,
        keyframe_requests: Option<Arc<Notify>>,
    ) -> (PublishQueue, QueueConsumer) {
        let (mut queue, consumer) = open_queue(name, keyframe_requests).await;
        for _ in 0..SAMPLE_SLOTS {
            queue.push(video(false)).unwrap();
        }
        (queue, consumer)
    }

    async fn keyframe_requested(requested: &Notify) -> bool {
        tokio::time::timeout(Duration::ZERO, requested.notified())
            .await
            .is_ok()
    }

    fn free_slots(consumer: &mut QueueConsumer, count: usize) {
        for _ in 0..count {
            consumer.event_receiver.try_recv().unwrap();
        }
    }

    fn queued(consumer: &mut QueueConsumer) -> Vec<MediaEvent> {
        let mut events = Vec::new();
        while let Ok(Queued::Event(event, _)) = consumer.event_receiver.try_recv() {
            events.push(event);
        }
        events
    }

    #[tokio::test]
    async fn a_removal_is_taken_after_the_events_queued_before_it() {
        // Arrange
        let (mut queue, mut consumer) =
            open_queue("a-removal-is-taken-after-the-events-queu", None).await;
        queue.push(audio_config()).unwrap();

        // Act
        let removal = tokio::spawn(queue.remove_track("audio".to_string()));
        let first = tokio::time::timeout(TEST_TIMEOUT, consumer.event_receiver.recv()).await;
        let Ok(Some(Queued::RemoveTrack {
            track_name,
            done_sender,
        })) = tokio::time::timeout(TEST_TIMEOUT, consumer.event_receiver.recv()).await
        else {
            panic!("expected the removal after the audio configuration");
        };
        done_sender.send(Ok(())).unwrap();

        // Assert
        assert!(matches!(
            first,
            Ok(Some(Queued::Event(MediaEvent::AudioConfig(_), _)))
        ));
        assert_eq!(track_name, "audio");
        removal.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn reports_a_backlog_once_it_reaches_the_warn_depth() {
        // Arrange
        let (mut queue, _consumer) =
            open_queue("reports-a-backlog-once-it-reaches-the-wa", None).await;
        for _ in 0..BACKLOG_WARN_DEPTH {
            queue.push(audio()).unwrap();
        }
        assert!(!queue.backlog_reported);

        // Act
        queue.push(audio()).unwrap();

        // Assert
        assert!(queue.backlog_reported);
    }

    #[tokio::test]
    async fn clears_the_backlog_report_only_after_the_queue_drains_below_half_the_warn_depth() {
        // Arrange
        let (mut queue, mut consumer) =
            open_queue("clears-the-backlog-report-only-after-the", None).await;
        for _ in 0..=BACKLOG_WARN_DEPTH {
            queue.push(audio()).unwrap();
        }
        assert!(queue.backlog_reported);

        // Act / Assert: draining to just above the cleared depth keeps the report
        free_slots(&mut consumer, BACKLOG_WARN_DEPTH - BACKLOG_CLEARED_DEPTH);
        queue.push(audio()).unwrap();
        assert!(queue.backlog_reported);

        // Act / Assert: draining to the cleared depth clears it
        free_slots(&mut consumer, 2);
        queue.push(audio()).unwrap();
        assert!(!queue.backlog_reported);
    }

    #[tokio::test]
    async fn reports_media_the_queue_takes_as_queued() {
        // Arrange
        let (mut queue, mut consumer) =
            open_queue("reports-media-the-queue-takes-as-queued", None).await;

        // Act
        let outcomes =
            [video(true), audio(), audio_config()].map(|event| queue.push(event).unwrap());

        // Assert
        assert_eq!(outcomes, [PushOutcome::Queued; 3]);
        assert_eq!(queued(&mut consumer).len(), 3);
    }

    #[tokio::test]
    async fn drops_samples_instead_of_waiting_while_the_queue_is_full() {
        // Arrange
        let (mut queue, mut consumer) =
            stalled_queue("drops-samples-instead-of-waiting-while-t").await;

        // Act
        let delta = queue.push(video(false)).unwrap();
        let keyframe = queue.push(video(true)).unwrap();
        let audio = queue.push(audio()).unwrap();

        // Assert
        assert_eq!(
            [delta, keyframe, audio],
            [
                PushOutcome::Dropped,
                PushOutcome::Dropped,
                PushOutcome::Dropped
            ]
        );
        assert_eq!(queued(&mut consumer).len(), SAMPLE_SLOTS);
    }

    #[tokio::test]
    async fn drops_frames_once_the_queued_bytes_reach_the_limit() {
        // Arrange
        const MIB: usize = 1024 * 1024;
        let keyframe = || {
            MediaEvent::Video(VideoSample {
                data: Bytes::from(vec![0; MIB]),
                is_keyframe: true,
                pts: Timestamp::ZERO,
                dts: Timestamp::ZERO,
            })
        };
        let (mut queue, mut consumer) = open_queue("drops-frames-at-the-byte-limit", None).await;

        // Act
        let filling: Vec<_> = (0..64).map(|_| queue.push(keyframe()).unwrap()).collect();
        let over = queue.push(keyframe()).unwrap();
        free_slots(&mut consumer, 4);
        let after_the_consumer_took_some = queue.push(keyframe()).unwrap();

        // Assert
        assert_eq!(filling, [PushOutcome::Queued; 64]);
        assert_eq!(over, PushOutcome::Dropped);
        assert_eq!(after_the_consumer_took_some, PushOutcome::Queued);
    }

    #[tokio::test]
    async fn keeps_dropping_video_until_a_keyframe_after_a_drop() {
        // Arrange
        let (mut queue, mut consumer) =
            stalled_queue("keeps-dropping-video-until-a-keyframe-af").await;
        queue.push(video(false)).unwrap();
        free_slots(&mut consumer, 4);

        // Act
        let delta = queue.push(video(false)).unwrap();
        let keyframe = queue.push(video(true)).unwrap();
        let next_delta = queue.push(video(false)).unwrap();

        // Assert
        assert_eq!(
            [delta, keyframe, next_delta],
            [
                PushOutcome::Dropped,
                PushOutcome::Queued,
                PushOutcome::Queued
            ]
        );
        let events = queued(&mut consumer);
        assert_eq!(events.len(), SAMPLE_SLOTS - 4 + 2);
        assert_eq!(events[events.len() - 2..], [video(true), video(false)]);
    }

    #[tokio::test]
    async fn asks_the_source_for_a_keyframe_once_when_it_starts_dropping_video() {
        // Arrange
        let requested = Arc::new(Notify::new());
        let (mut queue, _consumer) = stalled_queue_requesting_keyframes(
            "asks-the-source-for-a-keyframe-once-when",
            Some(requested.clone()),
        )
        .await;

        // Act
        queue.push(video(false)).unwrap();
        let first = keyframe_requested(&requested).await;
        queue.push(video(false)).unwrap();
        let second = keyframe_requested(&requested).await;

        // Assert
        assert!(first);
        assert!(!second);
    }

    #[tokio::test]
    async fn asks_again_when_the_requested_keyframe_is_dropped_too() {
        // Arrange
        let requested = Arc::new(Notify::new());
        let (mut queue, _consumer) = stalled_queue_requesting_keyframes(
            "asks-again-when-the-requested-keyframe-i",
            Some(requested.clone()),
        )
        .await;
        queue.push(audio()).unwrap();
        assert!(keyframe_requested(&requested).await);

        // Act
        queue.push(video(true)).unwrap();

        // Assert
        assert!(keyframe_requested(&requested).await);
    }

    #[tokio::test]
    async fn lets_audio_through_as_soon_as_there_is_room_while_video_waits_for_a_keyframe() {
        // Arrange
        let (mut queue, mut consumer) =
            stalled_queue("lets-audio-through-as-soon-as-there-is-r").await;
        queue.push(audio()).unwrap();
        free_slots(&mut consumer, 4);

        // Act
        queue.push(audio()).unwrap();
        queue.push(video(false)).unwrap();

        // Assert
        let events = queued(&mut consumer);
        assert_eq!(events.len(), SAMPLE_SLOTS - 4 + 1);
        assert_eq!(events[events.len() - 1], audio());
    }

    #[tokio::test]
    async fn queues_the_stream_set_only_while_there_is_room_for_samples() {
        // Arrange
        let (mut open, mut open_consumer) =
            open_queue("queues-the-stream-set-only-while-there-i", None).await;
        let (mut stalled, mut stalled_consumer) =
            stalled_queue("queues-the-stream-set-stalled").await;

        // Act
        let open_outcome = open.push(streams()).unwrap();
        let stalled_outcome = stalled.push(streams()).unwrap();

        // Assert
        assert_eq!(open_outcome, PushOutcome::Queued);
        assert_eq!(stalled_outcome, PushOutcome::Dropped);
        assert_eq!(queued(&mut open_consumer), [streams()]);
        assert_eq!(queued(&mut stalled_consumer).len(), SAMPLE_SLOTS);
    }

    #[tokio::test]
    async fn reserves_headroom_for_codec_configurations() {
        // Arrange
        let (mut queue, mut consumer) =
            stalled_queue("reserves-headroom-for-codec-configuratio").await;

        // Act
        queue.push(audio_config()).unwrap();
        queue.push(audio()).unwrap();

        // Assert
        let events = queued(&mut consumer);
        assert_eq!(events.len(), SAMPLE_SLOTS + 1);
        assert_eq!(events[events.len() - 1], audio_config());
    }

    #[tokio::test]
    async fn fails_when_even_the_configuration_headroom_is_exhausted() {
        // Arrange
        let (mut queue, _consumer) =
            stalled_queue("fails-when-even-the-configuration-headro").await;
        for _ in 0..CONFIG_HEADROOM {
            queue.push(audio_config()).unwrap();
        }

        // Act
        let result = queue.push(audio_config());

        // Assert
        let err = result.unwrap_err();
        assert!(err.to_string().contains("publish queue full"), "{err:#}");
    }

    #[tokio::test]
    async fn end_audio_group_is_queued_when_the_queue_has_room() {
        // Arrange
        let (mut queue, mut consumer) = open_queue("end-audio-group-queued-with-room", None).await;

        // Act
        let queued_end = queue.end_audio_group().unwrap();

        // Assert
        assert!(queued_end);
        assert!(matches!(
            consumer.event_receiver.try_recv(),
            Ok(Queued::EndAudioGroup)
        ));
    }

    #[tokio::test]
    async fn end_audio_group_is_dropped_without_failing_when_the_queue_is_full() {
        // Arrange
        let (mut queue, _consumer) = stalled_queue("end-audio-group-dropped-when-full").await;

        // Act
        let queued_end = queue.end_audio_group();

        // Assert
        assert!(!queued_end.unwrap());
    }

    #[tokio::test]
    async fn end_audio_group_reports_why_publishing_stopped() {
        // Arrange
        let (mut queue, consumer) = open_queue("end-audio-group-stopped", None).await;
        let QueueConsumer {
            event_receiver,
            failure_sender,
        } = consumer;
        failure_sender.send(anyhow!("relay gone")).unwrap();
        drop(event_receiver);

        // Act
        let result = queue.end_audio_group();

        // Assert
        let err = result.unwrap_err();
        assert_eq!(format!("{err:#}"), "media publishing stopped: relay gone");
    }

    #[tokio::test]
    async fn every_push_reports_why_publishing_stopped() {
        // Arrange: video already waits for a keyframe when publishing stops
        let (mut queue, consumer) = stalled_queue("reports-why-publishing-stopped").await;
        queue.push(video(false)).unwrap();
        let QueueConsumer {
            event_receiver,
            failure_sender,
        } = consumer;
        failure_sender.send(anyhow!("relay gone")).unwrap();
        drop(event_receiver);

        // Act
        let results = [queue.push(video(false)), queue.push(audio())];

        // Assert
        for result in results {
            let err = result.unwrap_err();
            assert_eq!(format!("{err:#}"), "media publishing stopped: relay gone");
        }
    }
}

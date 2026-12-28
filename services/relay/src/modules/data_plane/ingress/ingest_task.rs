use std::sync::Arc;

use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::{Instant, sleep_until},
};
use tracing::{Instrument, Span};

use crate::logging::{link_span, relay_hostname};
use crate::modules::{
    data_plane::{
        PUBLISH_DONE_GRACE_PERIOD,
        cache::{
            cached_object::CacheStamp, track_cache::TrackCache, unfinished_bytes::UnfinishedBytes,
        },
        ingress::track_reader::{TrackReadExit, read_track},
    },
    domain::{
        publish_done_reason::PublishDoneReason, session_id::SessionId, session_peer::SessionPeer,
        track_key::TrackKey,
    },
    session::{
        session_event::SessionEvent, subscriber::Subscriber, subscription::UpstreamSubscription,
    },
};

#[derive(Clone)]
pub(crate) struct TrackIngest {
    pub(crate) track_key: TrackKey,
    pub(crate) cache: Arc<TrackCache>,
    pub(crate) publisher_peer: SessionPeer,
    pub(crate) publisher_mailbox_sender: mpsc::UnboundedSender<SessionEvent>,
    pub(crate) stop_receiver: watch::Receiver<bool>,
    pub(crate) stamp: CacheStamp,
    pub(crate) unfinished: Arc<UnfinishedBytes>,
}

pub(crate) struct IngestStart {
    pub(crate) track_key: TrackKey,
    pub(crate) subscriber_session_id: SessionId,
    pub(crate) publisher_session_id: SessionId,
    pub(crate) publisher_peer: SessionPeer,
    pub(crate) subscriber: Box<dyn Subscriber>,
    pub(crate) subscription: UpstreamSubscription,
    pub(crate) cache: Arc<TrackCache>,
    pub(crate) publisher_mailbox_sender: mpsc::UnboundedSender<SessionEvent>,
    pub(crate) stamp: CacheStamp,
    pub(crate) publisher_session_span: Span,
    pub(crate) unfinished: Arc<UnfinishedBytes>,
}

#[derive(Clone, Debug)]
pub(crate) struct UpstreamEnd {
    pub(crate) reason: PublishDoneReason,
    /// Data streams the publisher opened for the subscription; 2^62-1 when
    /// it cannot tell (draft-18 §10.11).
    pub(crate) stream_count: u64,
}

pub(crate) struct IngestTask {
    /// Kept while the producer lives, so the store does not drop what the
    /// publisher reported.
    cache: Arc<TrackCache>,
    publisher_mailbox_sender: mpsc::UnboundedSender<SessionEvent>,
    end_sender: Option<oneshot::Sender<UpstreamEnd>>,
    _stop_sender: watch::Sender<bool>,
    _join_handle: JoinHandle<()>,
}

impl IngestTask {
    pub(crate) fn run(start: IngestStart, request_span: &Span) -> Self {
        let cache = start.cache.clone();
        let (stop_sender, stop_receiver) = watch::channel(false);
        let (end_sender, end_receiver) = oneshot::channel();
        let span = tracing::info_span!(
            parent: None,
            "relay.upstream.ingress",
            subscriber_session_id = start.subscriber_session_id.as_u64(),
            publisher_session_id = start.publisher_session_id.as_u64(),
            track_alias = start.subscription.track_alias(),
            track_namespace = %start.track_key.track_namespace,
            track_name = %start.track_key.track_name,
        );
        link_span(&span, request_span);
        link_span(&span, &start.publisher_session_span);
        let publisher_mailbox_sender = start.publisher_mailbox_sender.clone();
        let join_handle =
            tokio::spawn(Self::ingest(start, stop_receiver, end_receiver).instrument(span));
        Self {
            cache,
            publisher_mailbox_sender,
            end_sender: Some(end_sender),
            _stop_sender: stop_sender,
            _join_handle: join_handle,
        }
    }

    /// Records a Largest Object the publisher of this subscription reported.
    pub(crate) fn note_largest(&self, largest: moqt::object::Location) {
        self.cache.note_largest(largest);
    }

    pub(crate) fn end_upstream(&mut self, end: UpstreamEnd) -> Result<(), UpstreamEnd> {
        match self.end_sender.take() {
            Some(end_sender) => end_sender.send(end),
            None => Ok(()),
        }
    }

    pub(crate) fn upstream_ended(&self) -> bool {
        self.end_sender.is_none()
    }

    pub(crate) fn notify_publisher(&self, event: SessionEvent) {
        let _ = self.publisher_mailbox_sender.send(event);
    }

    async fn ingest(
        start: IngestStart,
        mut stop_receiver: watch::Receiver<bool>,
        mut end_receiver: oneshot::Receiver<UpstreamEnd>,
    ) {
        let IngestStart {
            track_key,
            subscriber_session_id,
            publisher_session_id,
            publisher_peer,
            mut subscriber,
            subscription,
            cache,
            publisher_mailbox_sender,
            stamp,
            publisher_session_span,
            unfinished,
        } = start;
        let _serving = ServingPublisher::start(
            &cache,
            publisher_session_id,
            subscription.as_moqt().track_properties().clone(),
        );
        let request_id = subscription.request_id();
        let drained = |end: Option<UpstreamEnd>| {
            if let Some(end) = end {
                let _ = publisher_mailbox_sender.send(SessionEvent::UpstreamSubscriptionDrained {
                    request_id,
                    reason: end.reason,
                });
            }
        };
        tracing::debug!(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name, "creating upstream data receiver");
        let create = subscriber.create_data_receiver(&subscription);
        tokio::pin!(create);
        let mut ending: Option<(UpstreamEnd, Instant)> = None;
        let receiver = loop {
            let deadline = ending.as_ref().map(|(_, deadline)| *deadline);
            tokio::select! {
                _ = stop_receiver.changed() => {
                    tracing::debug!(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name, "upstream ingress stopped before it started");
                    return;
                }
                end = &mut end_receiver, if ending.is_none() => {
                    let Ok(end) = end else { return };
                    if end.stream_count == 0 {
                        drained(Some(end));
                        return;
                    }
                    ending = Some((end, Instant::now() + PUBLISH_DONE_GRACE_PERIOD));
                }
                () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                    drained(ending.map(|(end, _)| end));
                    return;
                }
                receiver = &mut create => break receiver,
            }
        };
        let receiver = match receiver {
            Ok(receiver) => receiver,
            Err(error) => {
                tracing::warn!(%error, track_namespace = %track_key.track_namespace, track_name = %track_key.track_name, publisher_session_id = publisher_session_id.as_u64(), "failed to start upstream ingress");
                drained(ending.map(|(end, _)| end).or_else(|| {
                    end_receiver.close();
                    end_receiver.try_recv().ok()
                }));
                return;
            }
        };
        tracing::info!(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name, publisher_session_id = publisher_session_id.as_u64(), "track ingress started");
        let ingest = TrackIngest {
            track_key: track_key.clone(),
            cache: cache.clone(),
            publisher_peer,
            publisher_mailbox_sender: publisher_mailbox_sender.clone(),
            stop_receiver,
            stamp,
            unfinished,
        };
        let track_span = tracing::info_span!(
            parent: &publisher_session_span,
            "relay.dataplane.ingress.track",
            subscriber_session_id = subscriber_session_id.as_u64(),
            publisher_session_id = publisher_session_id.as_u64(),
            track_alias = subscription.track_alias(),
            track_namespace = %track_key.track_namespace,
            track_name = %track_key.track_name,
        );
        link_span(&track_span, &Span::current());
        let exit = read_track(ingest, receiver, track_span.clone(), end_receiver, ending)
            .instrument(track_span)
            .await;
        tracing::info!(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name, publisher_session_id = publisher_session_id.as_u64(), relay_hostname = relay_hostname(), "track ingress stopped");
        if let TrackReadExit::Finished(end) = exit {
            drained(end);
        }
    }
}

struct ServingPublisher<'a> {
    cache: &'a TrackCache,
    publisher_session_id: SessionId,
}

impl<'a> ServingPublisher<'a> {
    fn start(
        cache: &'a TrackCache,
        publisher_session_id: SessionId,
        track_properties: moqt::TrackProperties,
    ) -> Self {
        cache.publisher_started(publisher_session_id, track_properties);
        Self {
            cache,
            publisher_session_id,
        }
    }
}

impl Drop for ServingPublisher<'_> {
    fn drop(&mut self) {
        self.cache.publisher_stopped(self.publisher_session_id);
    }
}

#[cfg(test)]
impl IngestTask {
    pub(crate) fn idle() -> Self {
        Self::idle_notifying(mpsc::unbounded_channel().0)
    }

    /// An idle ingest of `cache`, as a producer of that track holds.
    pub(crate) fn idle_caching(cache: Arc<TrackCache>) -> Self {
        Self {
            cache,
            ..Self::idle()
        }
    }

    pub(crate) fn idle_notifying(
        publisher_mailbox_sender: mpsc::UnboundedSender<SessionEvent>,
    ) -> Self {
        let (stop_sender, _stop_receiver) = watch::channel(false);
        Self {
            cache: Arc::new(TrackCache::new()),
            publisher_mailbox_sender,
            end_sender: Some(oneshot::channel().0),
            _stop_sender: stop_sender,
            _join_handle: tokio::spawn(async {}),
        }
    }
}

#[cfg(test)]
mod model_based_tests;

#[cfg(test)]
mod tests {
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;
    use crate::modules::test_support::ns;
    use crate::modules::{
        domain::session_peer::SessionPeer,
        session::{Session, data_receiver::stream_receiver::StreamReceiver},
        test_support::{
            closed_spans::ClosedSpans,
            mock_session::{MockUpstreamSession, RecordedControlMessages},
            relay_harness::{
                UpstreamSubgroupStream,
                fixtures::{location, subscription::upstream_subscription},
                wait_largest_location,
            },
        },
    };

    const FIRST_PUBLISHER: SessionId = SessionId::new(1);
    const SECOND_PUBLISHER: SessionId = SessionId::new(2);

    fn unfinished_bytes() -> Arc<UnfinishedBytes> {
        Arc::new(UnfinishedBytes::new(FIRST_PUBLISHER, SessionPeer::Client))
    }

    struct UpstreamPublisher {
        recorded: RecordedControlMessages,
        stream_sender: mpsc::UnboundedSender<Box<dyn StreamReceiver>>,
        _ingest: IngestTask,
    }

    impl UpstreamPublisher {
        fn open_stream(&self) -> UpstreamSubgroupStream {
            UpstreamSubgroupStream::open(|receiver| {
                self.stream_sender
                    .send(receiver)
                    .expect("ingest should accept streams");
                tokio::spawn(async {})
            })
        }
    }

    async fn start(cache: &Arc<TrackCache>, publisher_session_id: SessionId) -> UpstreamPublisher {
        start_in_request(cache, publisher_session_id, &Span::none()).await
    }

    async fn start_in_request(
        cache: &Arc<TrackCache>,
        publisher_session_id: SessionId,
        request_span: &Span,
    ) -> UpstreamPublisher {
        let recorded = RecordedControlMessages::default();
        let stream_sender = recorded.feed_streams();
        let session = MockUpstreamSession::new(recorded.clone());
        let (publisher_mailbox_sender, _publisher_mailbox_receiver) = mpsc::unbounded_channel();
        let ingest = IngestTask::run(
            IngestStart {
                track_key: TrackKey::new(ns("ns"), "track"),
                subscriber_session_id: SessionId::new(3),
                publisher_session_id,
                publisher_peer: SessionPeer::Client,
                subscriber: session.as_subscriber(),
                subscription: upstream_subscription(publisher_session_id.as_u64()),
                cache: cache.clone(),
                publisher_mailbox_sender,
                stamp: CacheStamp::default(),
                publisher_session_span: Span::none(),
                unfinished: unfinished_bytes(),
            },
            request_span,
        );
        recorded
            .wait_ingest_started(publisher_session_id.as_u64())
            .await;
        UpstreamPublisher {
            recorded,
            stream_sender,
            _ingest: ingest,
        }
    }

    fn gated_start(
        recorded: RecordedControlMessages,
        publisher_mailbox_sender: mpsc::UnboundedSender<SessionEvent>,
    ) -> IngestStart {
        IngestStart {
            track_key: TrackKey::new(ns("ns"), "track"),
            subscriber_session_id: SessionId::new(3),
            publisher_session_id: FIRST_PUBLISHER,
            publisher_peer: SessionPeer::Client,
            subscriber: MockUpstreamSession::new(recorded).as_subscriber(),
            subscription: upstream_subscription(FIRST_PUBLISHER.as_u64()),
            cache: Arc::new(TrackCache::new()),
            publisher_mailbox_sender,
            stamp: CacheStamp::default(),
            publisher_session_span: Span::none(),
            unfinished: unfinished_bytes(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn startup_and_reading_share_one_grace_period() {
        use crate::modules::domain::delivery_stats::UNKNOWN_STREAM_COUNT;

        for resume_during_grace in [false, true] {
            // Arrange
            let recorded = RecordedControlMessages::default();
            let resume = recorded.pause_receiver_creation();
            let _stream_sender = recorded.feed_streams();
            let (publisher_mailbox_sender, mut mailbox) = mpsc::unbounded_channel();
            let start = gated_start(recorded, publisher_mailbox_sender);
            let (_stop_sender, stop_receiver) = watch::channel(false);
            let (end_sender, end_receiver) = oneshot::channel();
            end_sender
                .send(UpstreamEnd {
                    reason: PublishDoneReason::publisher_session_closed(),
                    stream_count: UNKNOWN_STREAM_COUNT,
                })
                .unwrap();
            let ingest = IngestTask::ingest(start, stop_receiver, end_receiver);
            tokio::pin!(ingest);

            // Act
            let started = Instant::now();
            tokio::select! {
                () = &mut ingest => panic!("unknown count ended before grace expired"),
                () = tokio::time::sleep(PUBLISH_DONE_GRACE_PERIOD / 2) => {}
            }
            if resume_during_grace {
                resume.send(()).unwrap();
            }
            ingest.await;

            // Assert
            assert_eq!(started.elapsed(), PUBLISH_DONE_GRACE_PERIOD);
            assert!(matches!(
                mailbox.try_recv(),
                Ok(SessionEvent::UpstreamSubscriptionDrained { .. })
            ));
            assert!(mailbox.is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn startup_counted_stream_drains_only_after_reading() {
        // Arrange
        let recorded = RecordedControlMessages::default();
        let resume = recorded.pause_receiver_creation();
        let stream_sender = recorded.feed_streams();
        let (publisher_mailbox_sender, mut mailbox) = mpsc::unbounded_channel();
        let (_stop_sender, stop_receiver) = watch::channel(false);
        let (end_sender, end_receiver) = oneshot::channel();
        let start = gated_start(recorded, publisher_mailbox_sender);
        let cache = start.cache.clone();
        let ingest = IngestTask::ingest(start, stop_receiver, end_receiver);
        tokio::pin!(ingest);

        // Act
        end_sender
            .send(UpstreamEnd {
                reason: PublishDoneReason::publisher_session_closed(),
                stream_count: 1,
            })
            .unwrap();
        tokio::select! {
            biased;
            () = &mut ingest => panic!("ingest ended while receiver creation was pending"),
            () = std::future::ready(()) => {}
        }

        // Assert
        assert!(mailbox.is_empty());
        resume.send(()).unwrap();
        let stream = UpstreamSubgroupStream::open(|receiver| {
            stream_sender.send(receiver).unwrap();
            tokio::spawn(async {})
        });
        stream.header(0);
        stream.object(0);
        tokio::select! {
            () = &mut ingest => panic!("ingest ended before stream EOF"),
            _ = wait_largest_location(&cache, location(0, 0)) => {}
        }
        assert!(mailbox.is_empty());
        drop(stream);
        ingest.await;
        assert!(matches!(
            mailbox.try_recv(),
            Ok(SessionEvent::UpstreamSubscriptionDrained {
                request_id,
                ..
            }) if request_id == FIRST_PUBLISHER.as_u64()
        ));
        assert!(mailbox.is_empty());
    }

    #[tokio::test]
    async fn the_request_span_closes_while_the_ingest_runs() {
        // Arrange
        let closed_spans = ClosedSpans::default();
        let _default = telemetry_otlp::testing::set_default(
            tracing_subscriber::registry().with(closed_spans.clone()),
        );
        let cache = Arc::new(TrackCache::new());
        let request_span = tracing::info_span!("relay.publish");

        // Act
        let _publisher = start_in_request(&cache, FIRST_PUBLISHER, &request_span).await;
        drop(request_span);

        // Assert
        assert!(
            closed_spans.contains("relay.publish"),
            "closed spans: {:?}",
            closed_spans.names()
        );
    }

    #[tokio::test]
    async fn a_second_publisher_of_an_active_track_is_ingested() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let _first = start(&cache, FIRST_PUBLISHER).await;
        let second = start(&cache, SECOND_PUBLISHER).await;

        // Act
        let stream = second.open_stream();
        stream.header(0);
        stream.object(0);

        // Assert
        wait_largest_location(&cache, location(0, 0)).await;
    }

    #[tokio::test]
    async fn dropping_one_ingest_stops_its_reader_and_keeps_the_other() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let first = start(&cache, FIRST_PUBLISHER).await;
        let second = start(&cache, SECOND_PUBLISHER).await;
        let first_stream = first.open_stream();
        first_stream.header(0);
        first_stream.object(0);
        wait_largest_location(&cache, location(0, 0)).await;
        let first_recorded = first.recorded.clone();

        // Act
        drop(first);
        let second_stream = second.open_stream();
        second_stream.header(1);
        second_stream.object(0);

        // Assert
        first_recorded
            .wait_ingest_stopped(FIRST_PUBLISHER.as_u64())
            .await;
        wait_largest_location(&cache, location(1, 0)).await;
    }
}

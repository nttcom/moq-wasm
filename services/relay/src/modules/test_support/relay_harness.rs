use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use moqt::object::SubgroupPart;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tracing::Span;

use crate::modules::test_support::ns;
use crate::modules::{
    data_plane::{
        cache::{
            cached_object::CacheStamp,
            subgroup_key::SubgroupKey,
            track_cache::{NextObject, SubgroupRun, TrackCache},
        },
        egress::{
            fetch_delivery::{EgressFetchRequest, FetchWait, deliver_fetch},
            runner::{Downstream, EgressRunner},
        },
        ingress::{
            ingest_task::{TrackIngest, UpstreamEnd},
            stream_reader::read_stream,
            track_reader::{TrackReadExit, read_track},
        },
    },
    domain::{
        delivery_control::DeliveryControl,
        delivery_stats::{DeliveryCounters, DeliveryStats},
        object_cursor::ObjectCursor,
        publish_done_reason::PublishDoneReason,
        runner_signals::DownstreamRunnerSignals,
        session_id::SessionId,
        session_peer::SessionPeer,
        track_key::TrackKey,
    },
    session::{
        data_receiver::receiver::DataReceiver, running_fetches::RunningFetches,
        session_event::SessionEvent, subscription::DownstreamSubscription,
    },
};

pub(crate) mod fixtures;
pub(crate) mod mocks;

pub(crate) use self::mocks::downstream_client::{
    DRAFT14_VARINT_LIMIT, FetchSent, MockFetchSender, MockPublisher, MockPublisherObservers, Sent,
    SubscriberDraft, UnknownRangeDraft,
};
pub(crate) use self::mocks::upstream_client::{
    FailingUpstream, UpstreamSubgroupStream, UpstreamTrack,
};

pub(crate) use self::fixtures::data_object::ordered_payload;

use self::{
    fixtures::{cached_object::next_subgroup_object, location, subscription::make_subscription},
    mocks::downstream_client::SentPublishDone,
};

pub(crate) const OBJECT_COUNT: usize = 50;
const DOWNSTREAM_SESSION_ID: SessionId = 2;
const RECV_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) struct RelayHarness {
    ingest: TrackIngest,
    publisher_mailbox_receiver: mpsc::UnboundedReceiver<SessionEvent>,
    stop_sender: watch::Sender<bool>,
}

pub(crate) struct EgressRunnerHandle {
    sent: mpsc::UnboundedReceiver<Sent>,
    priorities: mpsc::UnboundedReceiver<moqt::object::StreamPriority>,
    publish_done: mpsc::UnboundedReceiver<SentPublishDone>,
    /// `None` when the directory controls the runner.
    delivery_control_sender: Option<watch::Sender<DeliveryControl>>,
    stop_sender: Option<oneshot::Sender<PublishDoneReason>>,
    delivery_stats: Arc<DeliveryStats>,
    join_handle: tokio::task::JoinHandle<()>,
}

impl EgressRunnerHandle {
    pub(crate) fn delivery_counters(&self) -> DeliveryCounters {
        self.delivery_stats.counters()
    }

    fn control(&self) -> &watch::Sender<DeliveryControl> {
        self.delivery_control_sender
            .as_ref()
            .expect("the harness controls this egress")
    }

    pub(crate) fn end_upstream(&mut self, end: PublishDoneReason) {
        let stop_sender = self.stop_sender.take().expect("upstream ends once");
        let _ = stop_sender.send(end);
    }

    pub(crate) fn apply_subscribe_update(&self, update: DeliveryControl) {
        self.control().send_modify(|control| {
            control.apply_update(update);
        });
    }

    pub(crate) fn set_range_filters(&self, range_filters: moqt::subscribe::RangeFilters) {
        self.control().send_modify(|control| {
            control.range_filters = Arc::new(range_filters);
        });
    }

    pub(crate) fn pause(&self) {
        self.control().send_modify(|control| {
            control.apply_update(control.requested(control.subscriber_priority, false, None, None));
        });
    }

    /// As when the relay has taken an update that turns Forward on and has not
    /// applied it yet, and, with `false`, when it gives the update up.
    pub(crate) fn set_resuming(&self, resuming: bool) {
        self.control()
            .send_modify(|control| control.resuming = resuming);
    }

    pub(crate) fn resume(&self, largest: Option<moqt::object::Location>) {
        self.control().send_modify(|control| {
            control.apply_update(control.requested(
                control.subscriber_priority,
                true,
                None,
                largest,
            ));
        });
    }

    pub(crate) fn update_subscriber_priority(&self, subscriber_priority: u8) {
        self.control().send_modify(|control| {
            control.apply_update(control.requested(
                subscriber_priority,
                control.forward,
                None,
                control.largest_at_restart,
            ));
        });
    }

    pub(crate) async fn expect_publish_done_within(&mut self, window: Duration) -> SentPublishDone {
        tokio::time::timeout(window, self.publish_done.recv())
            .await
            .expect("egress should send PUBLISH_DONE")
            .expect("egress dropped its publisher before PUBLISH_DONE")
    }

    pub(crate) async fn expect_publish_done(&mut self) -> SentPublishDone {
        self.expect_publish_done_within(RECV_TIMEOUT).await
    }

    pub(crate) async fn assert_nothing_sent_within(&mut self, window: Duration) {
        let sent = tokio::time::timeout(window, self.sent.recv()).await;
        assert!(
            sent.is_err(),
            "egress must not open or close a downstream stream: {sent:?}"
        );
    }

    /// Everything the egress sends before it has nothing left to do. Needs a
    /// paused clock, which advances only once no task can run.
    pub(crate) async fn sent_until_idle(&mut self) -> Vec<Sent> {
        let mut sent = Vec::new();
        while let Ok(Some(next)) =
            tokio::time::timeout(Duration::from_millis(1), self.sent.recv()).await
        {
            sent.push(next);
        }
        sent
    }

    pub(crate) fn sent_so_far(&mut self) -> Vec<Sent> {
        std::iter::from_fn(|| self.sent.try_recv().ok()).collect()
    }

    pub(crate) fn publish_done_so_far(&mut self) -> Option<SentPublishDone> {
        self.publish_done.try_recv().ok()
    }

    pub(crate) fn assert_nothing_more_sent(&mut self) {
        let sent = self.sent.try_recv();
        assert!(sent.is_err(), "nothing may follow PUBLISH_DONE: {sent:?}");
    }

    pub(crate) async fn expect_stream_priority(&mut self) -> moqt::object::StreamPriority {
        tokio::time::timeout(RECV_TIMEOUT, self.priorities.recv())
            .await
            .expect("egress should open a downstream stream")
            .expect("egress dropped its publisher before opening a stream")
    }

    pub(crate) async fn expect_sent(&mut self) -> Sent {
        tokio::time::timeout(RECV_TIMEOUT, self.sent.recv())
            .await
            .expect("egress should send downstream")
            .expect("egress dropped its publisher")
    }

    pub(crate) async fn expect_sent_object(&mut self) -> SubgroupPart {
        match tokio::time::timeout(RECV_TIMEOUT, self.sent.recv()).await {
            Ok(Some(Sent::Object(object))) => object,
            other => panic!("egress should send an object downstream, got {other:?}"),
        }
    }

    pub(crate) async fn assert_no_publish_done_within(&mut self, window: Duration) {
        let publish_done = tokio::time::timeout(window, self.publish_done.recv()).await;
        assert!(
            publish_done.is_err(),
            "no PUBLISH_DONE should be sent: {publish_done:?}"
        );
    }

    pub(crate) fn assert_no_publish_done(&mut self) {
        assert!(
            self.publish_done.try_recv().is_err(),
            "no PUBLISH_DONE should have been sent"
        );
    }
}

impl Drop for EgressRunnerHandle {
    fn drop(&mut self) {
        self.join_handle.abort();
    }
}

pub(crate) struct FetchDeliveryHandle {
    sent: mpsc::UnboundedReceiver<FetchSent>,
    join_handle: tokio::task::JoinHandle<()>,
}

impl FetchDeliveryHandle {
    pub(crate) async fn expect_objects(&mut self, expected: &[(u64, u64)]) {
        for &(group_id, object_id) in expected {
            match tokio::time::timeout(RECV_TIMEOUT, self.sent.recv()).await {
                Ok(Some(FetchSent::Object(object))) => assert_eq!(
                    (object.location.group_id, object.location.object_id),
                    (group_id, object_id),
                    "fetch objects must arrive in range order"
                ),
                other => panic!("expected fetch object {{{group_id}, {object_id}}}, got {other:?}"),
            }
        }
    }

    pub(crate) async fn expect_object(&mut self) -> moqt::object::Object {
        match tokio::time::timeout(RECV_TIMEOUT, self.sent.recv()).await {
            Ok(Some(FetchSent::Object(object))) => object,
            other => panic!("expected a fetch object, got {other:?}"),
        }
    }

    pub(crate) async fn expect_end(&mut self) -> FetchSent {
        match tokio::time::timeout(RECV_TIMEOUT, self.sent.recv()).await {
            Ok(Some(end @ (FetchSent::Closed | FetchSent::Reset(_)))) => end,
            other => panic!("expected the fetch stream to end, got {other:?}"),
        }
    }

    pub(crate) async fn finished(mut self) -> Vec<FetchSent> {
        tokio::time::timeout(RECV_TIMEOUT, &mut self.join_handle)
            .await
            .expect("the fetch delivery should finish")
            .unwrap();
        let mut sent = Vec::new();
        while let Ok(step) = self.sent.try_recv() {
            sent.push(step);
        }
        sent
    }

    pub(crate) async fn assert_nothing_sent_within(&mut self, window: Duration) {
        let sent = tokio::time::timeout(window, self.sent.recv()).await;
        assert!(
            sent.is_err(),
            "fetch delivery must wait for the open group: {sent:?}"
        );
    }
}

impl Drop for FetchDeliveryHandle {
    fn drop(&mut self) {
        self.join_handle.abort();
    }
}

impl RelayHarness {
    pub(crate) fn new() -> Self {
        Self::with_max_cache_duration(None)
    }

    pub(crate) fn with_max_cache_duration(max_cache_duration: Option<Duration>) -> Self {
        Self::with_cache(
            Arc::new(TrackCache::new()),
            CacheStamp {
                max_cache_duration,
                persist: false,
                ..CacheStamp::default()
            },
        )
    }

    pub(crate) fn with_cache(cache: Arc<TrackCache>, stamp: CacheStamp) -> Self {
        let (publisher_mailbox_sender, publisher_mailbox_receiver) = mpsc::unbounded_channel();
        let (stop_sender, stop_receiver) = watch::channel(false);
        Self {
            ingest: TrackIngest {
                track_key: TrackKey::new(ns("ns"), "track"),
                cache,
                publisher_peer: SessionPeer::Client,
                publisher_mailbox_sender,
                stop_receiver,
                stamp,
            },
            publisher_mailbox_receiver,
            stop_sender,
        }
    }

    pub(crate) fn track_key(&self) -> &TrackKey {
        &self.ingest.track_key
    }

    pub(crate) fn cache(&self) -> &Arc<TrackCache> {
        &self.ingest.cache
    }

    pub(crate) async fn expect_session_event(&mut self) -> SessionEvent {
        tokio::time::timeout(RECV_TIMEOUT, self.publisher_mailbox_receiver.recv())
            .await
            .expect("a session event should be reported")
            .expect("the publisher mailbox should stay open")
    }

    pub(crate) fn open_upstream_stream(&self) -> UpstreamSubgroupStream {
        UpstreamSubgroupStream::open(|receiver| {
            tokio::spawn(read_stream(self.ingest.clone(), receiver, Span::none()))
        })
    }

    pub(crate) fn start_track_ingest(&self) -> UpstreamTrack {
        self.start_ingest_of(UpstreamTrack::channel())
    }

    pub(crate) fn start_draft18_track_ingest(&self) -> UpstreamTrack {
        self.start_ingest_of(UpstreamTrack::draft18_channel())
    }

    fn start_ingest_of(
        &self,
        (upstream, receiver): (UpstreamTrack, Box<dyn DataReceiver>),
    ) -> UpstreamTrack {
        tokio::spawn(read_track(
            self.ingest.clone(),
            receiver,
            tracing::Span::none(),
            oneshot::channel().1,
            None,
        ));
        upstream
    }

    pub(crate) fn start_ending_track_ingest(
        &self,
    ) -> (
        UpstreamTrack,
        oneshot::Sender<UpstreamEnd>,
        tokio::task::JoinHandle<TrackReadExit>,
    ) {
        let (upstream, receiver) = UpstreamTrack::channel();
        let (end_sender, end_receiver) = oneshot::channel();
        let ingest = tokio::spawn(read_track(
            self.ingest.clone(),
            receiver,
            tracing::Span::none(),
            end_receiver,
            None,
        ));
        (upstream, end_sender, ingest)
    }

    pub(crate) async fn run_ingest(&self, upstream: FailingUpstream) {
        tokio::time::timeout(
            RECV_TIMEOUT,
            read_track(
                self.ingest.clone(),
                Box::new(upstream),
                tracing::Span::none(),
                oneshot::channel().1,
                None,
            ),
        )
        .await
        .expect("ingest should end");
    }

    pub(crate) fn is_track_malformed(&self) -> bool {
        self.ingest.cache.is_malformed()
    }

    pub(crate) fn ingest_conflicting_duplicate(&self) -> [UpstreamSubgroupStream; 2] {
        let first_stream = self.open_upstream_stream();
        first_stream.header(0);
        first_stream.object(0);
        let second_stream = self.open_upstream_stream();
        second_stream.header(0);
        second_stream.object_with_payload(Bytes::from_static(b"conflicting"));
        [first_stream, second_stream]
    }

    pub(crate) fn stop_ingest(&self) {
        self.stop_sender
            .send(true)
            .expect("stream readers should hold the stop receiver");
    }

    pub(crate) fn subscribe_subgroup_opened(&self) -> broadcast::Receiver<SubgroupRun> {
        self.ingest.cache.subscribe_subgroup_opened()
    }

    pub(crate) async fn cached_object_ids(
        &self,
        key: SubgroupKey,
    ) -> Vec<(u64, moqt::object::ObjectStatus)> {
        let mut objects = Vec::new();
        let mut cursor = ObjectCursor::At(0);
        while let NextObject::Object(object) =
            next_subgroup_object(&self.ingest.cache, key, 0, cursor)
                .await
                .unwrap()
        {
            objects.push((object.object.location.object_id, object.object.status));
            cursor = ObjectCursor::after(object.object.location.object_id);
        }
        objects
    }

    pub(crate) async fn subgroup_end_after(
        &self,
        key: SubgroupKey,
        last_object_id: u64,
    ) -> NextObject {
        tokio::time::timeout(
            RECV_TIMEOUT,
            self.ingest.cache.next_subgroup_object_or_wait(
                key,
                0,
                ObjectCursor::after(last_object_id),
            ),
        )
        .await
        .expect("subgroup should be closed, not waiting for more objects")
        .unwrap()
    }

    pub(crate) async fn start_egress(
        &self,
        largest_location: Option<moqt::object::Location>,
    ) -> EgressRunnerHandle {
        self.start_egress_with_filter(moqt::subscribe::FilterType::LargestObject, largest_location)
            .await
    }

    pub(crate) async fn start_egress_with_filter(
        &self,
        filter_type: moqt::subscribe::FilterType,
        largest_location: Option<moqt::object::Location>,
    ) -> EgressRunnerHandle {
        self.start_egress_to(MockPublisher::channel(), filter_type, largest_location)
            .await
    }

    pub(crate) async fn start_egress_taking_datagrams_up_to(
        &self,
        limit: usize,
    ) -> EgressRunnerHandle {
        self.start_egress_to(
            MockPublisher::channel_taking_datagrams_up_to(limit),
            moqt::subscribe::FilterType::LargestObject,
            None,
        )
        .await
    }

    pub(crate) async fn start_egress_stalling_stream_opens(&self) -> EgressRunnerHandle {
        let (publisher, observers) = MockPublisher::channel();
        self.start_egress_to(
            (publisher.stalling_stream_opens(), observers),
            moqt::subscribe::FilterType::LargestObject,
            None,
        )
        .await
    }

    pub(crate) async fn start_single_preference_egress(&self) -> EgressRunnerHandle {
        self.start_single_preference_egress_after(None).await
    }

    pub(crate) async fn start_single_preference_egress_after(
        &self,
        largest_location: Option<moqt::object::Location>,
    ) -> EgressRunnerHandle {
        self.start_egress_to(
            MockPublisher::channel_mixing(false),
            moqt::subscribe::FilterType::LargestObject,
            largest_location,
        )
        .await
    }

    pub(crate) async fn start_draft14_egress(&self) -> EgressRunnerHandle {
        self.start_egress_encoding_as(SubscriberDraft::Draft14)
            .await
    }

    pub(crate) async fn start_draft18_egress(&self) -> EgressRunnerHandle {
        self.start_egress_encoding_as(SubscriberDraft::Draft18)
            .await
    }

    async fn start_egress_encoding_as(&self, draft: SubscriberDraft) -> EgressRunnerHandle {
        let (publisher, observers) =
            MockPublisher::channel_mixing(draft == SubscriberDraft::Draft18);
        self.start_egress_to(
            (publisher.encoding_as(draft), observers),
            moqt::subscribe::FilterType::LargestObject,
            None,
        )
        .await
    }

    async fn start_egress_to(
        &self,
        (publisher, observers): (MockPublisher, MockPublisherObservers),
        filter_type: moqt::subscribe::FilterType,
        largest_location: Option<moqt::object::Location>,
    ) -> EgressRunnerHandle {
        let subscription = make_subscription(filter_type);
        let (delivery_control_sender, delivery_control_receiver) =
            watch::channel(DeliveryControl::new(
                subscription.subscriber_priority(),
                true,
                &filter_type,
                largest_location,
            ));
        let (stop_sender, stop_receiver) = oneshot::channel();
        let delivery_stats = Arc::new(DeliveryStats::default());
        let signals = DownstreamRunnerSignals {
            stop_receiver,
            delivery_control_receiver,
            delivery_stats: delivery_stats.clone(),
            ending_subscription: oneshot::channel().1,
        };
        let join_handle = self.spawn_runner(publisher, subscription, signals).await;
        EgressRunnerHandle {
            sent: observers.sent,
            priorities: observers.priorities,
            publish_done: observers.publish_done,
            delivery_control_sender: Some(delivery_control_sender),
            stop_sender: Some(stop_sender),
            delivery_stats,
            join_handle,
        }
    }

    /// An egress runner the directory controls through `signals`, as it does a
    /// registered downstream subscription's.
    pub(crate) async fn start_registered_egress(
        &self,
        signals: DownstreamRunnerSignals,
    ) -> EgressRunnerHandle {
        let (publisher, observers) = MockPublisher::channel();
        let subscription = make_subscription(moqt::subscribe::FilterType::LargestObject);
        let delivery_stats = signals.delivery_stats.clone();
        let join_handle = self.spawn_runner(publisher, subscription, signals).await;
        EgressRunnerHandle {
            sent: observers.sent,
            priorities: observers.priorities,
            publish_done: observers.publish_done,
            delivery_control_sender: None,
            stop_sender: None,
            delivery_stats,
            join_handle,
        }
    }

    async fn spawn_runner(
        &self,
        publisher: MockPublisher,
        subscription: DownstreamSubscription,
        signals: DownstreamRunnerSignals,
    ) -> tokio::task::JoinHandle<()> {
        let (ready_sender, ready_receiver) = oneshot::channel();
        let (subscribe_ok_sender, subscribe_ok_receiver) = oneshot::channel();
        let runner = EgressRunner::new(
            self.ingest.track_key.clone(),
            self.ingest.cache.clone(),
            Downstream {
                session_id: DOWNSTREAM_SESSION_ID,
                peer: SessionPeer::Client,
                publisher: Arc::new(publisher),
                preemptible_streams: Arc::default(),
                subscription,
            },
            ready_sender,
            signals,
        );
        let join_handle = tokio::spawn(async move {
            runner.run(subscribe_ok_receiver).await;
        });
        tokio::time::timeout(RECV_TIMEOUT, ready_receiver)
            .await
            .expect("egress runner should signal readiness")
            .expect("egress readiness should not be dropped");
        let _ = subscribe_ok_sender.send(());
        join_handle
    }

    pub(crate) fn start_fetch(
        &self,
        start_location: moqt::object::Location,
        end_location: moqt::object::Location,
    ) -> FetchDeliveryHandle {
        self.spawn_fetch(
            start_location..end_location,
            moqt::object::GroupOrder::Ascending,
            FetchWait::Unlimited,
            UnknownRangeDraft::Draft18,
        )
    }

    pub(crate) fn start_filtered_fetch(
        &self,
        range: std::ops::Range<moqt::object::Location>,
        range_filters: moqt::subscribe::RangeFilters,
    ) -> FetchDeliveryHandle {
        self.spawn_fetch_filtering(
            range,
            moqt::object::GroupOrder::Ascending,
            FetchWait::Unlimited,
            UnknownRangeDraft::Draft18,
            range_filters,
        )
    }

    pub(crate) fn start_draft14_fetch(
        &self,
        start_location: moqt::object::Location,
        end_location: moqt::object::Location,
    ) -> FetchDeliveryHandle {
        self.spawn_fetch(
            start_location..end_location,
            moqt::object::GroupOrder::Ascending,
            FetchWait::Unlimited,
            UnknownRangeDraft::Draft14,
        )
    }

    pub(crate) fn start_fetch_waiting_until(
        &self,
        range: std::ops::Range<moqt::object::Location>,
        group_order: moqt::object::GroupOrder,
        deadline: tokio::time::Instant,
    ) -> FetchDeliveryHandle {
        self.spawn_fetch(
            range,
            group_order,
            FetchWait::Until(deadline),
            UnknownRangeDraft::Draft18,
        )
    }

    pub(crate) fn start_fetch_reporting_unknown(
        &self,
        start_location: moqt::object::Location,
        end_location: moqt::object::Location,
        draft: UnknownRangeDraft,
    ) -> FetchDeliveryHandle {
        self.spawn_fetch(
            start_location..end_location,
            moqt::object::GroupOrder::Ascending,
            FetchWait::Never,
            draft,
        )
    }

    fn spawn_fetch(
        &self,
        range: std::ops::Range<moqt::object::Location>,
        group_order: moqt::object::GroupOrder,
        wait: FetchWait,
        draft: UnknownRangeDraft,
    ) -> FetchDeliveryHandle {
        self.spawn_fetch_filtering(range, group_order, wait, draft, Default::default())
    }

    fn spawn_fetch_filtering(
        &self,
        range: std::ops::Range<moqt::object::Location>,
        group_order: moqt::object::GroupOrder,
        wait: FetchWait,
        draft: UnknownRangeDraft,
        range_filters: moqt::subscribe::RangeFilters,
    ) -> FetchDeliveryHandle {
        let (sender, sent) = MockFetchSender::new(draft);
        let request = EgressFetchRequest {
            subscriber_session_id: DOWNSTREAM_SESSION_ID,
            request_id: 0,
            cache: self.ingest.cache.clone(),
            start_location: range.start,
            end_location: range.end,
            group_order,
            wait,
            upstream_gaps: Vec::new(),
            range_filters,
        };
        let running_fetch = Arc::new(RunningFetches::default()).register(0);
        let join_handle = tokio::spawn(async move {
            let cancellation = running_fetch.cancellation();
            deliver_fetch(&request, &sender, &cancellation).await;
            drop(running_fetch);
        });
        FetchDeliveryHandle { sent, join_handle }
    }

    pub(crate) async fn wait_group_closed(&self, group_id: u64) {
        let cache = &self.ingest.cache;
        let whole_group = location(group_id, 0);
        let deadline = tokio::time::Instant::now() + RECV_TIMEOUT;
        while !cache.covers(whole_group, whole_group) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "group {group_id} never closed"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    pub(crate) async fn wait_track_malformed(&self) {
        let cache = &self.ingest.cache;
        tokio::time::timeout(RECV_TIMEOUT, cache.malformed_track_detected())
            .await
            .expect("track should be marked malformed");
    }

    pub(crate) async fn wait_largest_location(
        &self,
        expected: moqt::object::Location,
    ) -> moqt::object::Location {
        wait_largest_location(&self.ingest.cache, expected).await
    }
}

pub(crate) async fn wait_largest_location(
    cache: &TrackCache,
    expected: moqt::object::Location,
) -> moqt::object::Location {
    let deadline = tokio::time::Instant::now() + RECV_TIMEOUT;
    loop {
        if let Some(largest) = cache.largest_location()
            && largest >= expected
        {
            return largest;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "cache never reached largest location {{{}, {}}}",
            expected.group_id,
            expected.object_id
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

pub(crate) async fn receive_objects_until_close(
    egress: &mut EgressRunnerHandle,
) -> Vec<SubgroupPart> {
    let (objects, end) = receive_objects_until_end(egress).await;
    assert!(
        matches!(end, Sent::Closed),
        "downstream stream should end with a FIN, got {end:?}"
    );
    objects
}

pub(crate) async fn receive_objects_until_end(
    egress: &mut EgressRunnerHandle,
) -> (Vec<SubgroupPart>, Sent) {
    let mut objects = Vec::new();
    loop {
        match tokio::time::timeout(RECV_TIMEOUT, egress.sent.recv()).await {
            Ok(Some(Sent::Object(object))) => objects.push(object),
            Ok(Some(end)) => return (objects, end),
            Ok(None) => panic!(
                "egress dropped its sender after sending {} objects",
                objects.len()
            ),
            Err(_) => panic!(
                "egress stalled without closing after sending {} objects",
                objects.len()
            ),
        }
    }
}

pub(crate) fn assert_full_ordered_delivery(objects: &[SubgroupPart]) {
    assert!(
        matches!(
            objects.first(),
            Some(SubgroupPart::Header(header)) if header.group_id == 0
        ),
        "downstream stream should start with the group 0 subgroup header"
    );
    let payloads = payloads_of(objects);
    let expected: Vec<Bytes> = (0..OBJECT_COUNT).map(ordered_payload).collect();
    assert_eq!(
        payloads.len(),
        expected.len(),
        "downstream stream closed before receiving {OBJECT_COUNT} objects (got {})",
        payloads.len()
    );
    assert_eq!(payloads, expected, "objects must arrive in publish order");
}

pub(crate) fn payloads_of(objects: &[SubgroupPart]) -> Vec<Bytes> {
    objects
        .iter()
        .filter_map(|object| match object {
            SubgroupPart::Object(object) if !object.payload.is_empty() => {
                Some(object.payload.clone())
            }
            _ => None,
        })
        .collect()
}

pub(crate) fn downstream_object_ids(objects: &[SubgroupPart]) -> Vec<u64> {
    objects
        .iter()
        .filter_map(|object| match object {
            SubgroupPart::Object(object) => Some(object.location.object_id),
            _ => None,
        })
        .collect()
}

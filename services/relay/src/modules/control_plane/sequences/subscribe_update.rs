use std::sync::Arc;

use moqt::subscribe::UpdateAnswer;

use super::subscribe::{SubscribeWait, TakenAt};
use crate::modules::{
    data_plane::cache::store::TrackCacheStore,
    directory::{InMemoryLocalPubSubDirectory, ResumeDemand},
    domain::{
        delivery_control::ResumingDelivery, publish_done_reason::PublishDoneReason,
        request_key::DownstreamRequestKey, session_id::SessionId, session_peer::SessionPeer,
    },
    session::handler::subscribe_update::SubscribeUpdateHandler,
};

pub(crate) struct SubscribeUpdate;

pub(crate) enum UpdateVerdict {
    Done,
    /// Nothing is applied yet; [`SubscribeUpdate::answer`] is to be called
    /// once the wait ends.
    AwaitResume(ResumingUpdate, Box<SubscribeWait>),
    EndSubscription(PublishDoneReason),
    CloseSession(&'static str),
}

/// An update that waits for a paused publisher before it is applied.
pub(crate) struct ResumingUpdate {
    taken_at: TakenAt,
    /// Keeps the publisher asked for the track until the update is applied.
    demand: ResumeDemand,
    /// Keeps the send tasks that hold what arrived at Forward State 0.
    _resuming: Option<ResumingDelivery>,
}

impl SubscribeUpdate {
    /// Applies and answers the update, or returns it for [`Self::answer`] when it
    /// turns Forward on while the publisher is paused: an answer now would name a
    /// Largest Object older than what was published meanwhile. draft-14 has no
    /// answer to hold back.
    pub(crate) fn handle(
        &self,
        key: DownstreamRequestKey,
        requester: SessionPeer,
        table: &Arc<InMemoryLocalPubSubDirectory>,
        cache_store: &TrackCacheStore,
        handler: &dyn SubscribeUpdateHandler,
    ) -> UpdateVerdict {
        let subscription_request_id = key.request_id;
        let (Some(subscription), Some(current)) = (
            table.get_downstream_subscription(key),
            table.downstream_delivery_control(key),
        ) else {
            tracing::warn!(
                session_id = key.session_id.as_u64(),
                subscription_request_id,
                "SUBSCRIBE_UPDATE for no active downstream subscription"
            );
            handler.ok(None);
            return UpdateVerdict::Done;
        };
        let track_key = &subscription.track_key;
        // Only draft-14 forbids widening, and only its update has no answer.
        let resume = (handler.may_widen() && !current.forward && handler.forward())
            .then(|| table.demand_resume(track_key, requester))
            .flatten();
        // Marked before the take, until applied: what arrives after it may be
        // past the Largest Object told, so no send task may leave with it.
        let resuming = table.mark_resuming_delivery(key);
        let taken_at = TakenAt::now(cache_store, track_key);
        let Some((demand, waits)) = resume else {
            return self.apply(key, table, cache_store, handler, &taken_at);
        };
        UpdateVerdict::AwaitResume(
            ResumingUpdate {
                taken_at,
                demand,
                _resuming: resuming,
            },
            Box::new(SubscribeWait::Resume(waits)),
        )
    }

    /// Applies and answers an update once its publisher resumed, was waited
    /// for long enough, or left.
    pub(crate) fn answer(
        &self,
        key: DownstreamRequestKey,
        table: &InMemoryLocalPubSubDirectory,
        cache_store: &TrackCacheStore,
        handler: &dyn SubscribeUpdateHandler,
        update: ResumingUpdate,
    ) -> UpdateVerdict {
        let verdict = self.apply(key, table, cache_store, handler, &update.taken_at);
        // Only now does the subscription itself keep the publisher asked.
        drop(update.demand);
        verdict
    }

    /// Applies the update, or closes the session with PROTOCOL_VIOLATION when it
    /// widens the range and the session's draft forbids that (`may_widen`,
    /// draft-14 §9.10).
    ///
    /// The answer names the Largest Object without what arrived live since the
    /// update was taken: that is sent to the subscriber. An update that turns
    /// Forward on makes it the Joining Location if `ok` reports that the
    /// subscriber was told it (draft-18 §5.1). When `ok` reports a failure,
    /// nothing is applied and the subscription ends (draft-18 §10.9.1).
    fn apply(
        &self,
        key: DownstreamRequestKey,
        table: &InMemoryLocalPubSubDirectory,
        cache_store: &TrackCacheStore,
        handler: &dyn SubscribeUpdateHandler,
        taken_at: &TakenAt,
    ) -> UpdateVerdict {
        let subscription_request_id = key.request_id;
        // The subscription may have ended during the wait, its egress still
        // waiting to send what it holds.
        let Some((subscription, current)) = table.updatable_subscription(key) else {
            handler.ok(None);
            return UpdateVerdict::Done;
        };
        let largest = taken_at.largest(cache_store, &subscription.track_key);
        let mut requested = current.requested(
            handler.subscriber_priority(),
            handler.forward(),
            handler.filter(),
            largest,
        );
        if let Some(timeout) = handler.delivery_timeout() {
            requested = requested.with_delivery_timeout(Some(timeout));
        }
        if current.widens_to(&requested) && !handler.may_widen() {
            tracing::warn!(
                session_id = key.session_id.as_u64(),
                subscription_request_id,
                current_delivery_control = ?current,
                requested_delivery_control = ?requested,
                "SUBSCRIBE_UPDATE widens the subscription"
            );
            return UpdateVerdict::CloseSession("the update widens the subscription");
        }
        let UpdateAnswer::Accepted { largest_told } = handler.ok(largest) else {
            return too_late(key.session_id, subscription_request_id);
        };
        if table.update_downstream_delivery(key, requested, largest_told.then_some(largest)) {
            tracing::info!(
                session_id = key.session_id.as_u64(),
                subscription_request_id,
                requested_delivery_control = ?requested,
                "downstream subscription updated"
            );
        }
        UpdateVerdict::Done
    }
}

fn too_late(session_id: SessionId, subscription_request_id: u64) -> UpdateVerdict {
    tracing::warn!(
        session_id = session_id.as_u64(),
        subscription_request_id,
        "SUBSCRIBE_UPDATE answered too late; ending the subscription"
    );
    UpdateVerdict::EndSubscription(PublishDoneReason::update_failed())
}

#[cfg(test)]
mod tests {
    use std::{sync::Mutex, time::Duration};

    use moqt::{object::Location, subscribe::FilterType};
    use tokio::sync::oneshot;

    use super::*;
    use crate::modules::domain::session_id::SessionId;
    use crate::modules::{
        data_plane::{
            cache::{subgroup_key::SubgroupKey, track_cache::TrackCache},
            egress::runner::{Downstream, EgressRunner},
        },
        directory::track::{ProducerState, SubscriptionInitiator},
        domain::{
            delivery_control::DeliveryControl, request_key::DownstreamRequestKey,
            runner_signals::DownstreamRunnerSignals, session_peer::SessionPeer,
        },
        session::session_repository::SessionEgress,
        test_support::{
            directory_fixtures::{
                PUBLISHER_SESSION, active_upstream, delivery_control, downstream_subscription,
                producer_with, register_downstream, table_with_upstream, track_key,
            },
            mock_session::{MockSubscribeUpdateHandler, UpdateDraft},
            relay_harness::{
                MockPublisher, MockPublisherObservers, Sent,
                fixtures::{
                    cached_object::{
                        arriving_object, datagram_object, insert_closed_group, stream_key,
                        stream_object,
                    },
                    location,
                    subscription::make_subscription,
                },
            },
            settle,
        },
    };

    const SUBSCRIBER_SESSION: SessionId = SessionId::new(2);
    const SUBSCRIPTION: u64 = 100;

    const FROM_START: FilterType = FilterType::AbsoluteStart {
        location: Location {
            group_id: 0,
            object_id: 0,
        },
    };

    struct Updated {
        table: Arc<InMemoryLocalPubSubDirectory>,
        cache_store: TrackCacheStore,
        signals: DownstreamRunnerSignals,
        verdict: Option<UpdateVerdict>,
    }

    impl Updated {
        fn control(&self) -> DeliveryControl {
            *self.signals.delivery_control_receiver.borrow()
        }

        fn closed_the_session(&self) -> bool {
            matches!(self.verdict, Some(UpdateVerdict::CloseSession(_)))
        }
    }

    fn subscription_with(control: DeliveryControl) -> Updated {
        let (table, upstream_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let cache_store = TrackCacheStore::new();
        insert_closed_group(&cache_store.get_or_create(&upstream_key), 3, &[0, 1]);
        let signals = register_downstream(
            &table,
            SUBSCRIBER_SESSION,
            SUBSCRIPTION,
            SessionPeer::Client,
            downstream_subscription(upstream_key, Some(location(1, 0))),
            control,
        )
        .unwrap();
        Updated {
            table: Arc::new(table),
            cache_store,
            signals,
            verdict: None,
        }
    }

    fn update(
        updated: &mut Updated,
        session_id: SessionId,
        handler: &MockSubscribeUpdateHandler,
    ) -> Option<PublishDoneReason> {
        let verdict = SubscribeUpdate.handle(
            DownstreamRequestKey::new(session_id, handler.subscription_request_id()),
            SessionPeer::Client,
            &updated.table,
            &updated.cache_store,
            handler,
        );
        let end = match &verdict {
            UpdateVerdict::EndSubscription(end) => Some(end.clone()),
            _ => None,
        };
        updated.verdict = Some(verdict);
        end
    }

    fn joining_location(updated: &Updated) -> Option<Location> {
        updated
            .table
            .get_downstream_subscription(DownstreamRequestKey::new(
                SUBSCRIBER_SESSION,
                SUBSCRIPTION,
            ))
            .unwrap()
            .joining_location
    }

    fn starting_at(location: Location) -> DeliveryControl {
        DeliveryControl::new(128, true, &FilterType::AbsoluteStart { location }, None)
    }

    #[tokio::test]
    async fn an_update_keeping_forward_on_waits_for_no_resume() {
        // Arrange: a subscription in Forward State 1 whose publisher is still
        // to be resumed
        let table = InMemoryLocalPubSubDirectory::new();
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer_with(ProducerState {
                on_demand: true,
                ..active_upstream(SubscriptionInitiator::Publisher)
            }),
        );
        let _signals = register_downstream(
            &table,
            SUBSCRIBER_SESSION,
            SUBSCRIPTION,
            SessionPeer::Client,
            downstream_subscription(track_key(), Some(location(1, 0))),
            delivery_control(true),
        )
        .unwrap();
        let table = Arc::new(table);
        let handler =
            MockSubscribeUpdateHandler::new(UpdateDraft::Draft18, SUBSCRIPTION, true, None);

        // Act
        let verdict = SubscribeUpdate.handle(
            DownstreamRequestKey::new(SUBSCRIBER_SESSION, SUBSCRIPTION),
            SessionPeer::Client,
            &table,
            &TrackCacheStore::new(),
            &handler,
        );

        // Assert
        assert!(matches!(verdict, UpdateVerdict::Done));
        let subscription = table
            .get_downstream_subscription(DownstreamRequestKey::new(
                SUBSCRIBER_SESSION,
                SUBSCRIPTION,
            ))
            .unwrap();
        assert_eq!(subscription.joining_location, Some(location(1, 0)));
    }

    #[tokio::test]
    async fn forward_off_reaches_the_egress_runner_of_the_subscription() {
        // Arrange
        let mut updated = subscription_with(delivery_control(true));
        let handler = MockSubscribeUpdateHandler::new(
            UpdateDraft::Draft14,
            SUBSCRIPTION,
            false,
            Some(FROM_START),
        );

        // Act
        update(&mut updated, SUBSCRIBER_SESSION, &handler);

        // Assert
        assert!(!updated.control().forward);
    }

    #[tokio::test]
    async fn subscriber_priority_reaches_the_egress_runner_of_the_subscription() {
        // Arrange
        let mut updated = subscription_with(delivery_control(true));
        let handler = MockSubscribeUpdateHandler::new(
            UpdateDraft::Draft14,
            SUBSCRIPTION,
            true,
            Some(FROM_START),
        )
        .with_subscriber_priority(7);

        // Act
        update(&mut updated, SUBSCRIBER_SESSION, &handler);

        // Assert
        assert_eq!(updated.control().subscriber_priority, 7);
        assert!(!updated.closed_the_session());
    }

    #[tokio::test]
    async fn end_group_reaches_the_egress_runner_of_the_subscription() {
        // Arrange
        let mut updated = subscription_with(delivery_control(true));
        let filter = FilterType::AbsoluteRange {
            location: location(0, 0),
            end_group: 3,
        };
        let handler =
            MockSubscribeUpdateHandler::new(UpdateDraft::Draft14, SUBSCRIPTION, true, Some(filter));

        // Act
        update(&mut updated, SUBSCRIBER_SESSION, &handler);

        // Assert
        assert_eq!(updated.control().end_group_exclusive, Some(4));
        assert!(!updated.closed_the_session());
    }

    #[tokio::test]
    async fn an_update_sets_the_delivery_timeout_and_one_without_it_keeps_it() {
        // (what the update carries, the timeout after it); 0 is no timeout
        let seconds = Duration::from_secs;
        let cases = [
            (Some(seconds(5)), Some(seconds(5))),
            (Some(Duration::ZERO), None),
            (None, Some(seconds(2))),
        ];
        for (carried, expected) in cases {
            // Arrange
            let control = delivery_control(true).with_delivery_timeout(Some(seconds(2)));
            let mut updated = subscription_with(control);
            let handler =
                MockSubscribeUpdateHandler::new(UpdateDraft::Draft14, SUBSCRIPTION, true, None)
                    .with_delivery_timeout(carried);

            // Act
            update(&mut updated, SUBSCRIBER_SESSION, &handler);

            // Assert
            assert_eq!(updated.control().delivery_timeout, expected, "{carried:?}");
        }
    }

    #[tokio::test]
    async fn a_draft14_update_moving_the_start_location_back_closes_the_session() {
        // Arrange
        let mut updated = subscription_with(starting_at(location(5, 0)));
        let earlier_start = FilterType::AbsoluteStart {
            location: location(4, 0),
        };
        let handler = MockSubscribeUpdateHandler::new(
            UpdateDraft::Draft14,
            SUBSCRIPTION,
            true,
            Some(earlier_start),
        );

        // Act
        update(&mut updated, SUBSCRIBER_SESSION, &handler);

        // Assert: draft-14 §9.10
        assert!(updated.closed_the_session());
        assert_eq!(updated.control().start, Some(location(5, 0)));
    }

    #[tokio::test]
    async fn a_draft14_update_moving_the_end_group_out_closes_the_session() {
        // Arrange
        let range = FilterType::AbsoluteRange {
            location: location(0, 0),
            end_group: 4,
        };
        let mut updated = subscription_with(DeliveryControl::new(128, true, &range, None));
        let handler = MockSubscribeUpdateHandler::new(
            UpdateDraft::Draft14,
            SUBSCRIPTION,
            true,
            Some(FROM_START),
        );

        // Act
        update(&mut updated, SUBSCRIBER_SESSION, &handler);

        // Assert: draft-14 §9.10
        assert!(updated.closed_the_session());
        assert_eq!(updated.control().end_group_exclusive, Some(5));
    }

    #[tokio::test]
    async fn a_draft18_update_moving_the_start_back_and_the_end_out_takes_the_new_range() {
        // Arrange
        let range = FilterType::AbsoluteRange {
            location: location(5, 0),
            end_group: 6,
        };
        let mut updated = subscription_with(DeliveryControl::new(128, true, &range, None));
        let wider = FilterType::AbsoluteStart {
            location: location(2, 0),
        };
        let handler =
            MockSubscribeUpdateHandler::new(UpdateDraft::Draft18, SUBSCRIPTION, true, Some(wider));

        // Act
        update(&mut updated, SUBSCRIBER_SESSION, &handler);

        // Assert: draft-18 §10.9.1
        assert!(!updated.closed_the_session());
        let control = updated.control();
        assert_eq!(
            (control.start, control.end_group_exclusive),
            (Some(location(2, 0)), None)
        );
        assert_eq!(control.largest_at_restart, Some(location(3, 1)));
    }

    #[tokio::test]
    async fn the_answer_to_a_widening_draft18_update_carries_the_largest_object() {
        // Arrange
        let mut updated = subscription_with(starting_at(location(5, 0)));
        let earlier_start = FilterType::AbsoluteStart {
            location: location(2, 0),
        };
        let handler = MockSubscribeUpdateHandler::new(
            UpdateDraft::Draft18,
            SUBSCRIPTION,
            true,
            Some(earlier_start),
        );

        // Act
        update(&mut updated, SUBSCRIBER_SESSION, &handler);

        // Assert: draft-18 §10.9.1, the subscriber FETCHes the gap up to it
        assert_eq!(*handler.answers.lock().unwrap(), vec![Some(location(3, 1))]);
    }

    #[tokio::test]
    async fn an_update_without_a_filter_keeps_the_range() {
        // Arrange
        let mut updated = subscription_with(starting_at(location(5, 0)));
        let handler =
            MockSubscribeUpdateHandler::new(UpdateDraft::Draft18, SUBSCRIPTION, false, None);

        // Act
        update(&mut updated, SUBSCRIBER_SESSION, &handler);

        // Assert: draft-18 §10.2.9
        let control = updated.control();
        assert_eq!(
            (control.forward, control.start),
            (false, Some(location(5, 0)))
        );
    }

    #[tokio::test]
    async fn an_update_answered_after_its_timeout_ends_the_subscription_with_update_failed() {
        // Arrange
        let mut updated = subscription_with(delivery_control(true));
        let handler = MockSubscribeUpdateHandler::new(
            UpdateDraft::Draft18TimedOut,
            SUBSCRIPTION,
            false,
            None,
        );

        // Act
        let end = update(&mut updated, SUBSCRIBER_SESSION, &handler);

        // Assert: draft-18 §10.9.1, and the failed update is not applied
        assert_eq!(end, Some(PublishDoneReason::update_failed()));
        assert!(updated.control().forward);
    }

    #[tokio::test]
    async fn update_from_another_session_leaves_the_subscription_forwarding() {
        // Arrange
        let mut updated = subscription_with(delivery_control(true));
        let handler = MockSubscribeUpdateHandler::new(
            UpdateDraft::Draft14,
            SUBSCRIPTION,
            false,
            Some(FROM_START),
        );

        // Act
        update(&mut updated, SessionId::new(3), &handler);

        // Assert
        assert!(updated.control().forward);
    }

    #[tokio::test]
    async fn forward_turned_on_moves_the_joining_location_to_the_largest_object_told() {
        // Arrange
        let mut updated = subscription_with(delivery_control(false));
        let handler =
            MockSubscribeUpdateHandler::new(UpdateDraft::Draft18, SUBSCRIPTION, true, None);

        // Act
        update(&mut updated, SUBSCRIBER_SESSION, &handler);

        // Assert: draft-18 §10.2.11 LARGEST_OBJECT, §5.1 Joining Location
        assert_eq!(*handler.answers.lock().unwrap(), vec![Some(location(3, 1))]);
        assert_eq!(joining_location(&updated), Some(location(3, 1)));
    }

    #[tokio::test]
    async fn forward_turned_on_without_telling_the_largest_object_keeps_the_joining_location() {
        // Arrange
        let mut updated = subscription_with(delivery_control(false));
        let handler = MockSubscribeUpdateHandler::new(
            UpdateDraft::Draft14,
            SUBSCRIPTION,
            true,
            Some(FROM_START),
        );

        // Act
        update(&mut updated, SUBSCRIBER_SESSION, &handler);

        // Assert: draft-14 §9.16.2 joins at the SUBSCRIBE_OK's Largest Location
        assert_eq!(*handler.answers.lock().unwrap(), vec![Some(location(3, 1))]);
        assert_eq!(joining_location(&updated), Some(location(1, 0)));
    }

    #[tokio::test]
    async fn an_update_keeping_forward_on_reports_the_largest_object_but_keeps_the_joining_location()
     {
        // Arrange
        let mut updated = subscription_with(delivery_control(true));
        let handler =
            MockSubscribeUpdateHandler::new(UpdateDraft::Draft18, SUBSCRIPTION, true, None);

        // Act
        update(&mut updated, SUBSCRIBER_SESSION, &handler);

        // Assert
        assert_eq!(*handler.answers.lock().unwrap(), vec![Some(location(3, 1))]);
        assert_eq!(joining_location(&updated), Some(location(1, 0)));
    }

    /// Stops the update in `ok`: it has read the Largest Object and is not
    /// applied yet.
    struct HeldAnswer {
        answer: MockSubscribeUpdateHandler,
        read: Mutex<Option<oneshot::Sender<()>>>,
        apply: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl SubscribeUpdateHandler for HeldAnswer {
        fn request_id(&self) -> u64 {
            self.answer.request_id()
        }

        fn subscription_request_id(&self) -> u64 {
            self.answer.subscription_request_id()
        }

        fn subscriber_priority(&self) -> u8 {
            self.answer.subscriber_priority()
        }

        fn forward(&self) -> bool {
            self.answer.forward()
        }

        fn filter(&self) -> Option<FilterType> {
            self.answer.filter()
        }

        fn delivery_timeout(&self) -> Option<Duration> {
            self.answer.delivery_timeout()
        }

        fn new_group_request(&self) -> Option<u64> {
            self.answer.new_group_request()
        }

        fn may_widen(&self) -> bool {
            self.answer.may_widen()
        }

        fn ok(&self, largest: Option<Location>) -> UpdateAnswer {
            self.read.lock().unwrap().take().unwrap().send(()).unwrap();
            self.apply.lock().unwrap().recv().unwrap();
            self.answer.ok(largest)
        }
    }

    /// The egress scheduler and send tasks of one draft-18 subscription to a
    /// track whose publisher is sending.
    struct LiveEgress {
        table: Arc<InMemoryLocalPubSubDirectory>,
        cache_store: Arc<TrackCacheStore>,
        cache: Arc<TrackCache>,
        observers: MockPublisherObservers,
    }

    fn draft18_update(forward: bool, filter: Option<FilterType>) -> MockSubscribeUpdateHandler {
        MockSubscribeUpdateHandler::new(UpdateDraft::Draft18, SUBSCRIPTION, forward, filter)
    }

    impl LiveEgress {
        async fn start(control: DeliveryControl) -> Self {
            let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
            let cache_store = Arc::new(TrackCacheStore::new());
            let cache = cache_store.get_or_create(&track_key);
            let signals = register_downstream(
                &table,
                SUBSCRIBER_SESSION,
                SUBSCRIPTION,
                SessionPeer::Client,
                downstream_subscription(track_key.clone(), None),
                control,
            )
            .unwrap();
            let (publisher, observers) = MockPublisher::channel();
            let (ready_sender, ready_receiver) = oneshot::channel();
            let runner = EgressRunner::new(
                track_key,
                cache.clone(),
                Downstream {
                    session_id: SUBSCRIBER_SESSION,
                    peer: SessionPeer::Client,
                    egress: SessionEgress {
                        publisher: Arc::new(publisher),
                        preemptible_streams: Arc::default(),
                        sending_bytes: Arc::default(),
                    },
                    subscription: make_subscription(FilterType::LargestObject),
                },
                ready_sender,
                signals,
            );
            // SUBSCRIBE_OK is written, so PUBLISH_DONE may follow.
            let (subscribe_ok_sender, subscribe_ok_receiver) = oneshot::channel();
            subscribe_ok_sender.send(()).unwrap();
            tokio::spawn(runner.run(subscribe_ok_receiver));
            ready_receiver.await.unwrap();
            Self {
                table: Arc::new(table),
                cache_store,
                cache,
                observers,
            }
        }

        async fn update(&self, handler: MockSubscribeUpdateHandler) {
            let verdict = SubscribeUpdate.handle(
                DownstreamRequestKey::new(SUBSCRIBER_SESSION, SUBSCRIPTION),
                SessionPeer::Client,
                &self.table,
                &self.cache_store,
                &handler,
            );
            assert!(matches!(verdict, UpdateVerdict::Done));
            settle().await;
        }

        /// Handles the update on another thread, as a session worker does next
        /// to the ingest tasks, and runs `ingest` between its read of the
        /// Largest Object and its apply. Returns the Largest Object told.
        async fn update_around(
            &self,
            answer: MockSubscribeUpdateHandler,
            ingest: impl FnOnce(),
        ) -> Vec<Option<Location>> {
            let answers = answer.answers.clone();
            let (read_sender, read_receiver) = oneshot::channel();
            let (apply_sender, apply_receiver) = std::sync::mpsc::channel();
            let handler = HeldAnswer {
                answer,
                read: Mutex::new(Some(read_sender)),
                apply: Mutex::new(apply_receiver),
            };
            let (table, cache_store) = (self.table.clone(), self.cache_store.clone());
            let runtime = tokio::runtime::Handle::current();
            let worker = std::thread::spawn(move || {
                let _runtime = runtime.enter();
                SubscribeUpdate.handle(
                    DownstreamRequestKey::new(SUBSCRIBER_SESSION, SUBSCRIPTION),
                    SessionPeer::Client,
                    &table,
                    &cache_store,
                    &handler,
                )
            });
            read_receiver.await.unwrap();
            ingest();
            settle().await;
            apply_sender.send(()).unwrap();
            assert!(matches!(worker.join().unwrap(), UpdateVerdict::Done));
            settle().await;
            answers.lock().unwrap().clone()
        }

        fn sent(&mut self) -> Vec<String> {
            std::iter::from_fn(|| self.observers.sent.try_recv().ok())
                .map(|sent| match sent {
                    Sent::Object(moqt::object::SubgroupPart::Header(start)) => {
                        format!("header {}", start.group_id)
                    }
                    Sent::Object(moqt::object::SubgroupPart::Object(object)) => {
                        format!("{}/{}", object.location.group_id, object.location.object_id)
                    }
                    Sent::Closed => "fin".to_string(),
                    Sent::Datagram(object) => format!(
                        "datagram {}/{}",
                        object.location.group_id, object.location.object_id
                    ),
                    other => format!("{other:?}"),
                })
                .collect()
        }
    }

    fn from_object(object_id: u64) -> FilterType {
        FilterType::AbsoluteStart {
            location: location(0, object_id),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_subgroup_that_ends_while_forward_is_turned_on_delivers_what_came_after_the_read() {
        // Arrange: object 0 arrives while the send task of its subgroup is held
        let mut egress = LiveEgress::start(delivery_control(true)).await;
        let open = egress.cache.open_subgroup(stream_key(0));
        settle().await;
        egress.update(draft18_update(false, None)).await;
        open.insert(stream_object(0, 0)).unwrap();
        settle().await;

        // Act: object 1 and the end of the subgroup arrive inside the update
        let told = egress
            .update_around(draft18_update(true, None), || {
                open.insert(stream_object(0, 1)).unwrap();
                open.finish();
            })
            .await;

        // Assert: object 1 is past the Largest Object the subscriber was told
        assert_eq!(told, [Some(location(0, 0))]);
        assert_eq!(egress.sent(), ["header 0", "0/1", "fin"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_start_moved_back_while_a_later_object_is_sent_delivers_what_came_after_the_read() {
        // Arrange: the subscription starts at object 2, ahead of the publisher
        let control = DeliveryControl::new(128, true, &from_object(2), None);
        let mut egress = LiveEgress::start(control).await;
        let open = egress.cache.open_subgroup(stream_key(0));
        open.insert(stream_object(0, 0)).unwrap();
        settle().await;

        // Act: objects 1 and 2 arrive inside the update
        let told = egress
            .update_around(draft18_update(true, Some(from_object(0))), || {
                open.insert(stream_object(0, 1)).unwrap();
                open.insert(stream_object(0, 2)).unwrap();
            })
            .await;
        open.finish();
        settle().await;

        // Assert: object 1 is past the Largest Object the subscriber was told
        assert_eq!(told, [Some(location(0, 0))]);
        assert_eq!(egress.sent(), ["header 0", "0/1", "0/2", "fin"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_start_moved_back_while_the_subgroup_ends_delivers_what_came_after_the_read() {
        // Arrange: the subscription starts at object 2, ahead of the publisher
        let control = DeliveryControl::new(128, true, &from_object(2), None);
        let mut egress = LiveEgress::start(control).await;
        let open = egress.cache.open_subgroup(stream_key(0));
        open.insert(stream_object(0, 0)).unwrap();
        settle().await;

        // Act: object 1 and the end of the subgroup arrive inside the update
        let told = egress
            .update_around(draft18_update(true, Some(from_object(0))), || {
                open.insert(stream_object(0, 1)).unwrap();
                open.finish();
            })
            .await;

        // Assert: object 1 is past the Largest Object the subscriber was told
        assert_eq!(told, [Some(location(0, 0))]);
        assert_eq!(egress.sent(), ["header 0", "0/1", "fin"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_group_that_opens_while_the_priority_is_changed_is_sent() {
        // Arrange
        let mut egress = LiveEgress::start(delivery_control(true)).await;
        let cache = egress.cache.clone();

        // Act: a whole group arrives inside the update
        egress
            .update_around(
                draft18_update(true, None).with_subscriber_priority(7),
                || {
                    let open = cache.open_subgroup(stream_key(0));
                    open.insert(stream_object(0, 0)).unwrap();
                    open.finish();
                },
            )
            .await;

        // Assert
        assert_eq!(egress.sent(), ["header 0", "0/0", "fin"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_priority_update_does_not_resend_evicted_groups_a_fetch_brought_back() {
        // Arrange: more groups than the scheduler remembers, the old ones
        // evicted, and then a FETCH brings groups 1 and 2 back
        let mut egress = LiveEgress::start(delivery_control(true)).await;
        for group_id in 0..1100 {
            insert_closed_group(&egress.cache, group_id, &[0]);
            settle().await;
            tokio::time::advance(Duration::from_secs(1)).await;
            egress.cache.evict(Duration::from_secs(60));
        }
        for group_id in 1..3 {
            egress.cache.insert(stream_object(group_id, 0)).unwrap();
        }
        settle().await;
        egress.sent();

        // Act
        let update = draft18_update(true, None).with_subscriber_priority(7);
        egress.update_around(update, || {}).await;

        // Assert
        assert_eq!(egress.sent(), [""; 0]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_priority_update_does_not_send_a_group_only_a_fetch_brought() {
        // Arrange: groups 0 and 2 arrived live, and a FETCH brought part of
        // group 1
        let mut egress = LiveEgress::start(delivery_control(true)).await;
        for group_id in [0, 2] {
            insert_closed_group(&egress.cache, group_id, &[0]);
        }
        for object_id in 0..2 {
            egress.cache.insert(stream_object(1, object_id)).unwrap();
        }
        settle().await;
        egress.sent();

        // Act
        let update = draft18_update(true, None).with_subscriber_priority(7);
        egress.update_around(update, || {}).await;

        // Assert
        assert_eq!(egress.sent(), [""; 0]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_start_moved_back_while_a_later_object_is_arriving_ends_without_a_fin() {
        // Arrange: the subscription starts at object 2, which is arriving
        let control = DeliveryControl::new(128, true, &from_object(2), None);
        let mut egress = LiveEgress::start(control).await;
        let cache = egress.cache.clone();
        let whole = cache.open_subgroup(stream_key(0));
        whole.insert(stream_object(0, 0)).unwrap();
        let other = cache.open_subgroup(stream_key(0));
        let object = stream_object(0, 2);
        let arriving = other.begin_object(arriving_object(0, 2), object.object.payload.len());
        settle().await;

        // Act: the start moves back, object 1 arrives, then object 2 completes
        let told = egress
            .update_around(draft18_update(true, Some(from_object(0))), || {})
            .await;
        whole.insert(stream_object(0, 1)).unwrap();
        settle().await;
        arriving.append(object.object.payload.clone());
        other.insert(object).unwrap();
        arriving.finish();
        settle().await;
        whole.finish();
        settle().await;

        // Assert: object 1 is past the Largest Object the subscriber was told
        // and can no longer go on the stream, so no FIN claims it
        assert_eq!(told, [Some(location(0, 0))]);
        let sent = egress.sent();
        assert!(!sent.contains(&"0/1".to_string()), "{sent:?}");
        assert_eq!(
            sent.last(),
            Some(&"Reset(InternalError)".to_string()),
            "{sent:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_start_moved_back_while_datagrams_arrive_delivers_what_came_after_the_read() {
        // Arrange: the subscription starts at object 2, ahead of the publisher
        let control = DeliveryControl::new(128, true, &from_object(2), None);
        let mut egress = LiveEgress::start(control).await;
        let cache = egress.cache.clone();
        let open = cache.open_subgroup(SubgroupKey::Datagram { group_id: 0 });
        open.insert(datagram_object(0, 0)).unwrap();
        settle().await;

        // Act: datagrams 1 and 2 arrive inside the update
        let told = egress
            .update_around(draft18_update(true, Some(from_object(0))), || {
                open.insert(datagram_object(0, 1)).unwrap();
                open.insert(datagram_object(0, 2)).unwrap();
            })
            .await;

        // Assert: datagram 1 is past the Largest Object the subscriber was told
        assert_eq!(told, [Some(location(0, 0))]);
        assert_eq!(egress.sent(), ["datagram 0/1", "datagram 0/2"]);
    }

    #[tokio::test(start_paused = true)]
    async fn datagrams_arriving_while_forward_is_turned_on_are_delivered() {
        // Arrange: datagram 0 arrives while the send task of its group is held
        let mut egress = LiveEgress::start(delivery_control(true)).await;
        let cache = egress.cache.clone();
        let open = cache.open_subgroup(SubgroupKey::Datagram { group_id: 0 });
        settle().await;
        egress.update(draft18_update(false, None)).await;
        open.insert(datagram_object(0, 0)).unwrap();
        settle().await;

        // Act: datagram 1 arrives inside the update
        let told = egress
            .update_around(draft18_update(true, None), || {
                open.insert(datagram_object(0, 1)).unwrap();
            })
            .await;

        // Assert: datagram 1 is past the Largest Object the subscriber was told
        assert_eq!(told, [Some(location(0, 0))]);
        assert_eq!(egress.sent(), ["datagram 0/1"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_publisher_leaving_inside_an_update_loses_nothing_and_ends_the_subscription() {
        // Arrange: the subscription starts at object 2, ahead of the publisher
        let control = DeliveryControl::new(128, true, &from_object(2), None);
        let mut egress = LiveEgress::start(control).await;
        let open = egress.cache.open_subgroup(stream_key(0));
        open.insert(stream_object(0, 0)).unwrap();
        settle().await;
        let table = egress.table.clone();

        // Act: object 1 arrives and the publisher leaves inside the update
        egress
            .update_around(draft18_update(true, Some(from_object(0))), || {
                open.insert(stream_object(0, 1)).unwrap();
                open.finish();
                table.remove_session(PUBLISHER_SESSION);
            })
            .await;

        // Assert
        assert_eq!(egress.sent(), ["header 0", "0/1", "fin"]);
        let done = egress.observers.publish_done.try_recv().unwrap();
        assert_eq!(done.stream_count, 1);
    }
}

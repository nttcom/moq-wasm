use std::collections::HashMap;

use moqt::fetch::FetchParams;
use tokio::task::{AbortHandle, JoinSet};
use tracing::{Instrument, Span};

use crate::modules::{
    control_plane::sequences::{
        subscribe::{PendingSubscribe, SubscribeWait, WaitEnd},
        subscribe_update::ResumingUpdate,
    },
    directory::publisher_search::CreationFailure,
    domain::session_id::SessionId,
    session::handler::{fetch::FetchHandler, subscribe_update::SubscribeUpdateHandler},
};

pub(super) enum FollowUp {
    /// draft-18 §10.12.2: a Joining FETCH of a Pending subscription waits
    /// until the subscription is established or the request ends.
    JoiningFetch(Box<dyn FetchHandler>, Span),
    Update(Box<dyn SubscribeUpdateHandler>, Span),
}

impl FollowUp {
    pub(super) fn subscribe_request_id(&self) -> Option<u64> {
        match self {
            Self::JoiningFetch(handler, _) => match handler.fetch_params() {
                FetchParams::RelativeJoining {
                    joining_request_id, ..
                }
                | FetchParams::AbsoluteJoining {
                    joining_request_id, ..
                } => Some(joining_request_id),
                FetchParams::Standalone { .. } => None,
            },
            Self::Update(handler, _) => Some(handler.subscription_request_id()),
        }
    }
}

/// A request whose answer waits.
pub(super) enum HeldRequest {
    Subscribe(PendingSubscribe),
    Update(Box<dyn SubscribeUpdateHandler>, ResumingUpdate),
}

impl HeldRequest {
    /// The Request ID of the subscription the request is, or is about.
    fn subscribe_request_id(&self) -> u64 {
        match self {
            Self::Subscribe(subscribe) => subscribe.request_id(),
            Self::Update(handler, _) => handler.subscription_request_id(),
        }
    }
}

pub(super) struct Pending {
    pub(super) held: HeldRequest,
    pub(super) span: Span,
    pub(super) follow_ups: Vec<FollowUp>,
    wait: AbortHandle,
}

#[derive(Default)]
pub(super) struct PendingSubscribes {
    by_request: HashMap<u64, Pending>,
    waits: JoinSet<(u64, WaitEnd)>,
}

impl PendingSubscribes {
    pub(super) fn wait(
        &mut self,
        held: HeldRequest,
        wait: Box<SubscribeWait>,
        span: Span,
        follow_ups: Vec<FollowUp>,
    ) {
        let request_id = held.subscribe_request_id();
        let wait = self
            .waits
            .spawn(async move { (request_id, wait.run().await) }.instrument(span.clone()));
        self.by_request.insert(
            request_id,
            Pending {
                held,
                span,
                follow_ups,
                wait,
            },
        );
    }

    pub(super) fn hold(&mut self, follow_up: FollowUp) -> Option<FollowUp> {
        let Some(pending) = follow_up
            .subscribe_request_id()
            .and_then(|request_id| self.by_request.get_mut(&request_id))
        else {
            return Some(follow_up);
        };
        pending.follow_ups.push(follow_up);
        None
    }

    /// Takes out the SUBSCRIBE `request_id` still waiting to be answered.
    pub(super) fn take_subscribe(&mut self, request_id: u64) -> Option<Pending> {
        self.take_if(request_id, |held| matches!(held, HeldRequest::Subscribe(_)))
    }

    /// Takes out the unanswered update of the subscription `request_id`.
    pub(super) fn take_update(&mut self, request_id: u64) -> Option<Pending> {
        self.take_if(request_id, |held| matches!(held, HeldRequest::Update(..)))
    }

    fn take_if(&mut self, request_id: u64, wanted: fn(&HeldRequest) -> bool) -> Option<Pending> {
        if !wanted(&self.by_request.get(&request_id)?.held) {
            return None;
        }
        let pending = self.by_request.remove(&request_id)?;
        pending.wait.abort();
        Some(pending)
    }

    pub(super) fn take_all(&mut self) -> Vec<Pending> {
        self.waits.abort_all();
        self.by_request
            .drain()
            .map(|(_, pending)| pending)
            .collect()
    }

    /// Drops a held Joining FETCH `request_id`; returns whether one was
    /// waiting for its subscription.
    pub(super) fn cancel_joining_fetch(&mut self, request_id: u64) -> bool {
        let mut cancelled = false;
        for pending in self.by_request.values_mut() {
            pending.follow_ups.retain(|follow_up| match follow_up {
                FollowUp::JoiningFetch(handler, _) if handler.request_id() == request_id => {
                    cancelled = true;
                    false
                }
                _ => true,
            });
        }
        cancelled
    }

    pub(super) async fn next_wait_end(
        &mut self,
        session_id: SessionId,
    ) -> Option<(Pending, WaitEnd)> {
        loop {
            let (request_id, end) = match self.waits.join_next().await? {
                Ok(ended) => ended,
                Err(error) if error.is_cancelled() => continue,
                Err(error) => {
                    let Some((&request_id, _)) = self
                        .by_request
                        .iter()
                        .find(|(_, pending)| pending.wait.id() == error.id())
                    else {
                        continue;
                    };
                    tracing::error!(session_id = session_id.as_u64(), request_id, %error, "SUBSCRIBE wait panicked");
                    (
                        request_id,
                        WaitEnd::Failed(CreationFailure::lookup_failed()),
                    )
                }
            };
            // An update waits under its subscription's Request ID, so a key
            // does come back, but only once the wait before it was joined
            // here. A wait dropped by UNSUBSCRIBE is never followed by one:
            // the updates of a removed subscription wait for nothing.
            if let Some(pending) = self.by_request.remove(&request_id) {
                return Some((pending, end));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use moqt::RequestErrorCode;

    use super::*;
    use crate::modules::test_support::ns;
    use crate::modules::{
        control_plane::{
            relay_context::RelayContext,
            sequences::subscribe::{Subscribe, SubscribeStep},
        },
        domain::request_key::DownstreamRequestKey,
        domain::track_key::TrackKey,
        test_support::{
            in_memory_route_registry::InMemoryRouteRegistry,
            mock_session::{MockSubscribeHandler, detached_session_repository},
            running_session_workers::RunningSessionWorkers,
            scripted_session::{ScriptedPeer, Sent, SubscribeAnswer},
            stub_route_registry::{PublisherLookup, StubRouteRegistry},
        },
    };

    const PUBLISHER: SessionId = SessionId::new(1);
    const SUBSCRIBER: SessionId = SessionId::new(2);

    fn track() -> TrackKey {
        TrackKey::new(ns("ns"), "track")
    }

    /// Lets the relay run until it waits for the test; the paused clock
    /// moves on only then.
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    async fn subscribe_waiting_for_its_publisher()
    -> (RunningSessionWorkers, ScriptedPeer, ScriptedPeer, u64) {
        let workers = RunningSessionWorkers::start();
        let publisher = workers.connect(PUBLISHER).await;
        let subscriber = workers.connect(SUBSCRIBER).await;
        publisher.publish_namespace("ns");
        settle().await;
        let subscribe_id = subscriber.subscribe(&track());
        settle().await;
        assert_eq!(publisher.pending_subscribes().len(), 1);
        assert_eq!(subscriber.sent(), vec![]);
        (workers, publisher, subscriber, subscribe_id)
    }

    fn accept_upstream(publisher: &ScriptedPeer) -> u64 {
        let [upstream_id] = publisher.pending_subscribes()[..] else {
            panic!("expected one upstream SUBSCRIBE");
        };
        publisher.answer_subscribe(upstream_id, SubscribeAnswer::Accept);
        upstream_id
    }

    #[tokio::test(start_paused = true)]
    async fn a_subscribe_retries_without_resubscribing_a_publisher_still_asked() {
        // Arrange: two exact publishers serve the track, and the subscriber's
        // worker is held on another route call while the first publisher leaves
        let route_registry = Arc::new(InMemoryRouteRegistry::default());
        let workers = RunningSessionWorkers::start_with_route_registry(route_registry.clone());
        let first = workers.connect(PUBLISHER).await;
        let second = workers.connect(SessionId::new(3)).await;
        let subscriber = workers.connect(SUBSCRIBER).await;
        first.publish_namespace("ns");
        second.publish_namespace("ns");
        settle().await;
        let subscribe_id = subscriber.subscribe(&track());
        settle().await;
        let [first_upstream] = first.pending_subscribes()[..] else {
            panic!("expected one upstream SUBSCRIBE to the first publisher");
        };
        let [second_upstream] = second.pending_subscribes()[..] else {
            panic!("expected one upstream SUBSCRIBE to the second publisher");
        };
        let held = route_registry.hold_next_route_call();
        subscriber.publish_namespace("other");
        settle().await;

        // Act: the first publisher feeds the creation and then leaves while
        // the second publisher's exact-match SUBSCRIBE is still unanswered
        first.answer_subscribe(first_upstream, SubscribeAnswer::Accept);
        settle().await;
        first.publish_done(first_upstream);
        settle().await;
        held.notify_one();
        settle().await;
        second.answer_subscribe(second_upstream, SubscribeAnswer::Accept);
        settle().await;

        // Assert: the second publisher was asked once and its answer served
        // the subscriber
        assert_eq!(
            second
                .sent()
                .iter()
                .filter(|sent| matches!(sent, Sent::Subscribe { .. }))
                .count(),
            1
        );
        assert!(
            subscriber.sent().contains(&Sent::SubscribeOk {
                request_id: subscribe_id
            }),
            "{:?}",
            subscriber.sent()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_lookup_panic_during_track_creation_releases_the_track() {
        assert_lookup_failure(false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_lookup_panic_during_rendezvous_ends_the_wait() {
        assert_lookup_failure(true).await;
    }

    async fn assert_lookup_failure(rendezvous: bool) {
        // Arrange: the registry panics on a client lookup.
        let workers = RunningSessionWorkers::start_with_route_registry(Arc::new(
            StubRouteRegistry::new(PublisherLookup::Panics),
        ));
        let subscriber = workers.connect(SUBSCRIBER).await;

        // Act
        let request_id = if rendezvous {
            subscriber.subscribe_awaiting(&track(), Duration::from_secs(2))
        } else {
            subscriber.subscribe(&track())
        };
        settle().await;

        // Assert
        assert_eq!(
            subscriber.sent(),
            vec![Sent::SubscribeError {
                request_id,
                code: RequestErrorCode::InternalError,
            }]
        );
        assert!(!workers.local_pub_sub_directory.has_track(&track()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_subscribe_waiting_for_its_publisher_holds_back_no_later_request_of_its_session() {
        // Arrange
        let (_workers, publisher, subscriber, subscribe_id) =
            subscribe_waiting_for_its_publisher().await;

        // Act
        subscriber.publish_namespace("other");
        settle().await;
        let while_waiting = subscriber.sent();
        accept_upstream(&publisher);
        settle().await;

        // Assert: the later request is answered first, the SUBSCRIBE once its publisher answers
        assert_eq!(
            while_waiting,
            vec![Sent::PublishNamespaceOk {
                request_id: subscribe_id + 2,
                track_namespace: "other".to_string(),
            }]
        );
        assert_eq!(
            subscriber.sent()[1..],
            [Sent::SubscribeOk {
                request_id: subscribe_id
            }]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_unsubscribed_waiting_subscribe_is_left_unanswered_and_its_upstream_released() {
        // Arrange
        let (workers, publisher, subscriber, subscribe_id) =
            subscribe_waiting_for_its_publisher().await;

        // Act
        subscriber.unsubscribe(subscribe_id);
        settle().await;
        let upstream_id = accept_upstream(&publisher);
        settle().await;

        // Assert: the late SUBSCRIBE_OK finds no track and is unsubscribed
        assert_eq!(subscriber.sent(), vec![]);
        assert!(publisher.sent().contains(&Sent::Unsubscribe {
            request_id: upstream_id
        }));
        assert!(workers.local_pub_sub_directory.upstream_tracks.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_subscriber_leaving_while_its_subscribe_waits_releases_the_upstream() {
        // Arrange
        let (workers, publisher, subscriber, _subscribe_id) =
            subscribe_waiting_for_its_publisher().await;

        // Act
        subscriber.disconnect();
        settle().await;
        let upstream_id = accept_upstream(&publisher);
        settle().await;

        // Assert
        assert!(publisher.sent().contains(&Sent::Unsubscribe {
            request_id: upstream_id
        }));
        assert!(workers.local_pub_sub_directory.upstream_tracks.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn the_creator_cancelling_leaves_the_creation_to_the_subscribers_still_waiting() {
        // Arrange: the second subscriber waits for the creation the first started
        let (workers, publisher, creator, creator_subscribe) =
            subscribe_waiting_for_its_publisher().await;
        let joiner = workers.connect(SessionId::new(3)).await;
        let joiner_subscribe = joiner.subscribe(&track());
        settle().await;

        // Act
        creator.unsubscribe(creator_subscribe);
        settle().await;
        let upstream_id = accept_upstream(&publisher);
        settle().await;

        // Assert: one upstream SUBSCRIBE serves the joiner and stays
        assert_eq!(creator.sent(), vec![]);
        assert_eq!(
            joiner.sent(),
            vec![Sent::SubscribeOk {
                request_id: joiner_subscribe
            }]
        );
        assert!(!publisher.sent().contains(&Sent::Unsubscribe {
            request_id: upstream_id
        }));
    }

    #[tokio::test(start_paused = true)]
    async fn a_fetch_cancel_drops_a_held_joining_fetch_without_an_answer() {
        // Arrange
        let (_workers, publisher, subscriber, subscribe_id) =
            subscribe_waiting_for_its_publisher().await;
        let fetch_id = subscriber.joining_fetch(subscribe_id);
        settle().await;

        // Act
        subscriber.fetch_cancel(fetch_id);
        settle().await;
        accept_upstream(&publisher);
        settle().await;

        // Assert
        assert_eq!(
            subscriber.sent(),
            vec![Sent::SubscribeOk {
                request_id: subscribe_id
            }]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn requests_about_a_waiting_subscribe_are_handled_after_its_answer_in_arrival_order() {
        // Arrange
        let (workers, publisher, subscriber, subscribe_id) =
            subscribe_waiting_for_its_publisher().await;

        // Act: Forward turned off, a Joining FETCH, Forward turned on again
        subscriber.update_forward(subscribe_id, false);
        let fetch_id = subscriber.joining_fetch(subscribe_id);
        subscriber.update_forward(subscribe_id, true);
        settle().await;
        let while_waiting = subscriber.sent();
        accept_upstream(&publisher);
        settle().await;

        // Assert: the FETCH found the subscription (draft-18 §10.12.2) and
        // the last update is the one in force
        assert_eq!(while_waiting, vec![]);
        assert_eq!(
            subscriber.sent(),
            vec![
                Sent::SubscribeOk {
                    request_id: subscribe_id
                },
                Sent::FetchError {
                    request_id: fetch_id,
                    code: RequestErrorCode::InvalidRange,
                },
            ]
        );
        let delivery = workers
            .local_pub_sub_directory
            .downstream_delivery_control(DownstreamRequestKey::new(SUBSCRIBER, subscribe_id))
            .unwrap();
        assert!(delivery.forward);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_that_ended_as_its_subscribe_was_taken_out_is_not_resumed() {
        // Arrange: a hold whose wait has ended, not yet seen by the worker
        let ctx = RelayContext::for_test(std::sync::Arc::new(tokio::sync::Mutex::new(
            detached_session_repository(),
        )));
        let handler = MockSubscribeHandler {
            rendezvous_timeout: Some(Duration::from_millis(100)),
            ..MockSubscribeHandler::default()
        };
        let SubscribeStep::Waiting(subscribe, wait) = Subscribe
            .begin(&ctx, SUBSCRIBER, Box::new(handler.clone()))
            .await
        else {
            panic!("the SUBSCRIBE should be held for a publisher");
        };
        let request_id = subscribe.request_id();
        let mut pending = PendingSubscribes::default();
        pending.wait(
            HeldRequest::Subscribe(subscribe),
            wait,
            Span::none(),
            Vec::new(),
        );
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Act
        let taken = pending.take_subscribe(request_id);
        let resumed = pending.next_wait_end(SUBSCRIBER).await;

        // Assert
        assert!(taken.is_some());
        assert!(resumed.is_none());
    }
}

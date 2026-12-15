use std::collections::HashMap;

use moqt::fetch::FetchParams;
use tokio::task::{AbortHandle, JoinSet};
use tracing::{Instrument, Span};

use crate::modules::{
    control_plane::sequences::subscribe::{PendingSubscribe, SubscribeWait, WaitEnd},
    directory::track::CreationFailure,
    domain::session_id::SessionId,
    session::handler::{fetch::FetchHandler, subscribe_update::SubscribeUpdateHandler},
};

/// A request about a SUBSCRIBE that came while the SUBSCRIBE was pending,
/// with the span of its event.
pub(super) enum FollowUp {
    /// draft-18 §10.12.2: a Joining FETCH of a Pending subscription waits
    /// until the subscription is established or the request ends.
    JoiningFetch(Box<dyn FetchHandler>, Span),
    /// Applied once the subscription is established, as when the worker
    /// handled the SUBSCRIBE before reading it (draft-18 §10.9).
    Update(Box<dyn SubscribeUpdateHandler>, Span),
}

impl FollowUp {
    /// The SUBSCRIBE a FETCH or an update is about; `None` for a Standalone
    /// FETCH.
    fn subscribe_request_id(&self) -> Option<u64> {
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

/// A SUBSCRIBE of the session waiting off the worker, with the requests
/// about it that wait for its answer, in arrival order.
pub(super) struct Pending {
    pub(super) subscribe: PendingSubscribe,
    /// The span of the SUBSCRIBE's event, which its every step runs in.
    pub(super) span: Span,
    pub(super) follow_ups: Vec<FollowUp>,
    wait: AbortHandle,
}

/// One session's SUBSCRIBEs between their receipt and their answer, by
/// Request ID, and the waits they run off the worker. Only the session's
/// worker adds and takes them, so whether a SUBSCRIBE is pending cannot
/// change between a check and what the worker does about it.
#[derive(Default)]
pub(super) struct PendingSubscribes {
    by_request: HashMap<u64, Pending>,
    waits: JoinSet<(u64, WaitEnd)>,
}

impl PendingSubscribes {
    /// Keeps `subscribe` pending while `wait` runs, in `span`.
    pub(super) fn wait(
        &mut self,
        subscribe: PendingSubscribe,
        wait: Box<SubscribeWait>,
        span: Span,
        follow_ups: Vec<FollowUp>,
    ) {
        let request_id = subscribe.request_id();
        let wait = self
            .waits
            .spawn(async move { (request_id, wait.run().await) }.instrument(span.clone()));
        self.by_request.insert(
            request_id,
            Pending {
                subscribe,
                span,
                follow_ups,
                wait,
            },
        );
    }

    /// Holds `follow_up` when the SUBSCRIBE it is about is pending;
    /// otherwise hands it back to be handled now.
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

    /// Takes the SUBSCRIBE `request_id` out of the pending ones and stops its
    /// wait.
    pub(super) fn take(&mut self, request_id: u64) -> Option<Pending> {
        let pending = self.by_request.remove(&request_id)?;
        pending.wait.abort();
        Some(pending)
    }

    /// Takes out every pending SUBSCRIBE and stops their waits.
    pub(super) fn take_all(&mut self) -> Vec<Pending> {
        self.waits.abort_all();
        self.by_request
            .drain()
            .map(|(_, pending)| pending)
            .collect()
    }

    /// The next pending SUBSCRIBE whose wait ended, taken out with how it
    /// ended. `None` while no wait runs. Cancel safe.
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
                    tracing::error!(session_id, request_id, %error, "SUBSCRIBE wait panicked");
                    (
                        request_id,
                        WaitEnd::Failed(CreationFailure::lookup_failed()),
                    )
                }
            };
            // A wait that ended as its SUBSCRIBE was taken out finds nothing
            // under its Request ID: moqt never hands the relay a Request ID twice.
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
        domain::track_key::TrackKey,
        test_support::{
            in_memory_route_registry::InMemoryRouteRegistry,
            mock_session::{MockSubscribeHandler, detached_session_repository},
            running_session_workers::RunningSessionWorkers,
            scripted_session::{ScriptedPeer, Sent, SubscribeAnswer},
            stub_route_registry::{PublisherLookup, StubRouteRegistry},
        },
    };

    const PUBLISHER: SessionId = 1;
    const SUBSCRIBER: SessionId = 2;

    fn track() -> TrackKey {
        TrackKey::new(ns("ns"), "track")
    }

    /// Lets the relay run until it waits for the test; the paused clock
    /// moves on only then.
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    async fn connect(workers: &RunningSessionWorkers, session_id: SessionId) -> ScriptedPeer {
        let (new_session, peer) = ScriptedPeer::new_session(session_id);
        workers.repo.lock().await.add(new_session);
        peer
    }

    /// The relay with a publisher of `ns` and a subscriber whose SUBSCRIBE
    /// of `track()` waits for the publisher's answer; returns the
    /// SUBSCRIBE's Request ID.
    async fn subscribe_waiting_for_its_publisher()
    -> (RunningSessionWorkers, ScriptedPeer, ScriptedPeer, u64) {
        let workers = RunningSessionWorkers::start();
        let publisher = connect(&workers, PUBLISHER).await;
        let subscriber = connect(&workers, SUBSCRIBER).await;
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
        let first = connect(&workers, PUBLISHER).await;
        let second = connect(&workers, 3).await;
        let subscriber = connect(&workers, SUBSCRIBER).await;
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
        let subscriber = connect(&workers, SUBSCRIBER).await;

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
        let joiner = connect(&workers, 3).await;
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
            .downstream_delivery_control(SUBSCRIBER, subscribe_id)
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
        let SubscribeStep::Waiting(subscribe, wait) = Subscribe::default()
            .begin(&ctx, SUBSCRIBER, Box::new(handler.clone()))
            .await
        else {
            panic!("the SUBSCRIBE should be held for a publisher");
        };
        let request_id = subscribe.request_id();
        let mut pending = PendingSubscribes::default();
        pending.wait(subscribe, wait, Span::none(), Vec::new());
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Act
        let taken = pending.take(request_id);
        let resumed = pending.next_wait_end(SUBSCRIBER).await;

        // Assert
        assert!(taken.is_some());
        assert!(resumed.is_none());
    }
}

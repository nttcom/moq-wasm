use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use tokio::sync::Notify;

use crate::modules::moqt::names::FullTrackName;
use crate::{
    SessionEvent,
    modules::moqt::control_plane::{enums::RequestId, error_codes::RequestErrorCode},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubscriptionRequest {
    Subscribe,
    Publish,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Role {
    Publisher,
    Subscriber,
}

impl Role {
    fn of(request: SubscriptionRequest) -> Self {
        match request {
            SubscriptionRequest::Subscribe => Role::Subscriber,
            SubscriptionRequest::Publish => Role::Publisher,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Standing {
    AwaitingSubscribeOk,
    Held,
}

#[derive(Debug, Default)]
struct Holders {
    requests: BTreeMap<RequestId, (SubscriptionRequest, Standing)>,
}

impl Holders {
    fn has(&self, kind: SubscriptionRequest) -> bool {
        self.requests.values().any(|(request, _)| *request == kind)
    }

    fn has_other_than(&self, kind: SubscriptionRequest) -> bool {
        self.requests.values().any(|(request, _)| *request != kind)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SameKind {
    Accepted,
    Deferred,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Admission {
    Admitted,
    Duplicate,
    Replaces(Vec<RequestId>),
    Waiting,
}

#[derive(Debug, Default)]
pub(crate) struct TrackSubscriptions {
    holders: HashMap<(Role, FullTrackName), Holders>,
    tracks: HashMap<RequestId, (Role, FullTrackName)>,
    /// Tracks a migration is about to send a request for on this connection,
    /// by the logical id of that request; an incoming request of the same role
    /// is refused meanwhile, except a draft-23 SUBSCRIBE: it survives the
    /// crossing whether the PUBLISH is sent or not.
    reserved: HashMap<RequestId, (Role, FullTrackName)>,
    released: Arc<Notify>,
    /// draft-23 §3.1 lets a SUBSCRIBE and a PUBLISH of a track coexist.
    concurrent: bool,
}

impl TrackSubscriptions {
    /// Follows draft-23, where the SUBSCRIBE of a crossing is the survivor:
    /// its subscriber declines the PUBLISH and its publisher serves the
    /// SUBSCRIBE.
    pub(crate) fn concurrent() -> Self {
        Self {
            concurrent: true,
            ..Self::default()
        }
    }

    /// Reserves `track` for the request `request` that a migration will send
    /// for the request with the logical id `logical_id`.
    pub(crate) fn reserve(
        &mut self,
        logical_id: RequestId,
        request: SubscriptionRequest,
        track: FullTrackName,
    ) {
        self.reserved.insert(logical_id, (Role::of(request), track));
    }

    /// Releases the reservation made for `logical_id`, if any. A track stays
    /// reserved while another request still reserves it.
    pub(crate) fn release(&mut self, logical_id: RequestId) {
        self.reserved.remove(&logical_id);
    }

    pub(crate) fn sent(
        &mut self,
        request: SubscriptionRequest,
        request_id: RequestId,
        track: FullTrackName,
    ) -> bool {
        let (role, standing) = match request {
            SubscriptionRequest::Subscribe => (Role::Subscriber, Standing::AwaitingSubscribeOk),
            SubscriptionRequest::Publish => (Role::Publisher, Standing::Held),
        };
        let key = (role, track);
        if self
            .holders
            .get(&key)
            .is_some_and(|holders| holders.has_other_than(request))
        {
            return false;
        }
        self.hold(request, request_id, key, standing);
        true
    }

    pub(crate) fn received(
        &mut self,
        request: SubscriptionRequest,
        request_id: RequestId,
        track: FullTrackName,
        same_kind: SameKind,
    ) -> Admission {
        let role = match request {
            SubscriptionRequest::Subscribe => Role::Publisher,
            SubscriptionRequest::Publish => Role::Subscriber,
        };
        let key = (role, track);
        // Of a draft-23 crossing the SUBSCRIBE survives, so the peer declines
        // our PUBLISH, even one it reads before this refusal would reach it:
        // refusing its SUBSCRIBE too would leave neither.
        let survives_crossing = self.concurrent && request == SubscriptionRequest::Subscribe;
        if !survives_crossing && self.reserved.values().any(|reserved| *reserved == key) {
            return Admission::Duplicate;
        }
        let admission = match self.holders.get(&key) {
            // Our own SUBSCRIBE, or the PUBLISH we serve beside the peer's.
            Some(holders) if holders.has_other_than(request) && !self.concurrent => {
                if request == SubscriptionRequest::Subscribe
                    || holders
                        .requests
                        .values()
                        .any(|(_, standing)| *standing == Standing::Held)
                {
                    return Admission::Duplicate;
                }
                let replaced: Vec<RequestId> = holders.requests.keys().copied().collect();
                self.holders.remove(&key);
                for subscribe_id in &replaced {
                    self.tracks.remove(subscribe_id);
                }
                Admission::Replaces(replaced)
            }
            Some(holders)
                if request == SubscriptionRequest::Publish && holders.has_other_than(request) =>
            {
                return Admission::Duplicate;
            }
            Some(holders) if holders.has(request) && same_kind == SameKind::Deferred => {
                return Admission::Waiting;
            }
            _ => Admission::Admitted,
        };
        self.hold(request, request_id, key, Standing::Held);
        admission
    }

    pub(crate) fn released(&self) -> Arc<Notify> {
        self.released.clone()
    }

    pub(crate) fn holds(&self, request_id: RequestId) -> bool {
        self.tracks.contains_key(&request_id)
    }

    /// Returns whether the answer still counts. A crossing PUBLISH can
    /// replace a pending SUBSCRIBE before either an OK or a refusal arrives.
    pub(crate) fn subscribe_answered(&mut self, request_id: RequestId, accepted: bool) -> bool {
        if !accepted {
            return self.ended(request_id);
        }
        let Some(key) = self.tracks.get(&request_id) else {
            return false;
        };
        let Some(standing) = self
            .holders
            .get_mut(key)
            .and_then(|holders| holders.requests.get_mut(&request_id))
        else {
            return false;
        };
        standing.1 = Standing::Held;
        true
    }

    /// Returns true only the first time a live subscription ends.
    pub(crate) fn ended(&mut self, request_id: RequestId) -> bool {
        let Some(key) = self.tracks.remove(&request_id) else {
            return false;
        };
        let mut freed = false;
        if let Some(holders) = self.holders.get_mut(&key) {
            holders.requests.remove(&request_id);
            if holders.requests.is_empty() {
                self.holders.remove(&key);
                freed = true;
            }
        }
        if freed {
            self.released.notify_waiters();
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn clear(&mut self) {
        *self = Self {
            concurrent: self.concurrent,
            ..Self::default()
        };
    }

    fn hold(
        &mut self,
        request: SubscriptionRequest,
        request_id: RequestId,
        key: (Role, FullTrackName),
        standing: Standing,
    ) {
        self.tracks.insert(request_id, key.clone());
        self.holders
            .entry(key)
            .or_default()
            .requests
            .insert(request_id, (request, standing));
    }
}

pub(crate) fn log_withdrawn(request_id: RequestId, track: &FullTrackName) {
    let (track_namespace, track_name) = track;
    tracing::info!(
        request_id,
        %track_namespace,
        %track_name,
        "SUBSCRIBE withdrawn for a PUBLISH of its track"
    );
}

/// The reason phrase of a refused duplicate. draft-23 has no
/// DUPLICATE_SUBSCRIPTION, so it also tells a declined PUBLISH from another
/// NOT_SUPPORTED.
pub(crate) const DUPLICATE_REASON: &str = "duplicate subscription";

pub(crate) async fn refuse_duplicate(event: SessionEvent) {
    let code = RequestErrorCode::DuplicateSubscription;
    let reason = DUPLICATE_REASON.to_string();
    let refused = match event {
        SessionEvent::Subscribe(handler) => handler.error(code, reason).await,
        SessionEvent::Publish(handler) => handler.error(code, reason).await,
        // `TrackSubscriptions` only judges the requests that start a subscription.
        event => unreachable!("{event:?} starts no subscription"),
    };
    if let Err(error) = refused {
        tracing::debug!(%error, "could not refuse a duplicate subscription");
    }
}

#[cfg(test)]
mod tests {
    use super::{Admission, FullTrackName, SameKind, SubscriptionRequest, TrackSubscriptions};
    use crate::modules::moqt::names::{TrackName, TrackNamespace};

    fn track(name: &str) -> FullTrackName {
        (TrackNamespace::from(["ns"]), TrackName::from(name))
    }

    #[test]
    fn a_publish_replaces_the_subscribes_of_its_track_until_subscribe_ok() {
        // Arrange
        let mut pending = TrackSubscriptions::default();
        pending.sent(SubscriptionRequest::Subscribe, 0, track("a"));
        pending.sent(SubscriptionRequest::Subscribe, 2, track("a"));
        let mut answered = TrackSubscriptions::default();
        answered.sent(SubscriptionRequest::Subscribe, 0, track("a"));
        answered.subscribe_answered(0, true);
        answered.sent(SubscriptionRequest::Subscribe, 2, track("a"));

        // Act
        let while_pending = pending.received(
            SubscriptionRequest::Publish,
            1,
            track("a"),
            SameKind::Deferred,
        );
        let once_answered = answered.received(
            SubscriptionRequest::Publish,
            1,
            track("a"),
            SameKind::Deferred,
        );

        // Assert: draft-18 §5.1
        assert_eq!(while_pending, Admission::Replaces(vec![0, 2]));
        assert!(!pending.subscribe_answered(0, true));
        assert_eq!(once_answered, Admission::Duplicate);
    }

    #[test]
    fn a_draft23_publish_reservation_never_refuses_a_subscribe() {
        for publish_sent in [false, true] {
            // Arrange: this side is about to PUBLISH `a`, or has
            let mut subscriptions = TrackSubscriptions::concurrent();
            subscriptions.reserve(0, SubscriptionRequest::Publish, track("a"));
            if publish_sent {
                subscriptions.sent(SubscriptionRequest::Publish, 0, track("a"));
            }

            // Act
            let admission = subscriptions.received(
                SubscriptionRequest::Subscribe,
                1,
                track("a"),
                SameKind::Deferred,
            );

            // Assert: draft-23 §3.1
            assert_eq!(admission, Admission::Admitted, "{publish_sent}");
        }
    }

    #[test]
    fn a_track_stays_reserved_until_its_last_reservation_is_released() {
        // Arrange
        let mut subscriptions = TrackSubscriptions::default();
        subscriptions.reserve(0, SubscriptionRequest::Subscribe, track("a"));
        subscriptions.reserve(2, SubscriptionRequest::Subscribe, track("a"));
        let publish = |subscriptions: &mut TrackSubscriptions| {
            subscriptions.received(
                SubscriptionRequest::Publish,
                1,
                track("a"),
                SameKind::Deferred,
            )
        };

        // Act
        subscriptions.release(0);
        let with_one_left = publish(&mut subscriptions);
        subscriptions.release(2);
        let with_none_left = publish(&mut subscriptions);

        // Assert
        assert_eq!(with_one_left, Admission::Duplicate);
        assert_eq!(with_none_left, Admission::Admitted);
    }

    #[test]
    fn a_subscribe_and_a_publish_of_a_track_never_share_a_role() {
        // Arrange
        let mut subscriptions = TrackSubscriptions::default();
        subscriptions.sent(SubscriptionRequest::Publish, 0, track("a"));

        // Act
        let subscribe = subscriptions.received(
            SubscriptionRequest::Subscribe,
            1,
            track("a"),
            SameKind::Deferred,
        );
        let other_role = subscriptions.received(
            SubscriptionRequest::Publish,
            3,
            track("a"),
            SameKind::Deferred,
        );
        let crossing_subscribe = subscriptions.sent(SubscriptionRequest::Subscribe, 2, track("a"));
        let other_track = subscriptions.received(
            SubscriptionRequest::Subscribe,
            5,
            track("b"),
            SameKind::Deferred,
        );

        // Assert
        assert_eq!(subscribe, Admission::Duplicate);
        assert_eq!(other_role, Admission::Admitted);
        assert!(!crossing_subscribe);
        assert_eq!(other_track, Admission::Admitted);
    }

    #[test]
    fn a_second_request_of_one_kind_for_a_track_is_not_refused() {
        // Arrange: each role of `a` held by SUBSCRIBE, each role of `b` by PUBLISH
        let mut subscriptions = TrackSubscriptions::default();
        subscriptions.sent(SubscriptionRequest::Subscribe, 0, track("a"));
        subscriptions.received(
            SubscriptionRequest::Subscribe,
            1,
            track("a"),
            SameKind::Accepted,
        );
        subscriptions.sent(SubscriptionRequest::Publish, 2, track("b"));
        subscriptions.received(
            SubscriptionRequest::Publish,
            3,
            track("b"),
            SameKind::Accepted,
        );

        // Act
        let sent_subscribe = subscriptions.sent(SubscriptionRequest::Subscribe, 4, track("a"));
        let received_subscribe = subscriptions.received(
            SubscriptionRequest::Subscribe,
            5,
            track("a"),
            SameKind::Accepted,
        );
        let sent_publish = subscriptions.sent(SubscriptionRequest::Publish, 6, track("b"));
        let received_publish = subscriptions.received(
            SubscriptionRequest::Publish,
            7,
            track("b"),
            SameKind::Accepted,
        );

        // Assert
        assert!(sent_subscribe);
        assert_eq!(received_subscribe, Admission::Admitted);
        assert!(sent_publish);
        assert_eq!(received_publish, Admission::Admitted);
    }

    #[test]
    fn a_deferred_second_request_waits_for_the_role_to_be_free() {
        // Arrange
        let mut subscriptions = TrackSubscriptions::default();
        assert_eq!(
            subscriptions.received(
                SubscriptionRequest::Subscribe,
                1,
                track("a"),
                SameKind::Deferred,
            ),
            Admission::Admitted
        );

        // Act: the second request is not held while it waits
        let waiting = subscriptions.received(
            SubscriptionRequest::Subscribe,
            3,
            track("a"),
            SameKind::Deferred,
        );
        let registered_while_waiting = subscriptions.holds(3);
        subscriptions.ended(1);
        let admitted = subscriptions.received(
            SubscriptionRequest::Subscribe,
            3,
            track("a"),
            SameKind::Deferred,
        );

        // Assert
        assert_eq!(waiting, Admission::Waiting);
        assert!(!registered_while_waiting);
        assert_eq!(admitted, Admission::Admitted);
        assert!(subscriptions.holds(3));
    }

    #[test]
    fn a_waiting_request_re_evaluates_after_the_holder_changes_kind() {
        // Arrange
        let mut subscriptions = TrackSubscriptions::default();
        subscriptions.received(
            SubscriptionRequest::Subscribe,
            1,
            track("a"),
            SameKind::Deferred,
        );
        assert_eq!(
            subscriptions.received(
                SubscriptionRequest::Subscribe,
                3,
                track("a"),
                SameKind::Deferred,
            ),
            Admission::Waiting
        );
        subscriptions.ended(1);

        // Act: a PUBLISH this side sends takes the role before the waiter retries
        let sent = subscriptions.sent(SubscriptionRequest::Publish, 5, track("a"));
        let admission = subscriptions.received(
            SubscriptionRequest::Subscribe,
            3,
            track("a"),
            SameKind::Deferred,
        );

        // Assert
        assert!(sent);
        assert_eq!(admission, Admission::Duplicate);
    }

    #[test]
    fn a_track_is_free_again_once_its_subscriptions_end() {
        // Arrange
        let mut subscriptions = TrackSubscriptions::default();
        subscriptions.received(
            SubscriptionRequest::Subscribe,
            1,
            track("a"),
            SameKind::Accepted,
        );
        subscriptions.received(
            SubscriptionRequest::Subscribe,
            3,
            track("a"),
            SameKind::Accepted,
        );

        // Act: the track stays held until its last subscription ends
        subscriptions.ended(3);
        let while_held = subscriptions.sent(SubscriptionRequest::Publish, 0, track("a"));
        subscriptions.ended(1);
        let once_ended = subscriptions.sent(SubscriptionRequest::Publish, 2, track("a"));

        // Assert
        assert!(!while_held);
        assert!(once_ended);
    }

    mod sessions {
        use std::time::Duration;

        use crate::TrackNamespace;
        use crate::{
            RequestErrorCode, RequestFailure, Session, SessionEvent, Subscription, Version,
            modules::test_support::{
                DRAFTS, accept_publish, connected_sessions,
                deferred_send::{DeferredSendKind, in_memory_draft18_sessions_deferring},
                in_memory_draft18_sessions, live_filter, next_event, published_track_over,
                raw_draft18_subscribe, subscribed_track, within,
            },
            object::ContentExists,
            publish::{PublishDoneCode, PublishOption},
            subscribe::SubscribeOption,
        };

        fn forget_subscriptions(session: &Session) {
            session
                .context()
                .connection()
                .control
                .forget_track_subscriptions();
        }

        async fn subscribe(session: &Session) -> Result<Subscription, RequestFailure> {
            let mut subscriber = session.subscriber();
            within(subscriber.subscribe(
                TrackNamespace::from(["ns"]),
                "track".into(),
                SubscribeOption::default(),
            ))
            .await
        }

        async fn publish(session: &Session) -> Result<Subscription, RequestFailure> {
            let publisher = session.publisher();
            within(publisher.publish(
                TrackNamespace::from(["ns"]),
                "track".into(),
                PublishOption::default(),
            ))
            .await
        }

        async fn accept_subscribe(session: &Session) {
            let SessionEvent::Subscribe(handler) = next_event(session).await else {
                panic!("expected SUBSCRIBE");
            };
            handler.ok(0, ContentExists::False).await.unwrap();
        }

        async fn subscribed_in_memory() -> (Session, Session, Subscription) {
            let (client, server) = in_memory_draft18_sessions().await;
            let mut subscriber = client.subscriber();
            let (subscribed, ()) = within(async {
                tokio::join!(
                    subscriber.subscribe(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        SubscribeOption::default(),
                    ),
                    async {
                        let SessionEvent::Subscribe(handler) = next_event(&server).await else {
                            panic!("expected SUBSCRIBE");
                        };
                        handler.ok(0, ContentExists::False).await.unwrap();
                    }
                )
            })
            .await;
            (client, server, subscribed.unwrap())
        }

        async fn published_in_memory() -> (Session, Session, Subscription) {
            let (client, server) = in_memory_draft18_sessions().await;
            let publisher = client.publisher();
            let (published, _) = within(async {
                tokio::join!(
                    publisher.publish(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        PublishOption::default(),
                    ),
                    accept_publish(&server),
                )
            })
            .await;
            (client, server, published.unwrap())
        }

        fn refused_as_duplicate(
            result: &Result<Subscription, RequestFailure>,
            version: Version,
        ) -> bool {
            let expected = match version {
                Version::Draft14 => RequestErrorCode::InternalError,
                Version::Draft18 => RequestErrorCode::DuplicateSubscription,
                // Only a declined PUBLISH fails on draft-23.
                Version::Draft23 => {
                    return matches!(result, Err(RequestFailure::DuplicateSubscription));
                }
            };
            matches!(result, Err(RequestFailure::Rejected { code, .. }) if *code == expected)
        }

        #[tokio::test]
        async fn a_subscribe_arriving_while_a_publish_of_its_track_is_pending_is_refused() {
            for version in [Version::Draft14, Version::Draft18] {
                // Arrange
                let (client, server) = connected_sessions("p1-pending-publish", version).await;
                let publisher = client.publisher();
                let publishing = tokio::spawn(async move {
                    publisher
                        .publish(
                            TrackNamespace::from(["ns"]),
                            "track".into(),
                            PublishOption::default(),
                        )
                        .await
                });
                let SessionEvent::Publish(unanswered) = next_event(&server).await else {
                    panic!("expected PUBLISH");
                };
                forget_subscriptions(&server);

                // Act
                let subscribed = subscribe(&server).await;

                // Assert: the PUBLISH goes on
                assert!(refused_as_duplicate(&subscribed, version), "{subscribed:?}");
                unanswered
                    .ok(128, live_filter(version), true)
                    .await
                    .unwrap();
                within(publishing).await.unwrap().unwrap();
            }
        }

        #[tokio::test]
        async fn a_subscribe_of_a_track_the_session_publishes_is_refused() {
            for version in [Version::Draft14, Version::Draft18] {
                // Arrange
                let track = published_track_over("p2-established-publish", version).await;
                forget_subscriptions(&track.server);

                // Act
                let subscribed = subscribe(&track.server).await;

                // Assert
                assert!(refused_as_duplicate(&subscribed, version), "{subscribed:?}");
            }
        }

        #[tokio::test]
        async fn a_second_subscribe_of_a_track_is_accepted_on_draft14() {
            // Arrange
            let track = subscribed_track("second-subscribe", Version::Draft14).await;

            // Act
            let (subscribed, ()) =
                tokio::join!(subscribe(&track.client), accept_subscribe(&track.server));

            // Assert
            subscribed.unwrap();
        }

        #[tokio::test(start_paused = true)]
        async fn a_second_subscribe_of_a_track_is_refused_after_the_wait_limit() {
            // Arrange
            let (client, _server, _first) = subscribed_in_memory().await;
            let mut subscriber = client.subscriber();
            let subscribing = subscriber.subscribe(
                TrackNamespace::from(["ns"]),
                "track".into(),
                SubscribeOption::default(),
            );
            tokio::pin!(subscribing);

            // Act: the predecessor still holds the track at the limit
            let before_limit =
                tokio::time::timeout(Duration::from_millis(999), &mut subscribing).await;
            assert!(
                before_limit.is_err(),
                "second SUBSCRIBE was answered before the wait limit: {before_limit:?}"
            );
            let result = within(subscribing).await;

            // Assert
            assert!(
                matches!(
                    result,
                    Err(RequestFailure::Rejected {
                        code: RequestErrorCode::DuplicateSubscription,
                        ..
                    })
                ),
                "{result:?}"
            );
        }

        #[tokio::test(start_paused = true)]
        async fn a_joining_fetch_of_a_waiting_subscribe_waits_for_its_answer() {
            // Arrange: subscribe_current_group sends the joining FETCH before SUBSCRIBE_OK
            let (client, _server, _first) = subscribed_in_memory().await;
            let mut subscriber = client.subscriber();
            let subscribing = subscriber.subscribe_current_group(
                TrackNamespace::from(["ns"]),
                "track".into(),
                SubscribeOption::default(),
            );
            tokio::pin!(subscribing);

            // Act
            let result = within(subscribing).await;

            // Assert
            assert!(
                matches!(
                    result,
                    Err(RequestFailure::Rejected {
                        code: RequestErrorCode::DuplicateSubscription,
                        ..
                    })
                ),
                "the waiting SUBSCRIBE was not refused as duplicate"
            );
        }

        #[tokio::test(start_paused = true)]
        async fn a_subscribe_after_an_unsubscribe_is_admitted_when_the_reset_arrives_while_waiting()
        {
            // Arrange: the first subscription's reset is queued but not yet delivered
            let (client, server, gate) =
                in_memory_draft18_sessions_deferring(DeferredSendKind::Reset).await;
            let mut subscriber = client.subscriber();
            let (first, ()) = within(async {
                tokio::join!(
                    subscriber.subscribe(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        SubscribeOption::default(),
                    ),
                    accept_subscribe(&server),
                )
            })
            .await;
            let first = first.unwrap();
            client.subscriber().unsubscribe(&first).await.unwrap();
            let mut subscriber = client.subscriber();
            let subscribing = subscriber.subscribe(
                TrackNamespace::from(["ns"]),
                "track".into(),
                SubscribeOption::default(),
            );
            tokio::pin!(subscribing);
            tokio::select! {
                result = &mut subscribing => {
                    panic!("the second SUBSCRIBE was answered before its predecessor's reset arrived: {result:?}")
                }
                event = server.receive_event() => {
                    panic!("the second SUBSCRIBE reached the server before its predecessor's reset arrived: {event:?}")
                }
                () = tokio::time::sleep(Duration::from_millis(100)) => {}
            }

            // Act
            gate.open();
            let (second, ()) = within(async {
                tokio::join!(&mut subscribing, async {
                    loop {
                        match next_event(&server).await {
                            SessionEvent::Unsubscribe(_) => {}
                            SessionEvent::Subscribe(handler) => {
                                handler.ok(0, ContentExists::False).await.unwrap();
                                break;
                            }
                            event => panic!("expected SUBSCRIBE, got {event:?}"),
                        }
                    }
                })
            })
            .await;

            // Assert
            second.unwrap();
        }

        #[tokio::test(start_paused = true)]
        async fn a_withdrawn_waiting_subscribe_is_not_admitted_or_registered() {
            // Arrange: a SUBSCRIBE waits on the held track, then its requester resets its stream
            let (client, server, first) = subscribed_in_memory().await;
            let namespace = TrackNamespace::from(["ns"]);
            let track_name = crate::TrackName::from("track");
            let (sender, _receiver) = raw_draft18_subscribe(&client, &namespace, &track_name).await;
            tokio::time::sleep(Duration::from_millis(10)).await;
            sender.reset(0).await.unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;

            // Act: the holder ends; the withdrawn SUBSCRIBE must not take its place
            client.subscriber().unsubscribe(&first).await.unwrap();
            let event = next_event(&server).await;

            // Assert
            assert!(
                matches!(event, SessionEvent::Unsubscribe(_)),
                "a withdrawn SUBSCRIBE was admitted: {event:?}"
            );
            let mut subscriber = client.subscriber();
            let (third, ()) = within(async {
                tokio::join!(
                    subscriber.subscribe(namespace, track_name, SubscribeOption::default(),),
                    accept_subscribe(&server),
                )
            })
            .await;
            third.unwrap();
        }

        #[tokio::test(start_paused = true)]
        async fn two_waiting_subscribes_admit_one_on_one_release() {
            // Arrange: one subscription holds the track, two more wait
            let (client, server, first) = subscribed_in_memory().await;
            let mut first_waiter = client.subscriber();
            let waiter = tokio::spawn(async move {
                first_waiter
                    .subscribe(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        SubscribeOption::default(),
                    )
                    .await
            });
            let mut second_waiter = client.subscriber();
            let other_waiter = tokio::spawn(async move {
                second_waiter
                    .subscribe(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        SubscribeOption::default(),
                    )
                    .await
            });
            tokio::time::sleep(Duration::from_millis(10)).await;

            // Act
            client.subscriber().unsubscribe(&first).await.unwrap();
            let mut admitted = false;
            let mut unsubscribed = false;
            while !(admitted && unsubscribed) {
                match next_event(&server).await {
                    SessionEvent::Subscribe(handler) => {
                        assert!(!admitted, "two waiters were admitted by one release");
                        handler.ok(0, ContentExists::False).await.unwrap();
                        admitted = true;
                    }
                    SessionEvent::Unsubscribe(_) => {
                        assert!(!unsubscribed, "two Unsubscribe events for one request");
                        unsubscribed = true;
                    }
                    event => panic!("unexpected event: {event:?}"),
                }
            }
            let extra =
                tokio::time::timeout(Duration::from_millis(50), server.receive_event()).await;

            // Assert: the other waiter stays waiting until its own deadline
            assert!(
                extra.is_err(),
                "a second waiter was admitted by one release: {extra:?}"
            );
            tokio::time::sleep(Duration::from_millis(1000)).await;
            let first_result = within(waiter).await.unwrap();
            let second_result = within(other_waiter).await.unwrap();
            let refused = match (first_result, second_result) {
                (Ok(_), Err(error)) | (Err(error), Ok(_)) => error,
                results => panic!("expected one admission and one refusal: {results:?}"),
            };
            assert!(
                matches!(
                    refused,
                    RequestFailure::Rejected {
                        code: RequestErrorCode::DuplicateSubscription,
                        ..
                    }
                ),
                "{refused:?}"
            );
        }

        #[tokio::test(start_paused = true)]
        async fn another_track_is_not_delayed_by_a_waiting_subscribe() {
            // Arrange
            let (client, server, _first) = subscribed_in_memory().await;
            let mut waiting_subscriber = client.subscriber();
            let waiting = tokio::spawn(async move {
                waiting_subscriber
                    .subscribe(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        SubscribeOption::default(),
                    )
                    .await
            });
            tokio::time::sleep(Duration::from_millis(10)).await;

            // Act
            let mut other_subscriber = client.subscriber();
            let other = tokio::time::timeout(Duration::from_millis(100), async {
                let (result, ()) = tokio::join!(
                    other_subscriber.subscribe(
                        TrackNamespace::from(["ns"]),
                        "other".into(),
                        SubscribeOption::default(),
                    ),
                    accept_subscribe(&server),
                );
                result
            })
            .await
            .expect("another track's SUBSCRIBE waited for the held track");

            // Assert
            other.unwrap();
            waiting.abort();
            let _ = waiting.await;
        }

        #[tokio::test(start_paused = true)]
        async fn crossing_requests_keep_their_immediate_outcome() {
            // Arrange: a held PUBLISH meets a SUBSCRIBE
            let (client, server) = in_memory_draft18_sessions().await;
            let publisher = client.publisher();
            let publishing = tokio::spawn(async move {
                publisher
                    .publish(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        PublishOption::default(),
                    )
                    .await
            });
            let SessionEvent::Publish(_unanswered) = next_event(&server).await else {
                panic!("expected PUBLISH");
            };
            forget_subscriptions(&server);

            // Act
            let refused = tokio::time::timeout(Duration::from_millis(100), async {
                let mut subscriber = server.subscriber();
                subscriber
                    .subscribe(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        SubscribeOption::default(),
                    )
                    .await
            })
            .await
            .expect("a crossing SUBSCRIBE waited");
            publishing.abort();
            let _ = publishing.await;

            // Assert
            assert!(
                matches!(
                    refused,
                    Err(RequestFailure::Rejected {
                        code: RequestErrorCode::DuplicateSubscription,
                        ..
                    })
                ),
                "{refused:?}"
            );

            // Arrange: a pending SUBSCRIBE meets a PUBLISH
            let (client, server) = in_memory_draft18_sessions().await;
            let mut subscriber = client.subscriber();
            let subscribing = tokio::spawn(async move {
                subscriber
                    .subscribe(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        SubscribeOption::default(),
                    )
                    .await
            });
            let SessionEvent::Subscribe(_unanswered) = next_event(&server).await else {
                panic!("expected SUBSCRIBE");
            };
            forget_subscriptions(&server);
            let publisher = server.publisher();

            // Act
            let (published, _) = tokio::time::timeout(Duration::from_millis(100), async {
                tokio::join!(
                    publisher.publish(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        PublishOption::default(),
                    ),
                    accept_publish(&client),
                )
            })
            .await
            .expect("a crossing PUBLISH waited");
            let withdrawn = within(subscribing).await.unwrap();

            // Assert
            published.unwrap();
            assert!(
                matches!(withdrawn, Err(RequestFailure::Withdrawn)),
                "{withdrawn:?}"
            );
        }

        #[tokio::test]
        async fn a_publish_arriving_while_a_subscribe_of_its_track_is_pending_withdraws_the_subscribe()
         {
            for version in [Version::Draft14, Version::Draft18] {
                // Arrange
                let (client, server) = connected_sessions("s1-pending-subscribe", version).await;
                let mut subscriber = client.subscriber();
                let subscribing = tokio::spawn(async move {
                    subscriber
                        .subscribe(
                            TrackNamespace::from(["ns"]),
                            "track".into(),
                            SubscribeOption::default(),
                        )
                        .await
                });
                let SessionEvent::Subscribe(_unanswered) = next_event(&server).await else {
                    panic!("expected SUBSCRIBE");
                };
                forget_subscriptions(&server);

                // Act
                let publisher = server.publisher();
                let (published, _) = within(async {
                    tokio::join!(
                        publisher.publish(
                            TrackNamespace::from(["ns"]),
                            "track".into(),
                            PublishOption::default()
                        ),
                        accept_publish(&client)
                    )
                })
                .await;

                // Assert: the PUBLISH survives and the SUBSCRIBE is withdrawn
                published.unwrap();
                let subscribed = within(subscribing).await.unwrap();
                assert!(
                    matches!(subscribed, Err(RequestFailure::Withdrawn)),
                    "{subscribed:?}"
                );
                let event = next_event(&server).await;
                assert!(matches!(event, SessionEvent::Unsubscribe(_)), "{event:?}");
            }
        }

        #[tokio::test]
        async fn a_publish_of_a_track_the_session_subscribes_to_is_refused() {
            for version in DRAFTS {
                // Arrange
                let track = subscribed_track("s2-established-subscribe", version).await;
                forget_subscriptions(&track.server);

                // Act
                let published = publish(&track.server).await;

                // Assert
                assert!(refused_as_duplicate(&published, version), "{published:?}");
            }
        }

        #[tokio::test]
        async fn a_second_publish_of_a_track_is_accepted_on_draft14() {
            // Arrange
            let track = published_track_over("second-publish", Version::Draft14).await;

            // Act
            let (published, _) =
                tokio::join!(publish(&track.client), accept_publish(&track.server));

            // Assert
            published.unwrap();
        }

        #[tokio::test(start_paused = true)]
        async fn a_second_publish_of_a_track_is_refused_after_the_wait_limit() {
            // Arrange
            let (client, _server, _first) = published_in_memory().await;
            let publisher = client.publisher();
            let publishing = publisher.publish(
                TrackNamespace::from(["ns"]),
                "track".into(),
                PublishOption::default(),
            );
            tokio::pin!(publishing);

            // Act
            let before_limit =
                tokio::time::timeout(Duration::from_millis(999), &mut publishing).await;
            assert!(
                before_limit.is_err(),
                "second PUBLISH was answered before the wait limit: {before_limit:?}"
            );
            let result = within(publishing).await;

            // Assert
            assert!(
                matches!(
                    result,
                    Err(RequestFailure::Rejected {
                        code: RequestErrorCode::DuplicateSubscription,
                        ..
                    })
                ),
                "{result:?}"
            );
        }

        #[tokio::test(start_paused = true)]
        async fn a_publish_after_publish_done_is_admitted_when_the_end_arrives_while_waiting() {
            // Arrange: the first PUBLISH_DONE is queued but not yet delivered
            let (client, server, gate) =
                in_memory_draft18_sessions_deferring(DeferredSendKind::PublishDone).await;
            let publisher = client.publisher();
            let (first, _) = within(async {
                tokio::join!(
                    publisher.publish(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        PublishOption::default(),
                    ),
                    accept_publish(&server),
                )
            })
            .await;
            let first = first.unwrap();
            let ending_publisher = client.publisher();
            let ending = tokio::spawn(async move {
                ending_publisher
                    .publish_done(&first, PublishDoneCode::TrackEnded, 0, "done".to_string())
                    .await
            });
            let publisher = client.publisher();
            let publishing = publisher.publish(
                TrackNamespace::from(["ns"]),
                "track".into(),
                PublishOption::default(),
            );
            tokio::pin!(publishing);
            let before_done =
                tokio::time::timeout(Duration::from_millis(100), &mut publishing).await;
            assert!(
                before_done.is_err(),
                "the second PUBLISH was answered before PUBLISH_DONE arrived: {before_done:?}"
            );

            // Act
            gate.open();
            let event = next_event(&server).await;
            assert!(matches!(event, SessionEvent::PublishDone(_)), "{event:?}");
            let (second, _) =
                within(async { tokio::join!(&mut publishing, accept_publish(&server)) }).await;

            // Assert
            second.unwrap();
            ending.await.unwrap().unwrap();
        }

        #[tokio::test]
        async fn a_session_sends_no_request_crossing_its_subscription_to_a_track() {
            for version in DRAFTS {
                // Arrange
                let subscribed = subscribed_track("crossing-not-sent-subscribed", version).await;
                let published = published_track_over("crossing-not-sent-published", version).await;

                // Act
                let publish_crossing_a_subscribe = publish(&subscribed.server).await;
                let subscribe_crossing_a_publish = subscribe(&published.server).await;

                // Assert
                assert!(
                    matches!(
                        publish_crossing_a_subscribe,
                        Err(RequestFailure::DuplicateSubscription)
                    ),
                    "{publish_crossing_a_subscribe:?}"
                );
                assert!(
                    matches!(
                        subscribe_crossing_a_publish,
                        Err(RequestFailure::DuplicateSubscription)
                    ),
                    "{subscribe_crossing_a_publish:?}"
                );
            }
        }

        #[tokio::test]
        async fn a_track_is_published_once_its_subscriber_unsubscribed() {
            for version in DRAFTS {
                // Arrange
                let track = subscribed_track("publish-after-unsubscribe", version).await;
                track
                    .client
                    .subscriber()
                    .unsubscribe(&track.subscription)
                    .await
                    .unwrap();
                let event = next_event(&track.server).await;
                assert!(matches!(event, SessionEvent::Unsubscribe(_)), "{event:?}");

                // Act
                let (published, _) =
                    tokio::join!(publish(&track.server), accept_publish(&track.client));

                // Assert
                published.unwrap();
            }
        }

        #[tokio::test]
        async fn a_track_is_subscribed_to_once_its_publish_is_done() {
            for version in DRAFTS {
                // Arrange
                let track = published_track_over("subscribe-after-publish-done", version).await;
                track
                    .client
                    .publisher()
                    .publish_done(
                        &track.published,
                        PublishDoneCode::TrackEnded,
                        0,
                        String::new(),
                    )
                    .await
                    .unwrap();
                let event = next_event(&track.server).await;
                assert!(matches!(event, SessionEvent::PublishDone(_)), "{event:?}");

                // Act
                let (subscribed, ()) =
                    tokio::join!(subscribe(&track.server), accept_subscribe(&track.client));

                // Assert
                subscribed.unwrap();
            }
        }

        #[tokio::test]
        async fn a_track_is_published_after_its_subscribe_is_refused() {
            for version in DRAFTS {
                // Arrange
                let (client, server) = connected_sessions("publish-after-error", version).await;
                let (refused, ()) = tokio::join!(subscribe(&client), async {
                    let SessionEvent::Subscribe(handler) = next_event(&server).await else {
                        panic!("expected SUBSCRIBE");
                    };
                    handler
                        .error(RequestErrorCode::InternalError, "not now".to_string())
                        .await
                        .unwrap();
                });
                assert!(refused.is_err());

                // Act
                let (published, _) = tokio::join!(publish(&server), accept_publish(&client));

                // Assert
                published.unwrap();
            }
        }

        #[tokio::test]
        async fn a_publish_crossing_a_pending_subscribe_is_declined_on_draft23() {
            // Arrange: the peer has not answered the SUBSCRIBE, and PUBLISHes the track as if it had not read it
            let (client, server) =
                connected_sessions("draft23-publish-crossing", Version::Draft23).await;
            let mut subscriber = client.subscriber();
            let subscribing = tokio::spawn(async move {
                subscriber
                    .subscribe(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        SubscribeOption::default(),
                    )
                    .await
            });
            let SessionEvent::Subscribe(unanswered) = next_event(&server).await else {
                panic!("expected SUBSCRIBE");
            };
            forget_subscriptions(&server);

            // Act
            let published = publish(&server).await;
            unanswered.ok(0, ContentExists::False).await.unwrap();
            let subscribed = within(subscribing).await.unwrap();

            // Assert: draft-23 §3.1 allows both, and the SUBSCRIBE delivers the track
            subscribed.unwrap();
            assert!(
                matches!(published, Err(RequestFailure::DuplicateSubscription)),
                "{published:?}"
            );
            let event = tokio::time::timeout(Duration::ZERO, client.receive_event()).await;
            assert!(event.is_err(), "the client got {event:?}");
        }

        #[tokio::test]
        async fn a_subscribe_crossing_a_pending_publish_is_served_on_draft23() {
            // Arrange: the peer's PUBLISH is unanswered, and this side SUBSCRIBEs as if it had not read it
            let (client, server) =
                connected_sessions("draft23-subscribe-crossing", Version::Draft23).await;
            let publisher = server.publisher();
            let publishing = tokio::spawn(async move {
                publisher
                    .publish(
                        TrackNamespace::from(["ns"]),
                        "track".into(),
                        PublishOption::default(),
                    )
                    .await
            });
            let SessionEvent::Publish(unanswered) = next_event(&client).await else {
                panic!("expected PUBLISH");
            };
            forget_subscriptions(&client);

            // Act
            let (subscribed, ()) =
                within(async { tokio::join!(subscribe(&client), accept_subscribe(&server)) }).await;

            // Assert
            subscribed.unwrap();
            unanswered
                .error(
                    RequestErrorCode::Uninterested,
                    "already subscribed".to_string(),
                )
                .await
                .unwrap();
            assert!(within(publishing).await.unwrap().is_err());
        }
    }

    mod crossed_subscribe_answer {
        use crate::TrackNamespace;
        use crate::{
            RequestErrorCode, RequestFailure, SessionEvent,
            modules::test_support::{
                accept_publish,
                answer_at_withdrawal::{
                    for_each_select_seed, in_memory_draft18_sessions_answering_at_withdrawal,
                },
                next_event, within,
            },
            publish::PublishOption,
            subscribe::SubscribeOption,
        };

        #[test]
        fn a_refusal_read_after_the_subscribe_was_withdrawn_for_a_publish_reports_the_withdrawal() {
            for_each_select_seed(|seed| async move {
                // Arrange: the peer refuses the SUBSCRIBE, then PUBLISHes the track; the client reads the refusal only as it withdraws the SUBSCRIBE for that PUBLISH
                let (client, server, _armed) =
                    in_memory_draft18_sessions_answering_at_withdrawal().await;
                let mut subscriber = client.subscriber();
                let subscribing = tokio::spawn(async move {
                    subscriber
                        .subscribe(
                            TrackNamespace::from(["ns"]),
                            "track".into(),
                            SubscribeOption::default(),
                        )
                        .await
                });
                let SessionEvent::Subscribe(handler) = next_event(&server).await else {
                    panic!("expected SUBSCRIBE");
                };
                handler
                    .error(
                        RequestErrorCode::DuplicateSubscription,
                        "duplicate subscription".to_string(),
                    )
                    .await
                    .unwrap();

                // Act
                let publisher = server.publisher();
                let (published, _) = within(async {
                    tokio::join!(
                        publisher.publish(
                            TrackNamespace::from(["ns"]),
                            "track".into(),
                            PublishOption::default()
                        ),
                        accept_publish(&client)
                    )
                })
                .await;

                // Assert
                published.unwrap();
                let subscribed = within(subscribing).await.unwrap();
                assert!(
                    matches!(subscribed, Err(RequestFailure::Withdrawn)),
                    "seed {seed}: {subscribed:?}"
                );
            });
        }
    }

    mod properties {
        use std::collections::HashMap;

        use crate::modules::moqt::names::{TrackName, TrackNamespace};
        use proptest::{collection::vec, prelude::*};

        use super::super::{
            Admission, FullTrackName, SameKind, SubscriptionRequest, TrackSubscriptions,
        };

        const TRACKS: u8 = 2;

        #[derive(Debug, Clone)]
        enum Step {
            Sent(SubscriptionRequest, u8),
            Received(SubscriptionRequest, u8, SameKind),
            SubscribeOk(prop::sample::Index),
            Refused(prop::sample::Index),
            Ended(prop::sample::Index),
            Reserve(SubscriptionRequest, u64, u8),
            Release(u64),
        }

        #[derive(Debug, Clone, PartialEq)]
        struct Live {
            request_id: u64,
            request: SubscriptionRequest,
            subscribes: bool,
            track: u8,
            awaiting_subscribe_ok: bool,
        }

        #[derive(Default)]
        struct Model {
            lives: Vec<Live>,
            /// The requests this side is about to send, by logical id.
            reserved: HashMap<u64, (SubscriptionRequest, u8)>,
            concurrent: bool,
        }

        impl Model {
            fn crossing(
                &self,
                request: SubscriptionRequest,
                subscribes: bool,
                track: u8,
            ) -> (Vec<u64>, bool) {
                let crossing: Vec<&Live> = self
                    .lives
                    .iter()
                    .filter(|live| {
                        live.subscribes == subscribes
                            && live.track == track
                            && live.request != request
                    })
                    .collect();
                let pending = crossing.iter().all(|live| live.awaiting_subscribe_ok);
                (
                    crossing.iter().map(|live| live.request_id).collect(),
                    pending,
                )
            }

            fn sent(&mut self, request: SubscriptionRequest, request_id: u64, track: u8) -> bool {
                let subscribes = request == SubscriptionRequest::Subscribe;
                if !self.crossing(request, subscribes, track).0.is_empty() {
                    return false;
                }
                self.lives.push(Live {
                    request_id,
                    request,
                    subscribes,
                    track,
                    awaiting_subscribe_ok: subscribes,
                });
                true
            }

            fn received(
                &mut self,
                request: SubscriptionRequest,
                request_id: u64,
                track: u8,
                same_kind: SameKind,
            ) -> Admission {
                let subscribes = request == SubscriptionRequest::Publish;
                let (crossing, pending) = self.crossing(request, subscribes, track);
                // draft-23: a SUBSCRIBE is served beside our PUBLISH.
                let coexists = self.concurrent && request == SubscriptionRequest::Subscribe;
                // A reservation is for the request that would cross this one.
                let reserved = self
                    .reserved
                    .values()
                    .any(|&(kind, reserved)| reserved == track && kind != request);
                if reserved && !coexists {
                    return Admission::Duplicate;
                }
                let admission = if crossing.is_empty() || coexists {
                    let same_kind_holding = self.lives.iter().any(|live| {
                        live.subscribes == subscribes
                            && live.track == track
                            && live.request == request
                    });
                    if same_kind == SameKind::Deferred && same_kind_holding {
                        return Admission::Waiting;
                    }
                    Admission::Admitted
                } else if request == SubscriptionRequest::Publish && pending && !self.concurrent {
                    Admission::Replaces(crossing)
                } else {
                    return Admission::Duplicate;
                };
                if let Admission::Replaces(replaced) = &admission {
                    for &subscribe_id in replaced {
                        self.ended(subscribe_id);
                    }
                }
                self.lives.push(Live {
                    request_id,
                    request,
                    subscribes,
                    track,
                    awaiting_subscribe_ok: false,
                });
                admission
            }

            fn subscribe_ok_received(&mut self, request_id: u64) -> bool {
                let live = self
                    .lives
                    .iter_mut()
                    .find(|live| live.request_id == request_id);
                live.map(|live| live.awaiting_subscribe_ok = false)
                    .is_some()
            }

            fn ended(&mut self, request_id: u64) -> bool {
                let before = self.lives.len();
                self.lives.retain(|live| live.request_id != request_id);
                self.lives.len() != before
            }
        }

        fn request() -> impl Strategy<Value = SubscriptionRequest> {
            prop_oneof![
                Just(SubscriptionRequest::Subscribe),
                Just(SubscriptionRequest::Publish)
            ]
        }

        fn same_kind() -> impl Strategy<Value = SameKind> {
            prop_oneof![Just(SameKind::Accepted), Just(SameKind::Deferred)]
        }

        fn step() -> impl Strategy<Value = Step> {
            prop_oneof![
                (request(), 0..TRACKS).prop_map(|(request, track)| Step::Sent(request, track)),
                (request(), 0..TRACKS, same_kind()).prop_map(|(request, track, same_kind)| {
                    Step::Received(request, track, same_kind)
                }),
                any::<prop::sample::Index>().prop_map(Step::SubscribeOk),
                any::<prop::sample::Index>().prop_map(Step::Refused),
                any::<prop::sample::Index>().prop_map(Step::Ended),
                (request(), 0..3u64, 0..TRACKS).prop_map(|(request, logical_id, track)| {
                    Step::Reserve(request, logical_id, track)
                }),
                (0..3u64).prop_map(Step::Release),
            ]
        }

        fn track(id: u8) -> FullTrackName {
            (
                TrackNamespace::from(["ns"]),
                TrackName::from(id.to_string()),
            )
        }

        proptest! {
            #[test]
            fn the_registry_answers_as_a_search_of_the_live_subscriptions(
                steps in vec(step(), 1..40),
                concurrent in any::<bool>()
            ) {
                let mut registry = match concurrent {
                    true => TrackSubscriptions::concurrent(),
                    false => TrackSubscriptions::default(),
                };
                let mut model = Model {
                    concurrent,
                    ..Model::default()
                };
                for (request_id, step) in (0u64..).zip(steps) {
                    match step {
                        Step::Sent(request, id) => prop_assert_eq!(
                            registry.sent(request, request_id, track(id)),
                            model.sent(request, request_id, id)
                        ),
                        Step::Received(request, id, same_kind) => prop_assert_eq!(
                            registry.received(request, request_id, track(id), same_kind),
                            model.received(request, request_id, id, same_kind)
                        ),
                        Step::SubscribeOk(earlier) => {
                            let earlier = earlier.index(request_id.max(1) as usize) as u64;
                            prop_assert_eq!(
                                registry.subscribe_answered(earlier, true),
                                model.subscribe_ok_received(earlier)
                            );
                        }
                        Step::Refused(earlier) => {
                            let earlier = earlier.index(request_id.max(1) as usize) as u64;
                            prop_assert_eq!(registry.subscribe_answered(earlier, false), model.ended(earlier));
                        }
                        Step::Ended(earlier) => {
                            let earlier = earlier.index(request_id.max(1) as usize) as u64;
                            prop_assert_eq!(registry.ended(earlier), model.ended(earlier));
                        }
                        Step::Reserve(request, logical_id, id) => {
                            registry.reserve(logical_id, request, track(id));
                            model.reserved.insert(logical_id, (request, id));
                        }
                        Step::Release(logical_id) => {
                            registry.release(logical_id);
                            model.reserved.remove(&logical_id);
                        }
                    }
                }
            }
        }
    }
}

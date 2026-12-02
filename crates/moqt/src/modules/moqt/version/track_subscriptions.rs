use std::collections::{BTreeMap, HashMap};

use crate::{
    SessionEvent,
    modules::moqt::{
        control_plane::{enums::RequestId, error_codes::RequestErrorCode},
        domains::join_namespace,
    },
};

/// The namespace fields and the name of a track.
pub(crate) type FullTrackName = (Vec<String>, String);

/// A request that starts a subscription.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubscriptionRequest {
    Subscribe,
    Publish,
}

/// This side's part in a subscription: the sender of a SUBSCRIBE and the
/// receiver of a PUBLISH subscribe.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Role {
    Publisher,
    Subscriber,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Standing {
    /// A SUBSCRIBE this side sent, unanswered: Pending (Subscriber).
    AwaitingSubscribeOk,
    /// The peer's request, this side's PUBLISH, or an answered SUBSCRIBE.
    Held,
}

/// The subscriptions to one track in one of this side's roles, all started
/// by `request`.
#[derive(Debug)]
struct Holders {
    request: SubscriptionRequest,
    standings: BTreeMap<RequestId, Standing>,
}

/// What draft-18 §5.1 makes of a SUBSCRIBE or PUBLISH the peer sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Admission {
    Admitted,
    /// The track has a subscription in this side's role that the other kind
    /// of request started: refuse the request with DUPLICATE_SUBSCRIPTION.
    Duplicate,
    /// A PUBLISH of the track arrived while every SUBSCRIBE of it from this
    /// side, the ones with these Request IDs, awaited its answer. The PUBLISH
    /// takes their place, so they must end before PUBLISH_OK.
    Replaces(Vec<RequestId>),
}

/// The subscriptions of one connection that neither side has ended, by wire
/// Request ID. In each role, the subscriptions to a track come either all
/// from SUBSCRIBEs or all from PUBLISHes (draft-18 §5.1, applied to draft-14
/// as well). A second subscription of the same kind is not refused, though
/// §5.1 allows only one per track and role.
#[derive(Debug, Default)]
pub(crate) struct TrackSubscriptions {
    holders: HashMap<(Role, FullTrackName), Holders>,
    tracks: HashMap<RequestId, (Role, FullTrackName)>,
}

impl TrackSubscriptions {
    /// Records the SUBSCRIBE or PUBLISH this side is about to send; `false`,
    /// recording nothing, when the track has a subscription in that role that
    /// the other kind of request started.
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
            .is_some_and(|holders| holders.request != request)
        {
            return false;
        }
        self.hold(request, request_id, key, standing);
        true
    }

    /// Records the peer's SUBSCRIBE or PUBLISH unless it is a `Duplicate`.
    pub(crate) fn received(
        &mut self,
        request: SubscriptionRequest,
        request_id: RequestId,
        track: FullTrackName,
    ) -> Admission {
        let role = match request {
            SubscriptionRequest::Subscribe => Role::Publisher,
            SubscriptionRequest::Publish => Role::Subscriber,
        };
        let key = (role, track);
        let admission = match self.holders.get(&key) {
            Some(holders) if holders.request != request => {
                // This side's PUBLISHes and answered SUBSCRIBEs are Held, so
                // only a PUBLISH meeting none but Pending SUBSCRIBEs replaces.
                if holders
                    .standings
                    .values()
                    .any(|standing| *standing == Standing::Held)
                {
                    return Admission::Duplicate;
                }
                let replaced: Vec<RequestId> = holders.standings.keys().copied().collect();
                self.holders.remove(&key);
                for subscribe_id in &replaced {
                    self.tracks.remove(subscribe_id);
                }
                Admission::Replaces(replaced)
            }
            _ => Admission::Admitted,
        };
        self.hold(request, request_id, key, Standing::Held);
        admission
    }

    /// Whether the SUBSCRIBE or PUBLISH `request_id` this side sent still
    /// holds its track, which a PUBLISH replacing a SUBSCRIBE takes away.
    pub(crate) fn holds(&self, request_id: RequestId) -> bool {
        self.tracks.contains_key(&request_id)
    }

    /// The SUBSCRIBE `request_id` this side sent got SUBSCRIBE_OK; `false`
    /// when it no longer counts, as a PUBLISH replaced it or it ended.
    pub(crate) fn subscribe_ok_received(&mut self, request_id: RequestId) -> bool {
        let Some(key) = self.tracks.get(&request_id) else {
            return false;
        };
        if let Some(standing) = self
            .holders
            .get_mut(key)
            .and_then(|holders| holders.standings.get_mut(&request_id))
        {
            *standing = Standing::Held;
        }
        true
    }

    /// The subscription `request_id` ended, or its request failed.
    pub(crate) fn ended(&mut self, request_id: RequestId) {
        let Some(key) = self.tracks.remove(&request_id) else {
            return;
        };
        if let Some(holders) = self.holders.get_mut(&key) {
            holders.standings.remove(&request_id);
            if holders.standings.is_empty() {
                self.holders.remove(&key);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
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
            .or_insert_with(|| Holders {
                request,
                standings: BTreeMap::new(),
            })
            .standings
            .insert(request_id, standing);
    }
}

pub(crate) fn log_withdrawn(request_id: RequestId, track: &FullTrackName) {
    let (track_namespace, track_name) = track;
    tracing::info!(
        request_id,
        track_namespace = %join_namespace(track_namespace),
        track_name,
        "SUBSCRIBE withdrawn for a PUBLISH of its track"
    );
}

/// Refuses the peer's SUBSCRIBE or PUBLISH with DUPLICATE_SUBSCRIPTION
/// (draft-18 §5.1); draft-14, which lacks the code, sends INTERNAL_ERROR.
pub(crate) async fn refuse_duplicate(event: SessionEvent) {
    let code = RequestErrorCode::DuplicateSubscription;
    let reason = "duplicate subscription".to_string();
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
    use super::{Admission, SubscriptionRequest, TrackSubscriptions};

    fn track(name: &str) -> (Vec<String>, String) {
        (vec!["ns".to_string()], name.to_string())
    }

    #[test]
    fn a_publish_replaces_the_subscribes_of_its_track_until_subscribe_ok() {
        // Arrange
        let mut pending = TrackSubscriptions::default();
        pending.sent(SubscriptionRequest::Subscribe, 0, track("a"));
        pending.sent(SubscriptionRequest::Subscribe, 2, track("a"));
        let mut answered = TrackSubscriptions::default();
        answered.sent(SubscriptionRequest::Subscribe, 0, track("a"));
        answered.subscribe_ok_received(0);
        answered.sent(SubscriptionRequest::Subscribe, 2, track("a"));

        // Act
        let while_pending = pending.received(SubscriptionRequest::Publish, 1, track("a"));
        let once_answered = answered.received(SubscriptionRequest::Publish, 1, track("a"));

        // Assert: draft-18 §5.1
        assert_eq!(while_pending, Admission::Replaces(vec![0, 2]));
        assert!(!pending.subscribe_ok_received(0));
        assert_eq!(once_answered, Admission::Duplicate);
    }

    #[test]
    fn a_subscribe_and_a_publish_of_a_track_never_share_a_role() {
        // Arrange
        let mut subscriptions = TrackSubscriptions::default();
        subscriptions.sent(SubscriptionRequest::Publish, 0, track("a"));

        // Act
        let subscribe = subscriptions.received(SubscriptionRequest::Subscribe, 1, track("a"));
        let other_role = subscriptions.received(SubscriptionRequest::Publish, 3, track("a"));
        let crossing_subscribe = subscriptions.sent(SubscriptionRequest::Subscribe, 2, track("a"));
        let other_track = subscriptions.received(SubscriptionRequest::Subscribe, 5, track("b"));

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
        subscriptions.received(SubscriptionRequest::Subscribe, 1, track("a"));
        subscriptions.sent(SubscriptionRequest::Publish, 2, track("b"));
        subscriptions.received(SubscriptionRequest::Publish, 3, track("b"));

        // Act
        let sent_subscribe = subscriptions.sent(SubscriptionRequest::Subscribe, 4, track("a"));
        let received_subscribe =
            subscriptions.received(SubscriptionRequest::Subscribe, 5, track("a"));
        let sent_publish = subscriptions.sent(SubscriptionRequest::Publish, 6, track("b"));
        let received_publish = subscriptions.received(SubscriptionRequest::Publish, 7, track("b"));

        // Assert
        assert!(sent_subscribe);
        assert_eq!(received_subscribe, Admission::Admitted);
        assert!(sent_publish);
        assert_eq!(received_publish, Admission::Admitted);
    }

    #[test]
    fn a_track_is_free_again_once_its_subscriptions_end() {
        // Arrange
        let mut subscriptions = TrackSubscriptions::default();
        subscriptions.received(SubscriptionRequest::Subscribe, 1, track("a"));
        subscriptions.received(SubscriptionRequest::Subscribe, 3, track("a"));

        // Act: the track stays held until its last subscription ends
        subscriptions.ended(3);
        let while_held = subscriptions.sent(SubscriptionRequest::Publish, 0, track("a"));
        subscriptions.ended(1);
        let once_ended = subscriptions.sent(SubscriptionRequest::Publish, 2, track("a"));

        // Assert
        assert!(!while_held);
        assert!(once_ended);
    }

    /// Each test runs over both drafts; on draft-14, which has no
    /// DUPLICATE_SUBSCRIPTION, a refusal arrives as INTERNAL_ERROR.
    mod sessions {
        use crate::{
            RequestErrorCode, RequestFailure, Session, SessionEvent, Subscription, Version,
            modules::test_support::{
                DRAFTS, accept_publish, connected_sessions, next_event, published_track_over,
                subscribed_track, within,
            },
            object::ContentExists,
            publish::{PublishDoneCode, PublishOption},
            subscribe::{FilterType, SubscribeOption},
        };

        /// Makes `session` send what a peer that keeps no account of its
        /// subscriptions would.
        fn forget_subscriptions(session: &Session) {
            session
                .context()
                .connection()
                .control
                .forget_track_subscriptions();
        }

        async fn subscribe(session: &Session) -> Result<Subscription, RequestFailure> {
            let mut subscriber = session.subscriber();
            within(subscriber.subscribe("ns".into(), "track".into(), SubscribeOption::default()))
                .await
        }

        async fn publish(session: &Session) -> Result<Subscription, RequestFailure> {
            let publisher = session.publisher();
            within(publisher.publish("ns".into(), "track".into(), PublishOption::default())).await
        }

        async fn accept_subscribe(session: &Session) {
            let SessionEvent::Subscribe(handler) = next_event(session).await else {
                panic!("expected SUBSCRIBE");
            };
            handler.ok(0, ContentExists::False).await.unwrap();
        }

        fn refused_as_duplicate(
            result: &Result<Subscription, RequestFailure>,
            version: Version,
        ) -> bool {
            let expected = match version {
                Version::Draft14 => RequestErrorCode::InternalError,
                Version::Draft18 => RequestErrorCode::DuplicateSubscription,
            };
            matches!(result, Err(RequestFailure::Rejected { code, .. }) if *code == expected)
        }

        #[tokio::test]
        async fn a_subscribe_arriving_while_a_publish_of_its_track_is_pending_is_refused() {
            for version in DRAFTS {
                // Arrange
                let (client, server) = connected_sessions("p1-pending-publish", version).await;
                let publisher = client.publisher();
                let publishing = tokio::spawn(async move {
                    publisher
                        .publish("ns".into(), "track".into(), PublishOption::default())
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
                    .ok(128, FilterType::LargestObject, true)
                    .await
                    .unwrap();
                within(publishing).await.unwrap().unwrap();
            }
        }

        #[tokio::test]
        async fn a_subscribe_of_a_track_the_session_publishes_is_refused() {
            for version in DRAFTS {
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
        async fn a_second_subscribe_of_a_track_is_accepted() {
            for version in DRAFTS {
                // Arrange
                let track = subscribed_track("second-subscribe", version).await;

                // Act
                let (subscribed, ()) =
                    tokio::join!(subscribe(&track.client), accept_subscribe(&track.server));

                // Assert
                subscribed.unwrap();
            }
        }

        #[tokio::test]
        async fn a_publish_arriving_while_a_subscribe_of_its_track_is_pending_withdraws_the_subscribe()
         {
            for version in DRAFTS {
                // Arrange
                let (client, server) = connected_sessions("s1-pending-subscribe", version).await;
                let mut subscriber = client.subscriber();
                let subscribing = tokio::spawn(async move {
                    subscriber
                        .subscribe("ns".into(), "track".into(), SubscribeOption::default())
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
                        publisher.publish("ns".into(), "track".into(), PublishOption::default()),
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
        async fn a_second_publish_of_a_track_is_accepted() {
            for version in DRAFTS {
                // Arrange
                let track = published_track_over("second-publish", version).await;

                // Act
                let (published, _) =
                    tokio::join!(publish(&track.client), accept_publish(&track.server));

                // Assert
                published.unwrap();
            }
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
    }

    /// The peer's answer to a SUBSCRIBE that its PUBLISH of the track
    /// crossed, on draft-18, where the two travel on separate streams.
    mod crossed_subscribe_answer {
        use std::{
            fmt,
            sync::{
                Arc, Mutex,
                atomic::{AtomicBool, Ordering},
            },
            task::{Context, Poll, Waker},
        };

        use async_trait::async_trait;
        use bytes::BytesMut;
        use tokio::io::ReadBuf;

        use crate::{
            RequestErrorCode, RequestFailure, SessionEvent,
            modules::{
                test_support::{
                    accept_publish, in_memory_draft18_sessions_wrapping, next_event, within,
                },
                transport::{
                    application_protocol::NegotiatedProtocol,
                    read_error::ReadError,
                    transport_addresses::TransportAddresses,
                    transport_connection::{
                        BoxedConnection, BoxedReceiveStream, BoxedSendStream, DatagramDelivery,
                        TransportClose, TransportConnection,
                    },
                    transport_receive_stream::TransportReceiveStream,
                    transport_send_stream::{TransportSendError, TransportSendStream},
                    transport_stats::TransportStats,
                },
            },
            publish::PublishOption,
            subscribe::SubscribeOption,
        };

        /// Runtime seeds: `tokio::select!` takes either of two ready
        /// branches, by the seed.
        const SEEDS: u64 = 16;

        /// Holds back what the peer sent on a stream until this side resets
        /// the stream.
        #[derive(Debug, Default)]
        struct Gate {
            open: AtomicBool,
            waker: Mutex<Option<Waker>>,
        }

        impl Gate {
            fn open(&self) {
                self.open.store(true, Ordering::SeqCst);
                if let Some(waker) = self.waker.lock().unwrap().take() {
                    waker.wake();
                }
            }
        }

        /// The client's transport: once `armed`, the peer's answer on a
        /// stream the client opens shows only as the client resets the
        /// stream, as an answer arriving the instant the client withdraws
        /// its request.
        #[derive(Debug)]
        struct AnswerAtWithdrawal {
            inner: BoxedConnection,
            armed: Arc<AtomicBool>,
        }

        #[async_trait]
        impl TransportConnection for AnswerAtWithdrawal {
            async fn closed(&self) -> TransportClose {
                self.inner.closed().await
            }

            fn close(&self, code: u32, reason: &str) {
                self.inner.close(code, reason);
            }

            async fn open_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
                let (send, receive) = self.inner.open_bi().await?;
                if !self.armed.load(Ordering::SeqCst) {
                    return Ok((send, receive));
                }
                let gate = Arc::new(Gate::default());
                Ok((
                    Box::new(OpensGateOnReset {
                        inner: send,
                        gate: gate.clone(),
                    }),
                    Box::new(Gated {
                        inner: receive,
                        gate,
                    }),
                ))
            }

            async fn try_open_bi(
                &self,
            ) -> anyhow::Result<Option<(BoxedSendStream, BoxedReceiveStream)>> {
                self.inner.try_open_bi().await
            }

            async fn accept_bi(&self) -> anyhow::Result<(BoxedSendStream, BoxedReceiveStream)> {
                self.inner.accept_bi().await
            }

            async fn open_uni(&self) -> anyhow::Result<BoxedSendStream> {
                self.inner.open_uni().await
            }

            async fn accept_uni(&self) -> anyhow::Result<BoxedReceiveStream> {
                self.inner.accept_uni().await
            }

            fn send_datagram(&self, bytes: BytesMut) -> anyhow::Result<DatagramDelivery> {
                self.inner.send_datagram(bytes)
            }

            async fn receive_datagram(&self) -> anyhow::Result<BytesMut> {
                self.inner.receive_datagram().await
            }

            fn stats(&self) -> TransportStats {
                self.inner.stats()
            }

            fn addresses(&self) -> TransportAddresses {
                self.inner.addresses()
            }

            fn negotiated_protocol(&self) -> NegotiatedProtocol {
                self.inner.negotiated_protocol()
            }
        }

        struct Gated {
            inner: BoxedReceiveStream,
            gate: Arc<Gate>,
        }

        impl fmt::Debug for Gated {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct("Gated").finish_non_exhaustive()
            }
        }

        impl TransportReceiveStream for Gated {
            fn poll_read<'a, 'b>(
                &mut self,
                cx: &mut Context<'a>,
                buf: &mut ReadBuf<'b>,
            ) -> Poll<Result<(), ReadError>> {
                if !self.gate.open.load(Ordering::SeqCst) {
                    *self.gate.waker.lock().unwrap() = Some(cx.waker().clone());
                    if !self.gate.open.load(Ordering::SeqCst) {
                        return Poll::Pending;
                    }
                }
                self.inner.poll_read(cx, buf)
            }

            fn stop(&mut self, error_code: u64) {
                self.inner.stop(error_code);
            }
        }

        struct OpensGateOnReset {
            inner: BoxedSendStream,
            gate: Arc<Gate>,
        }

        impl fmt::Debug for OpensGateOnReset {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct("OpensGateOnReset").finish_non_exhaustive()
            }
        }

        #[async_trait]
        impl TransportSendStream for OpensGateOnReset {
            async fn send(&mut self, buffer: &BytesMut) -> Result<(), TransportSendError> {
                self.inner.send(buffer).await
            }

            fn close(&mut self) -> Result<(), TransportSendError> {
                self.inner.close()
            }

            async fn reset(&mut self, error_code: u64) -> Result<(), TransportSendError> {
                self.gate.open();
                self.inner.reset(error_code).await
            }

            fn set_priority(&mut self, priority: i32) -> Result<(), TransportSendError> {
                self.inner.set_priority(priority)
            }

            fn poll_stopped(&mut self, cx: &mut Context<'_>) -> Poll<Option<u64>> {
                self.inner.poll_stopped(cx)
            }

            fn is_stopped(&mut self) -> bool {
                self.inner.is_stopped()
            }
        }

        #[test]
        fn a_refusal_read_after_the_subscribe_was_withdrawn_for_a_publish_reports_the_withdrawal() {
            for seed in 0..SEEDS {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .start_paused(true)
                    .rng_seed(tokio::runtime::RngSeed::from_bytes(&seed.to_le_bytes()))
                    .build()
                    .unwrap()
                    .block_on(async {
                        // Arrange: the peer refuses the SUBSCRIBE, then PUBLISHes the track; the client reads the refusal only as it withdraws the SUBSCRIBE for that PUBLISH
                        let armed = Arc::new(AtomicBool::new(false));
                        let client_armed = armed.clone();
                        let (client, server) = in_memory_draft18_sessions_wrapping(move |inner| {
                            Box::new(AnswerAtWithdrawal {
                                inner,
                                armed: client_armed,
                            })
                        })
                        .await;
                        armed.store(true, Ordering::SeqCst);
                        let mut subscriber = client.subscriber();
                        let subscribing = tokio::spawn(async move {
                            subscriber
                                .subscribe("ns".into(), "track".into(), SubscribeOption::default())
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
                                    "ns".into(),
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
    }

    mod properties {
        use proptest::{collection::vec, prelude::*};

        use super::super::{Admission, SubscriptionRequest, TrackSubscriptions};

        /// Few tracks, so requests often meet on one.
        const TRACKS: u8 = 2;

        #[derive(Debug, Clone)]
        enum Step {
            Sent(SubscriptionRequest, u8),
            Received(SubscriptionRequest, u8),
            /// SUBSCRIBE_OK for the request of an earlier step.
            SubscribeOk(prop::sample::Index),
            /// The end of the request of an earlier step.
            Ended(prop::sample::Index),
        }

        #[derive(Debug, Clone, PartialEq)]
        struct Live {
            request_id: u64,
            request: SubscriptionRequest,
            /// This side's role: subscriber for a SUBSCRIBE it sent or a
            /// PUBLISH it received.
            subscribes: bool,
            track: u8,
            awaiting_subscribe_ok: bool,
        }

        /// The live subscriptions as a list searched in full each time.
        #[derive(Default)]
        struct Model(Vec<Live>);

        impl Model {
            /// The Request IDs of the live subscriptions to `track` in the
            /// role `subscribes` that the other kind of request than
            /// `request` started, and whether all of them await SUBSCRIBE_OK.
            fn crossing(
                &self,
                request: SubscriptionRequest,
                subscribes: bool,
                track: u8,
            ) -> (Vec<u64>, bool) {
                let crossing: Vec<&Live> = self
                    .0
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
                self.0.push(Live {
                    request_id,
                    request,
                    subscribes,
                    track,
                    awaiting_subscribe_ok: subscribes,
                });
                true
            }

            /// P1 and P2: a SUBSCRIBE meeting this side's PUBLISH is
            /// refused. S1: a PUBLISH meeting only Pending SUBSCRIBEs of
            /// this side replaces them. S2: a PUBLISH meeting an answered
            /// SUBSCRIBE is refused.
            fn received(
                &mut self,
                request: SubscriptionRequest,
                request_id: u64,
                track: u8,
            ) -> Admission {
                let subscribes = request == SubscriptionRequest::Publish;
                let (crossing, pending) = self.crossing(request, subscribes, track);
                let admission = if crossing.is_empty() {
                    Admission::Admitted
                } else if request == SubscriptionRequest::Publish && pending {
                    Admission::Replaces(crossing)
                } else {
                    return Admission::Duplicate;
                };
                if let Admission::Replaces(replaced) = &admission {
                    for &subscribe_id in replaced {
                        self.ended(subscribe_id);
                    }
                }
                self.0.push(Live {
                    request_id,
                    request,
                    subscribes,
                    track,
                    awaiting_subscribe_ok: false,
                });
                admission
            }

            fn subscribe_ok_received(&mut self, request_id: u64) -> bool {
                let live = self.0.iter_mut().find(|live| live.request_id == request_id);
                live.map(|live| live.awaiting_subscribe_ok = false)
                    .is_some()
            }

            fn ended(&mut self, request_id: u64) {
                self.0.retain(|live| live.request_id != request_id);
            }
        }

        fn request() -> impl Strategy<Value = SubscriptionRequest> {
            prop_oneof![
                Just(SubscriptionRequest::Subscribe),
                Just(SubscriptionRequest::Publish)
            ]
        }

        fn step() -> impl Strategy<Value = Step> {
            prop_oneof![
                (request(), 0..TRACKS).prop_map(|(request, track)| Step::Sent(request, track)),
                (request(), 0..TRACKS).prop_map(|(request, track)| Step::Received(request, track)),
                any::<prop::sample::Index>().prop_map(Step::SubscribeOk),
                any::<prop::sample::Index>().prop_map(Step::Ended),
            ]
        }

        fn track(id: u8) -> (Vec<String>, String) {
            (vec!["ns".to_string()], id.to_string())
        }

        proptest! {
            #[test]
            fn the_registry_answers_as_a_search_of_the_live_subscriptions(
                steps in vec(step(), 1..40)
            ) {
                let mut registry = TrackSubscriptions::default();
                let mut model = Model::default();
                for (request_id, step) in (0u64..).zip(steps) {
                    match step {
                        Step::Sent(request, id) => prop_assert_eq!(
                            registry.sent(request, request_id, track(id)),
                            model.sent(request, request_id, id)
                        ),
                        Step::Received(request, id) => prop_assert_eq!(
                            registry.received(request, request_id, track(id)),
                            model.received(request, request_id, id)
                        ),
                        Step::SubscribeOk(earlier) => {
                            let earlier = earlier.index(request_id.max(1) as usize) as u64;
                            prop_assert_eq!(
                                registry.subscribe_ok_received(earlier),
                                model.subscribe_ok_received(earlier)
                            );
                        }
                        Step::Ended(earlier) => {
                            let earlier = earlier.index(request_id.max(1) as usize) as u64;
                            registry.ended(earlier);
                            model.ended(earlier);
                        }
                    }
                }
            }
        }
    }
}

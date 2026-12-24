use tokio::task::JoinHandle;

use crate::modules::{
    control_plane::{
        relay_context::RelayContext, sequences::subscribe::track_creation_task::TrackCreationTask,
    },
    directory::LostTrack,
    domain::session_peer::SessionPeer,
};

pub(crate) struct LostTrackLookupJob {
    join_handle: JoinHandle<()>,
}

impl LostTrackLookupJob {
    pub(crate) fn run(ctx: RelayContext) -> Self {
        let mut lost_tracks = ctx.directory.lost_tracks();
        let join_handle = tokio::spawn(async move {
            while let Some(LostTrack {
                entry,
                waiting_session_id,
                requester,
                attempt,
            }) = lost_tracks.recv().await
            {
                tracing::debug!(
                    track_namespace = %entry.track_key.track_namespace,
                    track_name = %entry.track_key.track_name,
                    "looking up publishers again for a track"
                );
                // A lookup for a client is for a track without a producer,
                // unless one joined meanwhile. The next publisher's ingest
                // clears this; without one the cache is purged even if the
                // viewers leave during the lookup.
                if requester == SessionPeer::Client
                    && ctx.directory.track_state(&entry.track_key).is_none()
                {
                    ctx.cache_store.publisher_left(&entry.track_key);
                }
                let _task = TrackCreationTask::run(
                    ctx.clone(),
                    waiting_session_id,
                    requester,
                    entry,
                    attempt,
                    None,
                );
            }
        });
        Self { join_handle }
    }
}

impl Drop for LostTrackLookupJob {
    fn drop(&mut self) {
        self.join_handle.abort();
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use moqt::{RequestErrorCode, object::ContentExists, publish::PublishDoneCode};
    use tokio::{
        sync::{
            Notify,
            oneshot::{self, error::TryRecvError},
        },
        task::JoinHandle,
    };

    use super::*;
    use crate::modules::{
        auth::verified_token::VerifiedToken,
        control_plane::{
            sequences::subscribe::pending_producer_task::{PATIENCE, subscribe_publishers},
            upstream_publisher_resolver::{ResolvedPublisher, UpstreamPublisher},
        },
        control_plane::{
            sequences::{
                subscribe::{Subscribe, SubscribeStep, WaitEnd},
                upstream_publish_done::UpstreamPublishDone,
            },
            session_workers::session_cleanup::cleanup_session,
        },
        directory::{
            TrackLookup,
            publisher_search::{Attempt, CreationFailure},
            track::{ProducerState, SubscriptionInitiator},
        },
        domain::{
            publish_done_reason::PublishDoneReason, publisher_id::PublisherId,
            publisher_match::PublisherMatch, session_id::SessionId, track_key::TrackKey,
        },
        session::{Session, session_repository::NewSession},
        test_support::{
            directory_fixtures::{
                active_upstream, delivery_control, downstream_subscription, producer_with,
                register_downstream, start_attempt,
            },
            in_memory_route_registry::InMemoryRouteRegistry,
            mock_session::{
                MockSubscribeHandler, RecordedControlMessages, detached_session_repository,
                mock_session_failing_subscribe, recorded_session_answering_subscribe,
                recorded_session_answering_subscribe_after, recorded_session_refusing_subscribe,
                recorded_session_refusing_subscribe_after, wait_until,
            },
            ns,
            relay_harness::fixtures::{
                cached_object::insert_closed_group, subscription::upstream_subscription,
            },
            steps::settle,
            within,
        },
    };

    const VIEWER_SESSION: SessionId = 2;
    const SUBSCRIBE_ID: u64 = 100;
    const RELAY_CONSUMER_SESSION: SessionId = 6;
    const LOST_PUBLISHER_SESSION: SessionId = 3;
    const LOST_REQUEST_ID: u64 = 42;
    const CLIENT_PUBLISHER_SESSION: SessionId = 4;
    const RELAY_B_SESSION: SessionId = 12;
    const RELAY_C_SESSION: SessionId = 13;
    const RELAY_A_SESSION: SessionId = 11;

    fn track_key() -> TrackKey {
        TrackKey::new(ns("ns"), "track")
    }

    struct Relay {
        ctx: RelayContext,
        registry: Arc<InMemoryRouteRegistry>,
        track_key: TrackKey,
        viewer: oneshot::Receiver<PublishDoneReason>,
        _job: LostTrackLookupJob,
    }

    impl Relay {
        /// A client watches `track_key`, fed only by a `lost_peer` publisher.
        async fn watching(track_key: TrackKey, lost_peer: SessionPeer) -> Self {
            let registry = Arc::new(InMemoryRouteRegistry::default());
            let ctx = RelayContext::for_test_on(
                Arc::new(tokio::sync::Mutex::new(detached_session_repository())),
                registry.clone(),
            );
            ctx.directory.register_upstream_subscription(
                track_key.clone(),
                LOST_PUBLISHER_SESSION,
                producer_with(ProducerState {
                    subscription: upstream_subscription(LOST_REQUEST_ID),
                    peer: lost_peer,
                    ..active_upstream(SubscriptionInitiator::Subscriber)
                }),
            );
            let viewer = subscribe(&ctx, &track_key, VIEWER_SESSION, SessionPeer::Client);
            Self {
                _job: LostTrackLookupJob::run(ctx.clone()),
                ctx,
                registry,
                track_key,
                viewer,
            }
        }

        async fn connect(
            &self,
            session_id: SessionId,
            peer: SessionPeer,
            session: Box<dyn Session>,
        ) {
            self.ctx.forwarder.repository.lock().await.add(NewSession {
                session_id,
                session,
                session_span: tracing::Span::none(),
                peer,
                verified_token: VerifiedToken::full_access(),
            });
        }

        async fn connect_relay(
            &self,
            relay_id: &str,
            session_id: SessionId,
            session: Box<dyn Session>,
        ) {
            self.connect(session_id, SessionPeer::Relay, session).await;
            self.ctx
                .inter_relay_connection_manager
                .record_dialed(relay_id, session_id);
        }

        /// Relay B publishes the namespace and answers with `session`.
        async fn publish_on_relay_b(&self, session: Box<dyn Session>) {
            self.connect_relay("relay-b", RELAY_B_SESSION, session)
                .await;
            self.registry
                .add_namespace_publisher_relay(&ns("ns"), "relay-b");
        }

        async fn end_publisher(&self, reason: PublishDoneReason) {
            UpstreamPublishDone
                .finish(&self.ctx, LOST_PUBLISHER_SESSION, LOST_REQUEST_ID, reason)
                .await;
        }

        async fn lose_publisher(&self) {
            self.end_publisher(PublishDoneReason::publisher_session_closed())
                .await;
        }

        async fn wait_for_producer(&self, session_id: SessionId) {
            wait_until(|| {
                self.ctx
                    .directory
                    .track_state(&self.track_key)
                    .is_some_and(|track| track.producers.into_keys().eq([session_id]))
            })
            .await
            .expect("the publisher found should feed the track");
        }

        async fn wait_for_track_end(&self) {
            wait_until(|| !self.ctx.directory.has_track(&self.track_key))
                .await
                .expect("the track should end");
        }
    }

    fn subscribe(
        ctx: &RelayContext,
        track_key: &TrackKey,
        session_id: SessionId,
        peer: SessionPeer,
    ) -> oneshot::Receiver<PublishDoneReason> {
        register_downstream(
            &ctx.directory,
            session_id,
            SUBSCRIBE_ID,
            peer,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap()
        .stop_receiver
    }

    async fn wait_for_subscribe(recorded: &RecordedControlMessages) {
        wait_until(|| recorded.subscribed_track_names() == ["track"])
            .await
            .expect("the publisher should receive one SUBSCRIBE");
    }

    #[tokio::test]
    async fn a_viewer_stays_when_its_upstream_relay_loses_the_publisher_to_another_relay() {
        // Arrange
        let mut relay = Relay::watching(track_key(), SessionPeer::Relay).await;
        let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay.publish_on_relay_b(session).await;

        // Act
        relay.lose_publisher().await;

        // Assert
        relay.wait_for_producer(RELAY_B_SESSION).await;
        assert_eq!(relay.viewer.try_recv(), Err(TryRecvError::Empty));
    }

    #[tokio::test]
    async fn a_viewer_stays_when_its_client_publisher_leaves_for_another_relay() {
        // Arrange
        let mut relay = Relay::watching(track_key(), SessionPeer::Client).await;
        let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay.publish_on_relay_b(session).await;

        // Act
        cleanup_session(LOST_PUBLISHER_SESSION, &relay.ctx).await;

        // Assert
        relay.wait_for_producer(RELAY_B_SESSION).await;
        assert_eq!(relay.viewer.try_recv(), Err(TryRecvError::Empty));
    }

    #[tokio::test]
    async fn a_viewer_ends_when_no_other_publisher_remains() {
        // Arrange
        let mut relay = Relay::watching(track_key(), SessionPeer::Relay).await;

        // Act
        relay.lose_publisher().await;

        // Assert
        relay.wait_for_track_end().await;
        assert_eq!(
            relay.viewer.try_recv(),
            Ok(PublishDoneReason::publisher_session_closed())
        );
    }

    #[tokio::test]
    async fn a_publisher_that_ends_its_track_ends_the_viewer_without_a_lookup() {
        // Arrange
        let mut relay = Relay::watching(track_key(), SessionPeer::Relay).await;
        let (session, relay_b) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay.publish_on_relay_b(session).await;
        let track_ended = PublishDoneReason {
            status_code: PublishDoneCode::TrackEnded,
            error_reason: "track ended".to_string(),
        };

        // Act
        relay.end_publisher(track_ended.clone()).await;

        // Assert
        assert_eq!(relay.viewer.try_recv(), Ok(track_ended));
        assert!(!relay.ctx.directory.has_track(&relay.track_key));
        assert!(relay_b.subscribed_track_names().is_empty());
    }

    #[tokio::test]
    async fn a_viewer_waits_for_a_publisher_of_an_ancestor_namespace() {
        // Arrange
        let track_key = TrackKey::new(ns("ns/sub"), "track");
        let mut relay = Relay::watching(track_key, SessionPeer::Relay).await;
        let answer = Arc::new(Notify::new());
        let (session, relay_b) = recorded_session_answering_subscribe_after(answer.clone());
        relay.publish_on_relay_b(session).await;

        // Act
        relay.lose_publisher().await;
        wait_for_subscribe(&relay_b).await;
        let while_unanswered = relay.viewer.try_recv();
        answer.notify_one();

        // Assert
        relay.wait_for_producer(RELAY_B_SESSION).await;
        assert_eq!(while_unanswered, Err(TryRecvError::Empty));
        assert_eq!(relay.viewer.try_recv(), Err(TryRecvError::Empty));
    }

    #[tokio::test]
    async fn a_refused_lookup_is_followed_by_one_that_finds_a_later_publisher() {
        // Arrange: relay C publishes while relay B's refusal is under way
        let mut relay = Relay::watching(track_key(), SessionPeer::Relay).await;
        let refusal = Arc::new(Notify::new());
        let (session, relay_b) = recorded_session_refusing_subscribe_after(
            refusal.clone(),
            RequestErrorCode::TrackDoesNotExist,
        );
        relay.publish_on_relay_b(session).await;
        let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay
            .connect_relay("relay-c", RELAY_C_SESSION, session)
            .await;

        // Act
        relay.lose_publisher().await;
        wait_for_subscribe(&relay_b).await;
        relay
            .registry
            .remove_namespace_publisher_relay(&ns("ns"), "relay-b");
        relay
            .registry
            .add_namespace_publisher_relay(&ns("ns"), "relay-c");
        refusal.notify_one();

        // Assert
        relay.wait_for_producer(RELAY_C_SESSION).await;
        assert_eq!(relay.viewer.try_recv(), Err(TryRecvError::Empty));
    }

    #[tokio::test]
    async fn a_viewer_ends_after_three_refused_lookups() {
        // Arrange
        let mut relay = Relay::watching(track_key(), SessionPeer::Relay).await;
        let (session, relay_b) =
            recorded_session_refusing_subscribe(RequestErrorCode::TrackDoesNotExist);
        relay.publish_on_relay_b(session).await;

        // Act
        relay.lose_publisher().await;

        // Assert
        relay.wait_for_track_end().await;
        assert_eq!(relay_b.subscribed_track_names(), ["track"; 3]);
        assert_eq!(
            relay.viewer.try_recv(),
            Ok(PublishDoneReason::publisher_session_closed())
        );
    }

    #[tokio::test]
    async fn a_publisher_that_timed_out_while_another_fed_the_track_does_not_stop_the_lookup() {
        // Arrange
        let mut relay = Relay::watching(track_key(), SessionPeer::Relay).await;
        let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay.publish_on_relay_b(session).await;
        let entry = relay.ctx.directory.track_entry(&relay.track_key).unwrap();
        let attempt = start_attempt(&relay.ctx.directory, &entry, Attempt::EXACT_CLIENT);
        relay.ctx.directory.pending_producer_ended(
            &entry,
            Some(moqt::RequestFailure::Timeout.into()),
            attempt,
        );

        // Act
        relay.lose_publisher().await;

        // Assert
        relay.wait_for_producer(RELAY_B_SESSION).await;
        assert_eq!(relay.viewer.try_recv(), Err(TryRecvError::Empty));
    }

    #[tokio::test]
    async fn a_client_subscribing_as_the_last_viewer_leaves_gets_the_publisher_found() {
        // Arrange
        let relay = Relay::watching(track_key(), SessionPeer::Relay).await;
        let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay.publish_on_relay_b(session).await;
        let directory = &relay.ctx.directory;

        // Act: all before the job runs
        directory.end_upstream_subscription(
            LOST_PUBLISHER_SESSION,
            LOST_REQUEST_ID,
            PublishDoneReason::publisher_session_closed(),
        );
        let lookup = directory.track_or_begin_creation(
            &relay.track_key,
            VIEWER_SESSION,
            SessionPeer::Client,
        );
        directory.remove_downstream_subscription(VIEWER_SESSION, SUBSCRIBE_ID);

        // Assert
        assert!(matches!(lookup, TrackLookup::Creating(..)));
        relay.wait_for_producer(RELAY_B_SESSION).await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_cache_is_purged_when_the_last_viewer_leaves_during_the_lookup() {
        // Arrange
        let relay = Relay::watching(track_key(), SessionPeer::Relay).await;
        let (session, relay_b) = recorded_session_answering_subscribe_after(Arc::default());
        relay.publish_on_relay_b(session).await;
        let cache = relay.ctx.cache_store.get_or_create(&relay.track_key);
        insert_closed_group(&cache, 0, &[0]);

        // Act
        relay.lose_publisher().await;
        wait_for_subscribe(&relay_b).await;
        relay
            .ctx
            .directory
            .remove_downstream_subscription(VIEWER_SESSION, SUBSCRIBE_ID);
        tokio::time::advance(Duration::from_secs(10)).await;
        cache.evict(Duration::from_secs(3600));

        // Assert
        assert!(cache.is_empty());
    }

    #[tokio::test]
    async fn a_relay_consumer_ends_when_the_lookup_finds_only_a_relay() {
        // Arrange
        let mut relay = Relay::watching(track_key(), SessionPeer::Client).await;
        let mut relay_consumer = subscribe(
            &relay.ctx,
            &relay.track_key,
            RELAY_CONSUMER_SESSION,
            SessionPeer::Relay,
        );
        let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay.publish_on_relay_b(session).await;

        // Act
        relay.lose_publisher().await;

        // Assert
        assert_eq!(
            within(&mut relay_consumer).await,
            Ok(PublishDoneReason::publisher_session_closed())
        );
        relay.wait_for_producer(RELAY_B_SESSION).await;
        assert_eq!(relay.viewer.try_recv(), Err(TryRecvError::Empty));
    }

    #[tokio::test]
    async fn a_relay_consumer_stays_when_the_lookup_finds_a_client_publisher() {
        // Arrange
        let mut relay = Relay::watching(track_key(), SessionPeer::Client).await;
        let mut relay_consumer = subscribe(
            &relay.ctx,
            &relay.track_key,
            RELAY_CONSUMER_SESSION,
            SessionPeer::Relay,
        );
        let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay
            .connect(CLIENT_PUBLISHER_SESSION, SessionPeer::Client, session)
            .await;
        relay.ctx.namespaces.state().publish(
            CLIENT_PUBLISHER_SESSION,
            SessionPeer::Client,
            0,
            &ns("ns"),
        );

        // Act
        relay.lose_publisher().await;

        // Assert
        relay.wait_for_producer(CLIENT_PUBLISHER_SESSION).await;
        assert_eq!(relay_consumer.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(relay.viewer.try_recv(), Err(TryRecvError::Empty));
    }

    /// A client viewer and a relay subscriber are connected to a relay that
    /// has no track yet.
    async fn relay_without_a_track() -> (RelayContext, Relay) {
        let registry = Arc::new(InMemoryRouteRegistry::default());
        let ctx = RelayContext::for_test_on(
            Arc::new(tokio::sync::Mutex::new(detached_session_repository())),
            registry.clone(),
        );
        let relay = Relay {
            _job: LostTrackLookupJob::run(ctx.clone()),
            ctx: ctx.clone(),
            registry,
            track_key: track_key(),
            viewer: oneshot::channel().1,
        };
        for (session_id, peer) in [
            (VIEWER_SESSION, SessionPeer::Client),
            (RELAY_CONSUMER_SESSION, SessionPeer::Relay),
        ] {
            let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
            relay.connect(session_id, peer, session).await;
        }
        (ctx, relay)
    }

    impl Relay {
        async fn publish_on_relay_a(&self, session: Box<dyn Session>) {
            self.connect_relay("relay-a", RELAY_A_SESSION, session)
                .await;
            self.registry
                .add_namespace_publisher_relay(&ns("ns"), "relay-a");
        }

        fn move_publisher_from_relay_a_to_b(&self) {
            move_publisher_from_relay_a_to_b(&self.registry);
        }
    }

    fn move_publisher_from_relay_a_to_b(registry: &InMemoryRouteRegistry) {
        registry.remove_namespace_publisher_relay(&ns("ns"), "relay-a");
        registry.add_namespace_publisher_relay(&ns("ns"), "relay-b");
    }

    /// Serves one SUBSCRIBE to its answer and returns why it was refused.
    async fn answer(
        ctx: RelayContext,
        session_id: SessionId,
        handler: MockSubscribeHandler,
    ) -> Option<CreationFailure> {
        let mut failure = None;
        let mut step = Subscribe.begin(&ctx, session_id, Box::new(handler)).await;
        while let SubscribeStep::Waiting(pending, wait) = step {
            let end = wait.run().await;
            if let WaitEnd::Failed(failed) = &end {
                failure = Some(failed.clone());
            }
            step = Subscribe.resume(&ctx, session_id, pending, end).await;
        }
        failure
    }

    fn view(ctx: &RelayContext) -> (MockSubscribeHandler, JoinHandle<Option<CreationFailure>>) {
        let handler = MockSubscribeHandler::default();
        let answered = tokio::spawn(answer(ctx.clone(), VIEWER_SESSION, handler.clone()));
        (handler, answered)
    }

    fn refused(code: RequestErrorCode) -> Option<CreationFailure> {
        Some(CreationFailure {
            code,
            reason: "refused".to_string(),
        })
    }

    #[tokio::test]
    async fn a_new_viewer_refused_by_the_relay_the_publisher_left_is_served_by_the_next_one() {
        // Arrange: the publisher moves to relay B while relay A is asked
        let (ctx, relay) = relay_without_a_track().await;
        let refusal = Arc::new(Notify::new());
        let (session, relay_a) = recorded_session_refusing_subscribe_after(
            refusal.clone(),
            RequestErrorCode::TrackDoesNotExist,
        );
        relay.publish_on_relay_a(session).await;
        let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay
            .connect_relay("relay-b", RELAY_B_SESSION, session)
            .await;

        // Act
        let (handler, answered) = view(&ctx);
        wait_for_subscribe(&relay_a).await;
        relay.move_publisher_from_relay_a_to_b();
        refusal.notify_one();

        // Assert
        assert_eq!(within(answered).await.unwrap(), None);
        assert_eq!(handler.subscribe_oks.lock().unwrap().len(), 1);
        assert_eq!(relay_a.subscribed_track_names(), ["track"]);
    }

    #[tokio::test]
    async fn a_new_viewer_gets_the_refusal_of_the_only_publisher_after_one_subscribe() {
        // Arrange
        let (ctx, relay) = relay_without_a_track().await;
        let (session, relay_a) =
            recorded_session_refusing_subscribe(RequestErrorCode::Unauthorized);
        relay.publish_on_relay_a(session).await;

        // Act
        let (handler, answered) = view(&ctx);
        let failure = within(answered).await.unwrap();

        // Assert
        assert_eq!(failure, refused(RequestErrorCode::Unauthorized));
        assert_eq!(
            *handler.subscribe_errors.lock().unwrap(),
            [RequestErrorCode::Unauthorized]
        );
        assert_eq!(relay_a.subscribed_track_names(), ["track"]);
        assert!(!ctx.directory.has_track(&track_key()));
    }

    #[tokio::test]
    async fn a_viewer_whose_publisher_timed_out_is_served_by_another() {
        // Arrange: the publisher moves to relay B as the SUBSCRIBE to A times out
        let (ctx, relay) = relay_without_a_track().await;
        let registry = relay.registry.clone();
        let session = mock_session_failing_subscribe(move || {
            move_publisher_from_relay_a_to_b(&registry);
            moqt::RequestFailure::Timeout
        });
        relay.publish_on_relay_a(session).await;
        let (session, relay_b) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay
            .connect_relay("relay-b", RELAY_B_SESSION, session)
            .await;

        // Act
        let (_handler, answered) = view(&ctx);
        let failure = within(answered).await.unwrap();

        // Assert
        assert_eq!(failure, None);
        assert_eq!(relay_b.subscribed_track_names(), ["track"]);
    }

    #[tokio::test]
    async fn a_malformed_creation_is_not_looked_up_again() {
        // Arrange: the publisher moves to relay B while relay A is asked
        let (ctx, relay) = relay_without_a_track().await;
        let refusal = Arc::new(Notify::new());
        let (session, relay_a) = recorded_session_refusing_subscribe_after(
            refusal.clone(),
            RequestErrorCode::MalformedTrack,
        );
        relay.publish_on_relay_a(session).await;
        let (session, relay_b) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay
            .connect_relay("relay-b", RELAY_B_SESSION, session)
            .await;

        // Act
        let (_handler, answered) = view(&ctx);
        wait_for_subscribe(&relay_a).await;
        relay.move_publisher_from_relay_a_to_b();
        refusal.notify_one();
        let failure = within(answered).await.unwrap();

        // Assert
        assert_eq!(failure, refused(RequestErrorCode::MalformedTrack));
        assert!(relay_b.subscribed_track_names().is_empty());
    }

    #[tokio::test]
    async fn a_viewer_leaving_during_the_new_lookup_leaves_no_track() {
        // Arrange: relay B never answers
        let (ctx, relay) = relay_without_a_track().await;
        let refusal = Arc::new(Notify::new());
        let (session, relay_a) = recorded_session_refusing_subscribe_after(
            refusal.clone(),
            RequestErrorCode::TrackDoesNotExist,
        );
        relay.publish_on_relay_a(session).await;
        let answer = Arc::new(Notify::new());
        let (session, relay_b) = recorded_session_answering_subscribe_after(answer.clone());
        relay
            .connect_relay("relay-b", RELAY_B_SESSION, session)
            .await;
        let SubscribeStep::Waiting(pending, _wait) = Subscribe
            .begin(
                &ctx,
                VIEWER_SESSION,
                Box::new(MockSubscribeHandler::default()),
            )
            .await
        else {
            panic!("the SUBSCRIBE should wait for the track's creation");
        };
        wait_for_subscribe(&relay_a).await;
        relay.move_publisher_from_relay_a_to_b();
        refusal.notify_one();
        wait_for_subscribe(&relay_b).await;

        // Act
        pending.cancel(&ctx).await;
        answer.notify_one();

        // Assert
        assert!(!ctx.directory.has_track(&track_key()));
        wait_until(|| !relay_b.unsubscribed_request_ids().is_empty())
            .await
            .expect("the upstream subscription nobody wants should be unsubscribed");
    }

    #[tokio::test]
    async fn a_client_waiting_on_a_relays_creation_is_served_by_another_relay() {
        // Arrange: a relay's SUBSCRIBE asks the local publisher only, which
        // moves to relay B while it is asked
        let (ctx, relay) = relay_without_a_track().await;
        let refusal = Arc::new(Notify::new());
        let (session, local) = recorded_session_refusing_subscribe_after(
            refusal.clone(),
            RequestErrorCode::TrackDoesNotExist,
        );
        relay
            .connect(CLIENT_PUBLISHER_SESSION, SessionPeer::Client, session)
            .await;
        ctx.namespaces
            .state()
            .publish(CLIENT_PUBLISHER_SESSION, SessionPeer::Client, 0, &ns("ns"));
        let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay.publish_on_relay_b(session).await;
        let SubscribeStep::Waiting(_relay_subscribe, _wait) = Subscribe
            .begin(
                &ctx,
                RELAY_CONSUMER_SESSION,
                Box::new(MockSubscribeHandler::default()),
            )
            .await
        else {
            panic!("the relay's SUBSCRIBE should wait for the track's creation");
        };
        wait_for_subscribe(&local).await;

        // Act
        let (handler, answered) = view(&ctx);
        wait_until(|| ctx.directory.client_remains(&track_key()))
            .await
            .expect("the viewer should join the creation");
        refusal.notify_one();

        // Assert
        assert_eq!(within(answered).await.unwrap(), None);
        assert_eq!(handler.subscribe_oks.lock().unwrap().len(), 1);
        assert_eq!(local.subscribed_track_names(), ["track"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_relays_lookup_that_found_nobody_does_not_stop_the_waiting_clients() {
        // Arrange: the client joins the relay's creation before it resolves
        let (ctx, relay) = relay_without_a_track().await;
        let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay.publish_on_relay_b(session).await;
        ctx.directory.steps.hold();
        let SubscribeStep::Waiting(_relay_subscribe, _wait) = Subscribe
            .begin(
                &ctx,
                RELAY_CONSUMER_SESSION,
                Box::new(MockSubscribeHandler::default()),
            )
            .await
        else {
            panic!("the relay's SUBSCRIBE should wait for the track's creation");
        };
        let (handler, answered) = view(&ctx);
        settle().await;

        // Act
        within(async {
            while !answered.is_finished() {
                for (task, _) in ctx.directory.steps.held() {
                    ctx.directory.steps.release(task);
                }
                settle().await;
            }
        })
        .await;

        // Assert
        assert_eq!(answered.await.unwrap(), None);
        assert_eq!(handler.subscribe_oks.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_viewer_is_served_by_another_relay_while_a_publisher_stays_silent() {
        // Arrange: a client publisher is asked for a track its upstream relay
        // feeds, and answers only with moqt's response timeout
        let mut relay = Relay::watching(track_key(), SessionPeer::Relay).await;
        let timeout = Arc::new(Notify::new());
        let (session, silent) =
            recorded_session_refusing_subscribe_after(timeout.clone(), RequestErrorCode::Timeout);
        relay
            .connect(CLIENT_PUBLISHER_SESSION, SessionPeer::Client, session)
            .await;
        let entry = relay.ctx.directory.track_entry(&relay.track_key).unwrap();
        subscribe_publishers(
            &relay.ctx,
            &entry,
            VIEWER_SESSION,
            vec![ResolvedPublisher::new(
                UpstreamPublisher::Session(CLIENT_PUBLISHER_SESSION),
                PublisherMatch::Exact,
            )],
            None,
        );
        wait_for_subscribe(&silent).await;
        let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay.publish_on_relay_b(session).await;

        // Act
        relay.lose_publisher().await;
        tokio::time::sleep(Duration::from_secs(10)).await;
        timeout.notify_one();
        settle().await;

        // Assert
        assert_eq!(relay.viewer.try_recv(), Err(TryRecvError::Empty));
        relay.wait_for_producer(RELAY_B_SESSION).await;
        assert_eq!(silent.subscribed_track_names(), ["track"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_viewer_joining_a_relays_wait_on_a_silent_publisher_is_served_by_another_relay() {
        // Arrange: a relay's SUBSCRIBE asks the silent client publisher only,
        // while relay A has the publisher
        let (ctx, relay) = relay_without_a_track().await;
        let timeout = Arc::new(Notify::new());
        let (session, silent) =
            recorded_session_refusing_subscribe_after(timeout.clone(), RequestErrorCode::Timeout);
        relay
            .connect(CLIENT_PUBLISHER_SESSION, SessionPeer::Client, session)
            .await;
        ctx.namespaces
            .state()
            .publish(CLIENT_PUBLISHER_SESSION, SessionPeer::Client, 0, &ns("ns"));
        let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay.publish_on_relay_a(session).await;
        let SubscribeStep::Waiting(_relay_subscribe, _wait) = Subscribe
            .begin(
                &ctx,
                RELAY_CONSUMER_SESSION,
                Box::new(MockSubscribeHandler::default()),
            )
            .await
        else {
            panic!("the relay's SUBSCRIBE should wait for the track's creation");
        };
        wait_for_subscribe(&silent).await;

        // Act
        let (handler, answered) = view(&ctx);
        tokio::time::sleep(Duration::from_secs(10)).await;
        timeout.notify_one();

        // Assert
        assert_eq!(within(answered).await.unwrap(), None);
        assert_eq!(handler.subscribe_oks.lock().unwrap().len(), 1);
        assert_eq!(silent.subscribed_track_names(), ["track"]);
    }

    /// A client publisher of the namespace that answers once `answer` says so.
    async fn late_publisher(
        ctx: &RelayContext,
        relay: &Relay,
        answer: Arc<Notify>,
    ) -> RecordedControlMessages {
        let (session, recorded) = recorded_session_answering_subscribe_after(answer);
        relay
            .connect(CLIENT_PUBLISHER_SESSION, SessionPeer::Client, session)
            .await;
        ctx.namespaces
            .state()
            .publish(CLIENT_PUBLISHER_SESSION, SessionPeer::Client, 0, &ns("ns"));
        recorded
    }

    #[tokio::test(start_paused = true)]
    async fn a_viewer_is_served_by_a_publisher_that_answers_after_patience() {
        // Arrange
        let (ctx, relay) = relay_without_a_track().await;
        let answer = Arc::new(Notify::new());
        let publisher = late_publisher(&ctx, &relay, answer.clone()).await;
        let (handler, answered) = view(&ctx);
        wait_for_subscribe(&publisher).await;

        // Act
        tokio::time::sleep(PATIENCE * 2).await;
        answer.notify_one();

        // Assert
        assert_eq!(within(answered).await.unwrap(), None);
        assert_eq!(handler.subscribe_oks.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_answer_nobody_needs_is_unsubscribed_and_leaves_no_track() {
        // Arrange: the viewer gives up after the SUBSCRIBE became overdue
        let (ctx, relay) = relay_without_a_track().await;
        let answer = Arc::new(Notify::new());
        let publisher = late_publisher(&ctx, &relay, answer.clone()).await;
        let SubscribeStep::Waiting(pending, _wait) = Subscribe
            .begin(
                &ctx,
                VIEWER_SESSION,
                Box::new(MockSubscribeHandler::default()),
            )
            .await
        else {
            panic!("the SUBSCRIBE should wait for the track's creation");
        };
        wait_for_subscribe(&publisher).await;
        tokio::time::sleep(PATIENCE * 2).await;

        // Act
        pending.cancel(&ctx).await;
        answer.notify_one();

        // Assert
        assert!(!ctx.directory.has_track(&track_key()));
        wait_until(|| !publisher.unsubscribed_request_ids().is_empty())
            .await
            .expect("the late SUBSCRIBE_OK should be unsubscribed");
    }

    /// Connects a client publisher of the namespace.
    async fn publish_from_client(relay: &Relay, session_id: SessionId, session: Box<dyn Session>) {
        relay
            .connect(session_id, SessionPeer::Client, session)
            .await;
        relay
            .ctx
            .namespaces
            .state()
            .publish(session_id, SessionPeer::Client, 0, &ns("ns"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_relay_waits_for_a_publisher_that_answers_after_patience() {
        // Arrange
        let (ctx, relay) = relay_without_a_track().await;
        let answer_gate = Arc::new(Notify::new());
        let publisher = late_publisher(&ctx, &relay, answer_gate.clone()).await;
        let handler = MockSubscribeHandler::default();
        let answered = tokio::spawn(answer(ctx.clone(), RELAY_CONSUMER_SESSION, handler.clone()));
        wait_for_subscribe(&publisher).await;

        // Act
        tokio::time::sleep(Duration::from_secs(3)).await;
        answer_gate.notify_one();

        // Assert
        assert_eq!(within(answered).await.unwrap(), None);
        assert_eq!(handler.subscribe_oks.lock().unwrap().len(), 1);
        assert_eq!(publisher.subscribed_track_names(), ["track"]);
    }

    #[tokio::test]
    async fn a_publisher_that_refused_one_relay_is_asked_for_the_next() {
        // Arrange: relay A feeds the track and a local publisher is not ready
        let relay = Relay::watching(track_key(), SessionPeer::Relay).await;
        let (session, publisher) =
            recorded_session_refusing_subscribe(RequestErrorCode::TrackDoesNotExist);
        publish_from_client(&relay, CLIENT_PUBLISHER_SESSION, session).await;
        let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay
            .connect(RELAY_CONSUMER_SESSION, SessionPeer::Relay, session)
            .await;
        let subscribe = || {
            answer(
                relay.ctx.clone(),
                RELAY_CONSUMER_SESSION,
                MockSubscribeHandler::default(),
            )
        };
        within(subscribe()).await;
        settle().await;

        // Act
        within(subscribe()).await;

        // Assert: once in each relay's search
        assert_eq!(publisher.subscribed_track_names(), ["track"; 2]);
    }

    #[tokio::test]
    async fn a_relay_that_timed_out_while_another_fed_the_track_is_asked_when_the_publisher_moves()
    {
        // Arrange: a SUBSCRIBE to relay B times out while relay A feeds the track
        let mut relay = Relay::watching(track_key(), SessionPeer::Relay).await;
        let entry = relay.ctx.directory.track_entry(&relay.track_key).unwrap();
        let attempt = relay.ctx.directory.start_attempts(
            &entry,
            [(
                PublisherId::Relay("relay-b".to_string()),
                Attempt::EXACT_CLIENT,
            )],
        )[0];
        relay.ctx.directory.pending_producer_ended(
            &entry,
            Some(moqt::RequestFailure::Timeout.into()),
            attempt,
        );
        let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay.publish_on_relay_b(session).await;

        // Act
        relay.lose_publisher().await;

        // Assert
        relay.wait_for_producer(RELAY_B_SESSION).await;
        assert_eq!(relay.viewer.try_recv(), Err(TryRecvError::Empty));
    }

    #[tokio::test]
    async fn lookups_for_relays_leave_a_viewer_its_lookups() {
        // Arrange: three publishers in turn refuse a relay's SUBSCRIBE
        let mut relay = Relay::watching(track_key(), SessionPeer::Relay).await;
        let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay
            .connect(RELAY_CONSUMER_SESSION, SessionPeer::Relay, session)
            .await;
        for publisher_session_id in [20, 21, 22] {
            let session =
                recorded_session_refusing_subscribe(RequestErrorCode::TrackDoesNotExist).0;
            publish_from_client(&relay, publisher_session_id, session).await;
            within(answer(
                relay.ctx.clone(),
                RELAY_CONSUMER_SESSION,
                MockSubscribeHandler::default(),
            ))
            .await;
            settle().await;
        }
        let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay.publish_on_relay_b(session).await;

        // Act
        relay.lose_publisher().await;

        // Assert
        relay.wait_for_producer(RELAY_B_SESSION).await;
        assert_eq!(relay.viewer.try_recv(), Err(TryRecvError::Empty));
    }

    async fn publish_on_relay_a_refusing_late(
        relay: &Relay,
    ) -> (Arc<Notify>, RecordedControlMessages) {
        let refusal = Arc::new(Notify::new());
        let (session, relay_a) = recorded_session_refusing_subscribe_after(
            refusal.clone(),
            RequestErrorCode::TrackDoesNotExist,
        );
        relay.publish_on_relay_a(session).await;
        let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay
            .connect_relay("relay-b", RELAY_B_SESSION, session)
            .await;
        (refusal, relay_a)
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_viewer_refused_late_is_served_by_the_relay_the_publisher_moved_to() {
        // Arrange
        let (ctx, relay) = relay_without_a_track().await;
        let (refusal, relay_a) = publish_on_relay_a_refusing_late(&relay).await;
        let (handler, answered) = view(&ctx);

        // Act: the publisher moves once relay A is overdue and the lookup found
        // nobody else, then relay A refuses
        wait_for_subscribe(&relay_a).await;
        tokio::time::sleep(PATIENCE + Duration::from_secs(1)).await;
        relay.move_publisher_from_relay_a_to_b();
        tokio::time::sleep(Duration::from_secs(1)).await;
        refusal.notify_one();

        // Assert
        assert_eq!(within(answered).await.unwrap(), None);
        assert_eq!(handler.subscribe_oks.lock().unwrap().len(), 1);
        assert_eq!(relay_a.subscribed_track_names(), ["track"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_viewer_of_a_lost_publisher_refused_late_is_served_by_the_relay_it_moved_to() {
        // Arrange
        let mut relay = Relay::watching(track_key(), SessionPeer::Relay).await;
        let (refusal, relay_a) = publish_on_relay_a_refusing_late(&relay).await;
        relay.lose_publisher().await;

        // Act: the publisher moves once relay A is overdue and the lookup found
        // nobody else, then relay A refuses
        wait_for_subscribe(&relay_a).await;
        tokio::time::sleep(PATIENCE + Duration::from_secs(1)).await;
        relay.move_publisher_from_relay_a_to_b();
        tokio::time::sleep(Duration::from_secs(1)).await;
        refusal.notify_one();

        // Assert
        relay.wait_for_producer(RELAY_B_SESSION).await;
        assert_eq!(relay.viewer.try_recv(), Err(TryRecvError::Empty));
    }

    #[tokio::test(start_paused = true)]
    async fn viewers_arriving_while_a_publisher_is_silent_are_served_once_it_refuses() {
        // Arrange: relay A is asked and overdue, and the lookup finds nobody else
        let (ctx, relay) = relay_without_a_track().await;
        let later_viewers: [SessionId; 2] = [7, 8];
        for session_id in later_viewers {
            let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
            relay
                .connect(session_id, SessionPeer::Client, session)
                .await;
        }
        let (refusal, relay_a) = publish_on_relay_a_refusing_late(&relay).await;
        let mut viewers = vec![view(&ctx).1];
        wait_for_subscribe(&relay_a).await;
        tokio::time::sleep(PATIENCE + Duration::from_secs(1)).await;

        // Act: two more viewers subscribe in turn, the publisher moves to relay
        // B and relay A refuses
        for session_id in later_viewers {
            let handler = MockSubscribeHandler::default();
            viewers.push(tokio::spawn(answer(ctx.clone(), session_id, handler)));
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        relay.move_publisher_from_relay_a_to_b();
        refusal.notify_one();

        // Assert
        for viewer in viewers {
            assert_eq!(within(viewer).await.unwrap(), None);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_group_request_no_upstream_subscribe_carried_is_not_outstanding() {
        // Arrange: the only publisher was asked without one and is overdue
        const LATER_VIEWER: SessionId = 7;
        let (ctx, relay) = relay_without_a_track().await;
        let publisher = late_publisher(&ctx, &relay, Arc::default()).await;
        let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay
            .connect(LATER_VIEWER, SessionPeer::Client, session)
            .await;
        let (_handler, _answered) = view(&ctx);
        wait_for_subscribe(&publisher).await;
        tokio::time::sleep(PATIENCE * 2).await;

        // Act: the next viewer asks for a new group, and its lookup finds nobody
        // to subscribe to
        let handler = MockSubscribeHandler {
            new_group_request: Some(0),
            ..MockSubscribeHandler::default()
        };
        let SubscribeStep::Waiting(_pending, _wait) =
            Subscribe.begin(&ctx, LATER_VIEWER, Box::new(handler)).await
        else {
            panic!("the SUBSCRIBE should wait for the track's creation");
        };
        settle().await;

        // Assert: the relay still sends it once a publisher can be asked
        let mut track = ctx.directory.upstream_tracks.get_mut(&track_key()).unwrap();
        assert!(track.new_group_requests.admit(0, None));
    }

    /// A relay consumer alone on a track whose publisher left while another
    /// client publisher, asked before, has not answered.
    async fn only_a_relay_left_with_a_silent_publisher() -> (
        Relay,
        oneshot::Receiver<PublishDoneReason>,
        Arc<Notify>,
        RecordedControlMessages,
    ) {
        let relay = Relay::watching(track_key(), SessionPeer::Client).await;
        let consumer = subscribe(
            &relay.ctx,
            &relay.track_key,
            RELAY_CONSUMER_SESSION,
            SessionPeer::Relay,
        );
        let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay
            .connect(RELAY_CONSUMER_SESSION, SessionPeer::Relay, session)
            .await;
        let answer = Arc::new(Notify::new());
        let (session, publisher) = recorded_session_answering_subscribe_after(answer.clone());
        publish_from_client(&relay, CLIENT_PUBLISHER_SESSION, session).await;
        let entry = relay.ctx.directory.track_entry(&relay.track_key).unwrap();
        subscribe_publishers(
            &relay.ctx,
            &entry,
            VIEWER_SESSION,
            vec![ResolvedPublisher::new(
                UpstreamPublisher::Session(CLIENT_PUBLISHER_SESSION),
                PublisherMatch::Exact,
            )],
            None,
        );
        wait_for_subscribe(&publisher).await;
        relay
            .ctx
            .directory
            .remove_downstream_subscription(VIEWER_SESSION, SUBSCRIBE_ID);
        relay.lose_publisher().await;
        (relay, consumer, answer, publisher)
    }

    #[tokio::test(start_paused = true)]
    async fn a_relay_that_comes_back_waits_for_the_overdue_publisher_already_asked() {
        // Arrange
        let (relay, mut consumer, answer_gate, publisher) =
            only_a_relay_left_with_a_silent_publisher().await;
        tokio::time::sleep(PATIENCE * 2).await;
        assert_eq!(
            consumer.try_recv(),
            Ok(PublishDoneReason::publisher_session_closed())
        );

        // Act
        let handler = MockSubscribeHandler::default();
        let answered = tokio::spawn(answer(
            relay.ctx.clone(),
            RELAY_CONSUMER_SESSION,
            handler.clone(),
        ));
        settle().await;
        answer_gate.notify_one();

        // Assert
        assert_eq!(within(answered).await.unwrap(), None);
        assert_eq!(publisher.subscribed_track_names(), ["track"]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_nobody_waits_for_is_unsubscribed_and_the_track_goes() {
        // Arrange
        let (relay, _consumer, answer_gate, publisher) =
            only_a_relay_left_with_a_silent_publisher().await;
        tokio::time::sleep(PATIENCE * 2).await;

        // Act
        answer_gate.notify_one();

        // Assert
        relay.wait_for_track_end().await;
        wait_until(|| !publisher.unsubscribed_request_ids().is_empty())
            .await
            .expect("the upstream subscription nobody wants should be unsubscribed");
    }

    #[tokio::test(start_paused = true)]
    async fn a_producer_that_joins_before_the_lookup_runs_keeps_the_cache() {
        // Arrange
        let relay = Relay::watching(track_key(), SessionPeer::Relay).await;
        let cache = relay.ctx.cache_store.get_or_create(&relay.track_key);
        insert_closed_group(&cache, 0, &[0]);

        // Act: the producer joins before the job runs
        relay.ctx.directory.end_upstream_subscription(
            LOST_PUBLISHER_SESSION,
            LOST_REQUEST_ID,
            PublishDoneReason::publisher_session_closed(),
        );
        relay.ctx.directory.register_upstream_subscription(
            relay.track_key.clone(),
            RELAY_B_SESSION,
            producer_with(ProducerState {
                subscription: upstream_subscription(LOST_REQUEST_ID),
                peer: SessionPeer::Relay,
                ..active_upstream(SubscriptionInitiator::Subscriber)
            }),
        );
        settle().await;
        tokio::time::advance(Duration::from_secs(10)).await;
        cache.evict(Duration::from_secs(3600));

        // Assert
        assert!(!cache.is_empty());
    }
}

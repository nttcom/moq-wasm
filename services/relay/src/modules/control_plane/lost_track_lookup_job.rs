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
                viewer_session_id,
            }) = lost_tracks.recv().await
            {
                tracing::debug!(
                    track_namespace = %entry.track_key.track_namespace,
                    track_name = %entry.track_key.track_name,
                    "looking up publishers for a track that lost its last producer"
                );
                // The next publisher's ingest clears this; without one the
                // cache is purged even if the viewers leave during the lookup.
                ctx.cache_store.publisher_left(&entry.track_key);
                let _task = TrackCreationTask::run(
                    ctx.clone(),
                    viewer_session_id,
                    SessionPeer::Client,
                    entry,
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
    use tokio::sync::{
        Notify,
        oneshot::{self, error::TryRecvError},
    };

    use super::*;
    use crate::modules::{
        auth::verified_token::VerifiedToken,
        control_plane::{
            sequences::upstream_publish_done::UpstreamPublishDone,
            session_workers::session_cleanup::cleanup_session,
        },
        directory::{
            TrackLookup,
            track::{ProducerState, SubscriptionInitiator},
        },
        domain::{
            publish_done_reason::PublishDoneReason, publisher_match::PublisherMatch,
            session_id::SessionId, track_key::TrackKey,
        },
        session::{Session, session_repository::NewSession},
        test_support::{
            directory_fixtures::{
                active_upstream, delivery_control, downstream_subscription, producer_with,
                register_downstream,
            },
            in_memory_route_registry::InMemoryRouteRegistry,
            mock_session::{
                RecordedControlMessages, detached_session_repository,
                recorded_session_answering_subscribe, recorded_session_answering_subscribe_after,
                recorded_session_refusing_subscribe, recorded_session_refusing_subscribe_after,
                wait_until,
            },
            ns,
            relay_harness::fixtures::{
                cached_object::insert_closed_group, subscription::upstream_subscription,
            },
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
        relay.ctx.directory.add_pending_producers(&entry, 1, 1);
        relay.ctx.directory.pending_producer_ended(
            &entry,
            Some(moqt::RequestFailure::Timeout.into()),
            PublisherMatch::Exact,
        );

        // Act
        relay.lose_publisher().await;

        // Assert
        relay.wait_for_producer(RELAY_B_SESSION).await;
        assert_eq!(relay.viewer.try_recv(), Err(TryRecvError::Empty));
    }

    #[tokio::test]
    async fn a_lookup_that_found_nobody_before_a_producer_joined_does_not_stop_the_next() {
        // Arrange: a PUBLISH fed the track while the first lookup ran
        let mut relay = Relay::watching(track_key(), SessionPeer::Relay).await;
        let (session, _) = recorded_session_answering_subscribe(|| ContentExists::False);
        relay.publish_on_relay_b(session).await;
        let entry = relay.ctx.directory.track_entry(&relay.track_key).unwrap();
        relay.ctx.directory.found_no_publisher(&entry);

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
        let lookup = directory.track_or_begin_creation(&relay.track_key, SessionPeer::Client);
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
}

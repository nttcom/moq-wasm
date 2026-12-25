use crate::modules::domain::track_key::TrackNamespace;
#[cfg(test)]
use crate::modules::test_support::namespace_steps::NamespaceStep;
use crate::modules::{
    control_plane::relay_context::RelayContext,
    domain::{session_id::SessionId, session_peer::SessionPeer},
    namespace_registry::{
        announcement::{Announcement, AnnouncementKind},
        namespace_state::{PeerRemoval, Withdrawal},
    },
};

pub(crate) struct PublishNamespaceDone;

impl PublishNamespaceDone {
    pub(crate) async fn handle(
        &self,
        ctx: &RelayContext,
        session_id: SessionId,
        handler: &moqt::namespace::PublishNamespaceDoneHandler,
    ) {
        let track_namespace = &handler.track_namespace;
        let request_id = handler.request_id;
        tracing::info!(
            session_id = %session_id,
            request_id,
            track_namespace = %track_namespace,
            "PUBLISH_NAMESPACE_DONE received"
        );

        let peer = super::session_peer(session_id, &ctx.forwarder).await;
        let is_client_session = peer == SessionPeer::Client;
        let removal = match ctx.namespaces.state().withdraw_publication(
            session_id,
            peer,
            request_id,
            track_namespace,
        ) {
            Withdrawal::Withdrawn(removal) => removal,
            Withdrawal::Ignored => {
                tracing::debug!(session_id = session_id.as_u64(), request_id, %track_namespace, "withdrawal of a replaced namespace subscription ignored");
                return;
            }
            Withdrawal::Deferred => {
                tracing::debug!(session_id = session_id.as_u64(), request_id, %track_namespace, "withdrawal under a namespace subscription being replaced deferred");
                return;
            }
            Withdrawal::NotPublished => {
                tracing::warn!(
                    session_id = %session_id,
                    request_id,
                    track_namespace = %track_namespace,
                    "PUBLISH_NAMESPACE_DONE for a namespace the session does not publish; ignored"
                );
                return;
            }
        };

        let withdrawn_from =
            Self::notify_local_subscribers(ctx, session_id, is_client_session, track_namespace)
                .await;
        for subscriber_session_id in withdrawn_from {
            let announcement = Announcement {
                session_id: subscriber_session_id,
                track_namespace: track_namespace.clone(),
                kind: AnnouncementKind::StillPublishedBy {
                    publisher: session_id,
                },
            };
            ctx.namespaces
                .deliver(&ctx.forwarder.repository, announcement)
                .await;
        }

        if !is_client_session {
            Self::end_relay_namespace_subscription(ctx, session_id, track_namespace).await;
        }

        if is_client_session && removal == PeerRemoval::NoClientsRemain {
            Self::withdraw_namespace_publication(ctx, track_namespace).await;
        }
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.sequence.publish_namespace_done.notify_local_subscribers",
        skip_all,
        fields(track_namespace = %track_namespace)
    )]
    pub(crate) async fn notify_local_subscribers(
        ctx: &RelayContext,
        publisher_session_id: SessionId,
        publisher_is_client: bool,
        track_namespace: &TrackNamespace,
    ) -> Vec<SessionId> {
        #[cfg(test)]
        ctx.namespaces
            .steps
            .before(NamespaceStep::Withdraw(track_namespace.clone()))
            .await;
        let withdrawals = ctx.namespaces.state().withdrawals_of(
            track_namespace,
            publisher_session_id,
            publisher_is_client,
        );
        let mut withdrawn_from = Vec::new();
        for withdrawal in withdrawals {
            let subscriber_session_id = withdrawal.session_id;
            if ctx
                .namespaces
                .deliver(&ctx.forwarder.repository, withdrawal)
                .await
            {
                withdrawn_from.push(subscriber_session_id);
            }
        }
        withdrawn_from
    }

    async fn end_relay_namespace_subscription(
        ctx: &RelayContext,
        session_id: SessionId,
        track_namespace: &TrackNamespace,
    ) {
        let _serialized = ctx.namespaces.lock_relay_session(session_id).await;
        let Some(subscribed) = ctx
            .namespaces
            .state()
            .release_relay_subscription_after_withdrawal(session_id, track_namespace)
        else {
            return;
        };
        if let Err(error) = ctx
            .forwarder
            .unsubscribe_namespace(session_id, subscribed.clone())
            .await
        {
            tracing::debug!(%error, session_id = session_id.as_u64(), track_namespace = %subscribed, "failed to unsubscribe the withdrawn namespace");
        }
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.sequence.publish_namespace_done.withdraw_namespace_publication",
        skip_all,
        fields(track_namespace = %track_namespace)
    )]
    pub(crate) async fn withdraw_namespace_publication(
        ctx: &RelayContext,
        track_namespace: &TrackNamespace,
    ) {
        let _reconciled = match ctx
            .namespace_routes
            .reconcile_publisher(track_namespace, &ctx.namespaces)
            .await
        {
            Ok(reconciled) if reconciled.withdrawn => reconciled,
            Ok(_) => return,
            Err(err) => {
                tracing::warn!(
                    error = ?err,
                    track_namespace = %track_namespace,
                    "failed to register namespace route"
                );
                return;
            }
        };
        super::announce_to_subscriber_relays(
            ctx,
            track_namespace,
            AnnouncementKind::WithdrawnFromRelay,
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, sync::Arc, time::Duration};

    use moqt::{
        SessionEvent, Version,
        namespace::{NamespaceInterest, PublishNamespaceDoneHandler},
    };

    use super::*;
    use crate::modules::test_support::ns;
    use crate::modules::{
        auth::{
            test_support::{app_token, connect_client, spawn_relay_offering},
            verified_token::VerifiedToken,
        },
        cascading::{namespace_routes::NamespaceRoutes, route_registry::NoopRelayRouteRegistry},
        control_plane::sequences::publish_namespace::PublishNamespace,
        domain::request_key::UpstreamRequestKey,
        namespace_registry::{NamespaceRegistry, namespace_state::NamespaceSubscription},
        session::session_repository::NewSession,
        test_support::{
            directory_fixtures::{
                client_subscription, inter_relay_connection_manager, namespaces_and_tracks,
            },
            in_memory_route_registry::InMemoryRouteRegistry,
            mock_session::{
                MockPublishNamespaceHandler, RecordedControlMessages, add_recorded_relay_session,
                mock_session_with_transport_stats, recorded_session_answering_subscribe,
                session_repository_with_sessions,
            },
            relay_clients::{next_event, publish_namespace, subscribe_namespace},
        },
    };

    const NAMESPACE: &str = "room/alice";
    const LEAVING_PUBLISHER: SessionId = SessionId::new(1);
    const REMAINING_PUBLISHER: SessionId = SessionId::new(2);
    const NAMESPACE_SUBSCRIBER: SessionId = SessionId::new(3);
    const FORMER_PUBLISHER: SessionId = SessionId::new(5);
    const EARLIER_REQUEST: u64 = 0;
    const LATER_REQUEST: u64 = 2;

    async fn subscriber_context(
        namespaces: &Arc<NamespaceRegistry>,
        publisher_peer: SessionPeer,
    ) -> (RelayContext, RecordedControlMessages) {
        let (subscriber_session, recorded) =
            recorded_session_answering_subscribe(|| moqt::object::ContentExists::False);
        let repository = session_repository_with_sessions(
            vec![(NAMESPACE_SUBSCRIBER, subscriber_session)],
            VerifiedToken::full_access(),
        )
        .await;
        repository.lock().await.add(NewSession {
            session_id: LEAVING_PUBLISHER,
            session: mock_session_with_transport_stats(Default::default()),
            session_span: tracing::Span::none(),
            peer: publisher_peer,
            verified_token: VerifiedToken::full_access(),
        });
        let ctx = RelayContext {
            namespaces: namespaces.clone(),
            ..RelayContext::for_test(repository)
        };
        (ctx, recorded)
    }

    async fn announce(ctx: &RelayContext) {
        let announcements = ctx
            .namespaces
            .state()
            .announcements_of(&ns(NAMESPACE), SessionPeer::Client);
        for announcement in announcements {
            ctx.namespaces
                .deliver(&ctx.forwarder.repository, announcement)
                .await;
        }
    }

    async fn withdraw_on(ctx: &RelayContext, request_id: Option<u64>) {
        PublishNamespaceDone
            .handle(
                ctx,
                LEAVING_PUBLISHER,
                &PublishNamespaceDoneHandler {
                    track_namespace: ns(NAMESPACE),
                    request_id,
                },
            )
            .await;
    }

    async fn withdraw(
        namespaces: &Arc<NamespaceRegistry>,
        publisher_peer: SessionPeer,
    ) -> RecordedControlMessages {
        withdraw_request(namespaces, publisher_peer, None).await
    }

    async fn withdraw_request(
        namespaces: &Arc<NamespaceRegistry>,
        publisher_peer: SessionPeer,
        request_id: Option<u64>,
    ) -> RecordedControlMessages {
        let (ctx, recorded) = subscriber_context(namespaces, publisher_peer).await;
        announce(&ctx).await;
        withdraw_on(&ctx, request_id).await;
        recorded
    }

    fn namespaces_with_publishers(
        publishers: &[(SessionId, SessionPeer)],
    ) -> Arc<NamespaceRegistry> {
        let namespaces = Arc::new(NamespaceRegistry::default());
        {
            let mut state = namespaces.state();
            for &(publisher, peer) in publishers {
                state.publish(UpstreamRequestKey::new(publisher, 0), peer, &ns(NAMESPACE));
            }
            assert!(state.subscribe(
                NAMESPACE_SUBSCRIBER,
                &ns("room"),
                namespaces_and_tracks(SessionPeer::Client)
            ));
        }
        namespaces
    }

    fn namespaces_published_twice_by_one_session() -> Arc<NamespaceRegistry> {
        let namespaces = namespaces_with_publishers(&[]);
        for request_id in [EARLIER_REQUEST, LATER_REQUEST] {
            namespaces.state().publish(
                UpstreamRequestKey::new(LEAVING_PUBLISHER, request_id),
                SessionPeer::Client,
                &ns(NAMESPACE),
            );
        }
        namespaces
    }

    async fn announced_without_a_publisher(
        publisher_peer: SessionPeer,
    ) -> (RelayContext, RecordedControlMessages) {
        let namespaces = namespaces_with_publishers(&[(FORMER_PUBLISHER, SessionPeer::Relay)]);
        let (ctx, recorded) = subscriber_context(&namespaces, publisher_peer).await;
        announce(&ctx).await;
        namespaces
            .state()
            .unpublish(FORMER_PUBLISHER, None, &ns(NAMESPACE));
        (ctx, recorded)
    }

    #[tokio::test]
    async fn subscribers_are_not_told_done_while_another_session_publishes_the_namespace() {
        // Arrange
        let namespaces = namespaces_with_publishers(&[
            (LEAVING_PUBLISHER, SessionPeer::Client),
            (REMAINING_PUBLISHER, SessionPeer::Client),
        ]);

        // Act
        let recorded = withdraw(&namespaces, SessionPeer::Client).await;

        // Assert
        assert!(recorded.publish_namespace_dones().is_empty());
    }

    #[tokio::test]
    async fn subscribers_see_the_namespace_withdrawn_and_published_again_when_an_earlier_request_ends_late()
     {
        // Arrange
        let namespaces = namespaces_published_twice_by_one_session();

        // Act
        let recorded =
            withdraw_request(&namespaces, SessionPeer::Client, Some(EARLIER_REQUEST)).await;

        // Assert: as if the DONE had been read before the later PUBLISH_NAMESPACE
        assert_eq!(
            recorded.namespace_announcements(),
            [
                format!("publish {NAMESPACE}"),
                format!("done {NAMESPACE}"),
                format!("publish {NAMESPACE}"),
            ]
        );
        assert!(namespaces.state().has_client_publisher(&ns(NAMESPACE)));
    }

    #[tokio::test]
    async fn subscribers_are_not_told_of_a_late_request_end_while_another_session_publishes() {
        // Arrange
        let namespaces = namespaces_published_twice_by_one_session();
        namespaces.state().publish(
            UpstreamRequestKey::new(REMAINING_PUBLISHER, 0),
            SessionPeer::Client,
            &ns(NAMESPACE),
        );

        // Act
        let recorded =
            withdraw_request(&namespaces, SessionPeer::Client, Some(EARLIER_REQUEST)).await;

        // Assert
        assert_eq!(
            recorded.namespace_announcements(),
            [format!("publish {NAMESPACE}")]
        );
    }

    #[tokio::test]
    async fn subscribers_are_told_done_only_when_the_later_request_of_the_session_ends() {
        // Arrange
        let namespaces = namespaces_published_twice_by_one_session();
        let (ctx, recorded) = subscriber_context(&namespaces, SessionPeer::Client).await;
        announce(&ctx).await;
        withdraw_on(&ctx, Some(EARLIER_REQUEST)).await;

        // Act
        withdraw_on(&ctx, Some(LATER_REQUEST)).await;

        // Assert: the earlier request's end withdrew and announced it again
        assert_eq!(
            recorded.namespace_announcements(),
            [
                format!("publish {NAMESPACE}"),
                format!("done {NAMESPACE}"),
                format!("publish {NAMESPACE}"),
                format!("done {NAMESPACE}"),
            ]
        );
        assert!(!namespaces.state().has_publishers(&ns(NAMESPACE)));
    }

    #[tokio::test]
    async fn subscribers_are_not_told_done_while_another_relay_publishes_the_namespace() {
        // Arrange
        let namespaces = namespaces_with_publishers(&[
            (LEAVING_PUBLISHER, SessionPeer::Client),
            (REMAINING_PUBLISHER, SessionPeer::Relay),
        ]);

        // Act
        let recorded = withdraw(&namespaces, SessionPeer::Client).await;

        // Assert
        assert!(recorded.publish_namespace_dones().is_empty());
    }

    #[tokio::test]
    async fn a_relay_subscriber_is_told_done_when_the_last_client_publisher_withdraws() {
        // Arrange: the relay publisher left behind was never announced to a relay subscriber
        let namespaces = Arc::new(NamespaceRegistry::default());
        {
            let mut state = namespaces.state();
            for (publisher, peer) in [
                (LEAVING_PUBLISHER, SessionPeer::Client),
                (REMAINING_PUBLISHER, SessionPeer::Relay),
            ] {
                state.publish(UpstreamRequestKey::new(publisher, 0), peer, &ns(NAMESPACE));
            }
            state.subscribe(
                NAMESPACE_SUBSCRIBER,
                &ns(NAMESPACE),
                NamespaceSubscription {
                    interest: NamespaceInterest::Namespaces,
                    peer: SessionPeer::Relay,
                    forward: true,
                    request_id: 0,
                },
            );
        }

        // Act
        let recorded = withdraw(&namespaces, SessionPeer::Client).await;

        // Assert
        assert_eq!(
            recorded.publish_namespace_dones(),
            vec![NAMESPACE.to_string()]
        );
    }

    #[tokio::test]
    async fn a_relay_subscriber_is_not_told_done_for_another_relays_namespace() {
        // Arrange
        let namespaces = Arc::new(NamespaceRegistry::default());
        {
            let mut state = namespaces.state();
            state.publish(
                UpstreamRequestKey::new(LEAVING_PUBLISHER, 0),
                SessionPeer::Relay,
                &ns(NAMESPACE),
            );
            state.subscribe(
                NAMESPACE_SUBSCRIBER,
                &ns(NAMESPACE),
                namespaces_and_tracks(SessionPeer::Relay),
            );
        }

        // Act
        let recorded = withdraw(&namespaces, SessionPeer::Relay).await;

        // Assert
        assert!(recorded.publish_namespace_dones().is_empty());
    }

    #[tokio::test]
    async fn a_namespace_its_publisher_relay_withdraws_ends_the_subscription_there() {
        // Arrange
        const PUBLISHER_RELAY: SessionId = SessionId::new(4);
        let repository =
            session_repository_with_sessions(Vec::new(), VerifiedToken::full_access()).await;
        let recorded = add_recorded_relay_session(&repository, PUBLISHER_RELAY).await;
        let ctx = RelayContext::for_test(repository);
        {
            let mut state = ctx.namespaces.state();
            state
                .relay_subscriptions
                .insert(PUBLISHER_RELAY, &ns(NAMESPACE));
            state.publish(
                UpstreamRequestKey::new(PUBLISHER_RELAY, 0),
                SessionPeer::Relay,
                &ns(NAMESPACE),
            );
        }

        // Act
        PublishNamespaceDone
            .handle(
                &ctx,
                PUBLISHER_RELAY,
                &PublishNamespaceDoneHandler {
                    track_namespace: ns(NAMESPACE),
                    request_id: None,
                },
            )
            .await;

        // Assert
        assert_eq!(
            recorded.namespace_subscriptions(),
            vec![format!("unsubscribe {NAMESPACE}")]
        );
    }

    const REMOTE_RELAY: SessionId = SessionId::new(4);

    async fn relay_announcing_to_a_remote_relay() -> (
        RelayContext,
        Arc<InMemoryRouteRegistry>,
        RecordedControlMessages,
    ) {
        let route_registry = Arc::new(InMemoryRouteRegistry::with_namespace_subscriber_relay(
            "relay-2",
        ));
        let namespace_routes = Arc::new(NamespaceRoutes::new(route_registry.clone()));
        let repository = session_repository_with_sessions(
            vec![
                (
                    LEAVING_PUBLISHER,
                    mock_session_with_transport_stats(Default::default()),
                ),
                (
                    REMAINING_PUBLISHER,
                    mock_session_with_transport_stats(Default::default()),
                ),
            ],
            VerifiedToken::full_access(),
        )
        .await;
        let remote_relay = add_recorded_relay_session(&repository, REMOTE_RELAY).await;
        let inter_relay_connection_manager = inter_relay_connection_manager(repository.clone());
        inter_relay_connection_manager.record_dialed("relay-2", REMOTE_RELAY);
        let ctx = RelayContext {
            namespace_routes,
            route_registry: route_registry.clone(),
            inter_relay_connection_manager,
            ..RelayContext::for_test(repository)
        };
        (ctx, route_registry, remote_relay)
    }

    #[tokio::test(start_paused = true)]
    async fn a_remote_relay_keeps_the_namespace_another_client_publishes_while_the_last_one_withdraws()
     {
        // Arrange
        let (ctx, route_registry, remote_relay) = relay_announcing_to_a_remote_relay().await;
        ctx.namespaces.state().publish(
            UpstreamRequestKey::new(LEAVING_PUBLISHER, 0),
            SessionPeer::Client,
            &ns(NAMESPACE),
        );
        drop(
            ctx.namespace_routes
                .reconcile_publisher(&ns(NAMESPACE), &ctx.namespaces)
                .await,
        );
        ctx.namespaces
            .deliver(
                &ctx.forwarder.repository,
                Announcement {
                    session_id: REMOTE_RELAY,
                    track_namespace: ns(NAMESPACE),
                    kind: AnnouncementKind::ToRelay,
                },
            )
            .await;
        let done = PublishNamespaceDoneHandler {
            track_namespace: ns(NAMESPACE),
            request_id: None,
        };
        let publish = MockPublishNamespaceHandler::new(NAMESPACE);
        let lookup_released = route_registry.hold_next_subscriber_lookup();

        // Act: the next client publishes while the withdrawal looks up the remote relays
        let withdrawal = PublishNamespaceDone.handle(&ctx, LEAVING_PUBLISHER, &done);
        let publication = PublishNamespace.handle(&ctx, REMAINING_PUBLISHER, &publish);
        let release = async {
            // Paused time advances only once both handlers wait.
            tokio::time::sleep(Duration::from_secs(1)).await;
            lookup_released.notify_one();
        };
        tokio::join!(withdrawal, publication, release);

        // Assert
        assert_eq!(
            remote_relay.namespace_announcements(),
            [
                format!("publish {NAMESPACE}"),
                format!("done {NAMESPACE}"),
                format!("publish {NAMESPACE}"),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_remote_relay_is_told_done_when_a_failed_registration_withdraws_another_clients_route()
     {
        // Arrange
        let (ctx, route_registry, remote_relay) = relay_announcing_to_a_remote_relay().await;
        let refused = MockPublishNamespaceHandler::new(NAMESPACE);
        let accepted = MockPublishNamespaceHandler::new(NAMESPACE);
        let done = PublishNamespaceDoneHandler {
            track_namespace: ns(NAMESPACE),
            request_id: None,
        };
        route_registry.fail_next_namespace_registration();
        let registration_released = route_registry.hold_next_route_call();

        // Act: the refused client's rollback waits behind the other client's registration
        let refused_publication = PublishNamespace.handle(&ctx, REMAINING_PUBLISHER, &refused);
        let short_publication = async {
            PublishNamespace
                .handle(&ctx, LEAVING_PUBLISHER, &accepted)
                .await;
            PublishNamespaceDone
                .handle(&ctx, LEAVING_PUBLISHER, &done)
                .await;
        };
        let release = async {
            // Paused time advances only once both handlers wait.
            tokio::time::sleep(Duration::from_secs(1)).await;
            registration_released.notify_one();
        };
        tokio::join!(biased; refused_publication, short_publication, release);

        // Assert
        assert_eq!(
            remote_relay.namespace_announcements(),
            [format!("publish {NAMESPACE}"), format!("done {NAMESPACE}")]
        );
    }

    #[tokio::test]
    async fn subscribers_are_told_done_when_the_last_publisher_withdraws() {
        // Arrange
        let namespaces = namespaces_with_publishers(&[(LEAVING_PUBLISHER, SessionPeer::Client)]);

        // Act
        let recorded = withdraw(&namespaces, SessionPeer::Client).await;

        // Assert
        assert_eq!(
            recorded.publish_namespace_dones(),
            vec![NAMESPACE.to_string()]
        );
    }

    #[tokio::test]
    async fn a_publisher_subscribed_to_its_namespace_is_told_done_and_then_its_next_publisher() {
        for version in [Version::Draft14, Version::Draft18] {
            // Arrange
            let relay = spawn_relay_offering(
                app_token(Some(""), Some("")),
                Arc::new(NoopRelayRouteRegistry),
                &[version],
            );
            let watcher = connect_client(&relay).await;
            let next_publisher = connect_client(&relay).await;
            subscribe_namespace(&watcher, "APP/room").await;
            publish_namespace(&watcher, "APP/room/camera").await;
            let SessionEvent::PublishNamespace(echoed) = next_event(&watcher).await else {
                panic!("{version:?}: expected the watcher's own namespace");
            };
            echoed.ok().await.unwrap();

            // Act: the next publisher waits for the withdrawal, so the relay handles the DONE first
            watcher
                .publisher()
                .publish_namespace_done(ns("APP/room/camera"))
                .await
                .unwrap();
            let withdrawal = next_event(&watcher).await;
            publish_namespace(&next_publisher, "APP/room/camera").await;
            let announcement = next_event(&watcher).await;

            // Assert
            let SessionEvent::PublishNamespaceDone(done) = withdrawal else {
                panic!("{version:?}: expected PUBLISH_NAMESPACE_DONE, got {withdrawal:?}");
            };
            assert_eq!(done.track_namespace, ns("APP/room/camera"));
            let SessionEvent::PublishNamespace(announced) = announcement else {
                panic!("{version:?}: expected PUBLISH_NAMESPACE, got {announcement:?}");
            };
            assert_eq!(announced.track_namespace, ns("APP/room/camera"));
            announced.ok().await.unwrap();
        }
    }

    #[tokio::test]
    async fn subscribers_are_not_told_done_by_a_client_that_never_published_the_namespace() {
        // Arrange
        let (ctx, recorded) = announced_without_a_publisher(SessionPeer::Client).await;

        // Act
        withdraw_on(&ctx, None).await;

        // Assert
        assert!(recorded.publish_namespace_dones().is_empty());
    }

    #[tokio::test]
    async fn subscribers_are_told_done_by_a_relay_without_a_local_registration() {
        // Arrange
        let (ctx, recorded) = announced_without_a_publisher(SessionPeer::Relay).await;

        // Act
        withdraw_on(&ctx, None).await;

        // Assert
        assert_eq!(
            recorded.publish_namespace_dones(),
            vec![NAMESPACE.to_string()]
        );
    }

    #[tokio::test]
    async fn a_tracks_subscription_is_not_told_done() {
        // Arrange
        let namespaces = Arc::new(NamespaceRegistry::default());
        {
            let mut state = namespaces.state();
            state.publish(
                UpstreamRequestKey::new(LEAVING_PUBLISHER, 0),
                SessionPeer::Client,
                &ns(NAMESPACE),
            );
            state.subscribe(
                NAMESPACE_SUBSCRIBER,
                &ns("room"),
                client_subscription(NamespaceInterest::Tracks),
            );
        }

        // Act
        let recorded = withdraw(&namespaces, SessionPeer::Client).await;

        // Assert: draft-18 §6.1 sends NAMESPACE_DONE for SUBSCRIBE_NAMESPACE only
        assert!(recorded.publish_namespace_dones().is_empty());
    }

    async fn relay_session_publishing(
        held_prefix: &str,
        publications: &[&str],
    ) -> (
        RelayContext,
        RecordedControlMessages,
        RecordedControlMessages,
    ) {
        let (subscriber_session, subscriber_recorded) =
            recorded_session_answering_subscribe(|| moqt::object::ContentExists::False);
        let repository = session_repository_with_sessions(
            vec![(NAMESPACE_SUBSCRIBER, subscriber_session)],
            VerifiedToken::full_access(),
        )
        .await;
        let recorded = add_recorded_relay_session(&repository, REMOTE_RELAY).await;
        let ctx = RelayContext::for_test(repository);
        {
            let mut state = ctx.namespaces.state();
            state
                .relay_subscriptions
                .insert(REMOTE_RELAY, &ns(held_prefix));
            for track_namespace in publications {
                state.publish(
                    UpstreamRequestKey::new(REMOTE_RELAY, 0),
                    SessionPeer::Relay,
                    &ns(track_namespace),
                );
            }
            assert!(state.subscribe(
                NAMESPACE_SUBSCRIBER,
                &ns("APP"),
                namespaces_and_tracks(SessionPeer::Client),
            ));
        }
        for track_namespace in publications {
            ctx.namespaces
                .deliver(
                    &ctx.forwarder.repository,
                    Announcement {
                        session_id: NAMESPACE_SUBSCRIBER,
                        track_namespace: ns(track_namespace),
                        kind: AnnouncementKind::Published {
                            subscriber_peer: SessionPeer::Client,
                        },
                    },
                )
                .await;
        }
        (ctx, recorded, subscriber_recorded)
    }

    async fn withdraw_relay_namespace(ctx: &RelayContext, track_namespace: &str) {
        PublishNamespaceDone
            .handle(
                ctx,
                REMOTE_RELAY,
                &PublishNamespaceDoneHandler {
                    track_namespace: ns(track_namespace),
                    request_id: None,
                },
            )
            .await;
    }

    #[tokio::test]
    async fn withdrawing_a_parent_namespace_keeps_the_relay_subscription_and_child_announcement() {
        // Arrange
        let (ctx, relay_recorded, subscriber_recorded) =
            relay_session_publishing("APP/room", &["APP/room", "APP/room/cam1"]).await;

        // Act
        withdraw_relay_namespace(&ctx, "APP/room").await;

        // Assert: the published child keeps the subscription and its announcement
        assert!(relay_recorded.namespace_subscriptions().is_empty());
        assert!(
            ctx.namespaces
                .state()
                .relay_subscriptions
                .sessions_under_prefix(&ns("APP/room"))
                .contains(&REMOTE_RELAY)
        );
        assert_eq!(
            ctx.namespaces.state().announced(NAMESPACE_SUBSCRIBER),
            BTreeSet::from([ns("APP/room/cam1")])
        );
        assert_eq!(
            subscriber_recorded.namespace_announcements(),
            vec![
                "publish APP/room".to_string(),
                "publish APP/room/cam1".to_string(),
                "done APP/room".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn withdrawing_the_last_child_after_its_parent_releases_the_relay_subscription() {
        // Arrange
        let (ctx, relay_recorded, _) =
            relay_session_publishing("APP/room", &["APP/room", "APP/room/cam1"]).await;
        withdraw_relay_namespace(&ctx, "APP/room").await;

        // Act
        withdraw_relay_namespace(&ctx, "APP/room/cam1").await;

        // Assert
        assert_eq!(
            relay_recorded.namespace_subscriptions(),
            vec!["unsubscribe APP/room"]
        );
        assert!(
            ctx.namespaces
                .state()
                .relay_subscriptions
                .sessions_under_prefix(&ns("APP/room"))
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_namespace_published_again_keeps_its_relay_subscription() {
        // Arrange: "APP/room" was withdrawn, and is published again while a
        // child of it keeps the subscription
        let (ctx, relay_recorded, _) =
            relay_session_publishing("APP/room", &["APP/room", "APP/room/cam1"]).await;
        withdraw_relay_namespace(&ctx, "APP/room").await;
        let replaced = ctx
            .namespaces
            .state()
            .relay_subscriptions
            .insert(REMOTE_RELAY, &ns("APP/room"));
        assert_eq!(replaced, None);

        // Act: the child goes before the new announcement arrives
        withdraw_relay_namespace(&ctx, "APP/room/cam1").await;

        // Assert
        assert!(relay_recorded.namespace_subscriptions().is_empty());
    }

    #[tokio::test]
    async fn withdrawing_a_child_keeps_a_wider_relay_subscription() {
        // Arrange: "APP" was subscribed, and its own announcement is still on the way
        let (ctx, relay_recorded, _) = relay_session_publishing("APP", &["APP/room/cam1"]).await;

        // Act
        withdraw_relay_namespace(&ctx, "APP/room/cam1").await;

        // Assert
        assert!(relay_recorded.namespace_subscriptions().is_empty());
        assert!(
            ctx.namespaces
                .state()
                .relay_subscriptions
                .sessions_under_prefix(&ns("APP"))
                .contains(&REMOTE_RELAY)
        );
    }
}

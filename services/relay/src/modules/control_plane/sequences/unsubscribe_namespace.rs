use moqt::namespace::NamespaceInterest;

use crate::modules::domain::track_key::TrackNamespace;
use crate::modules::{
    control_plane::relay_context::RelayContext,
    domain::{session_id::SessionId, session_peer::SessionPeer},
    namespace_registry::namespace_state::PeerRemoval,
};

pub(crate) struct UnsubscribeNamespace;

impl UnsubscribeNamespace {
    pub(crate) async fn handle(
        &self,
        ctx: &RelayContext,
        session_id: SessionId,
        track_namespace_prefix: &TrackNamespace,
        interest: NamespaceInterest,
        request_id: Option<u64>,
    ) {
        tracing::info!(
            session_id = %session_id,
            track_namespace_prefix = %track_namespace_prefix,
            ?interest,
            request_id,
            "UNSUBSCRIBE_NAMESPACE received"
        );

        let removal = {
            let mut state = ctx.namespaces.state();
            let removal =
                state.unsubscribe(session_id, track_namespace_prefix, interest, request_id);
            if removal == PeerRemoval::NotRegistered {
                return;
            }
            if interest.includes_namespaces() {
                state.forget_announced(session_id, track_namespace_prefix, None);
            }
            removal
        };
        if removal == PeerRemoval::NoClientsRemain
            && super::session_peer(session_id, &ctx.forwarder).await == SessionPeer::Client
        {
            Self::cleanup_empty_namespace_subscription(ctx, track_namespace_prefix).await;
        }
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.sequence.unsubscribe_namespace.cleanup_empty_namespace_subscription",
        skip_all,
        fields(track_namespace_prefix = %track_namespace_prefix)
    )]
    pub(crate) async fn cleanup_empty_namespace_subscription(
        ctx: &RelayContext,
        track_namespace_prefix: &TrackNamespace,
    ) {
        ctx.namespaces
            .state()
            .purge_relay_publications(track_namespace_prefix);

        if let Err(err) = ctx
            .namespace_routes
            .reconcile_subscriber(track_namespace_prefix, &ctx.namespaces)
            .await
        {
            tracing::warn!(
                error = ?err,
                track_namespace_prefix = %track_namespace_prefix,
                "failed to register namespace subscription route"
            );
        }

        let relay_sessions = ctx
            .namespaces
            .state()
            .relay_subscriptions
            .sessions_under_prefix(track_namespace_prefix);
        for session_id in relay_sessions {
            let _serialized = ctx.namespaces.lock_relay_session(session_id).await;
            let released = ctx
                .namespaces
                .state()
                .release_relay_subscriptions_under(session_id, track_namespace_prefix);
            for track_namespace in released {
                if let Err(err) = ctx
                    .forwarder
                    .unsubscribe_namespace(session_id, track_namespace.clone())
                    .await
                {
                    tracing::warn!(
                        error = ?err,
                        session_id = session_id.as_u64(),
                        %track_namespace,
                        "failed to unsubscribe the namespace at its publisher relay"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, sync::Arc};

    use moqt::SessionEvent;

    use super::*;
    use crate::modules::{
        auth::{
            test_support::{
                app_token, connect_client, spawn_relay, spawn_relay_and_connect_client,
            },
            verified_token::VerifiedToken,
        },
        domain::request_key::UpstreamRequestKey,
        test_support::{
            mock_session::{
                add_recorded_relay_session, mock_new_session, session_repository,
                session_repository_with_sessions,
            },
            relay_clients::{next_event, publish_namespace, subscribe_namespace},
            stub_route_registry::StubRouteRegistry,
        },
    };
    use crate::modules::{
        namespace_registry::{
            announcement::{Announcement, AnnouncementKind, Delivery},
            namespace_state::NamespaceSubscription,
        },
        test_support::{directory_fixtures::client_subscription, ns},
    };

    #[tokio::test]
    async fn an_unsubscribe_of_a_refused_subscription_changes_nothing() {
        // Arrange: the session holds "APP/room" under Request ID 1, with its
        // announced namespace and relay subscription
        const SUBSCRIBER: SessionId = SessionId::new(2);
        const RELAY: SessionId = SessionId::new(4);
        let (mut repository, _session_added_receiver) = session_repository();
        let (new_session, _) = mock_new_session(SUBSCRIBER, VerifiedToken::full_access());
        repository.add(new_session);
        let repository = Arc::new(tokio::sync::Mutex::new(repository));
        let recorded = add_recorded_relay_session(&repository, RELAY).await;
        let route_registry = Arc::new(StubRouteRegistry::with_namespace_routes(&[]));
        let ctx = RelayContext::for_test_on(repository, route_registry.clone());
        let prefix = ns("APP/room");
        let namespace = ns("APP/room/cam1");
        assert!(ctx.namespaces.state().subscribe(
            SUBSCRIBER,
            &prefix,
            NamespaceSubscription {
                request_id: 1,
                ..client_subscription(NamespaceInterest::Namespaces)
            },
        ));
        assert!(ctx.namespaces.state().publish(
            UpstreamRequestKey::new(SessionId::new(1), 0),
            SessionPeer::Client,
            &namespace
        ));
        assert!(matches!(
            ctx.namespaces.state().decide(&Announcement {
                session_id: SUBSCRIBER,
                track_namespace: namespace.clone(),
                kind: AnnouncementKind::Published {
                    subscriber_peer: SessionPeer::Client,
                },
            }),
            Ok(Delivery::SubscribedNamespace(_))
        ));
        let _ = ctx
            .namespaces
            .state()
            .relay_subscriptions
            .insert(RELAY, &namespace);
        ctx.namespace_routes
            .reconcile_subscriber(&prefix, &ctx.namespaces)
            .await
            .unwrap();

        // Act: Request ID 2 is a refused stream's event for the same prefix
        UnsubscribeNamespace {}
            .handle(
                &ctx,
                SUBSCRIBER,
                &prefix,
                NamespaceInterest::Namespaces,
                Some(2),
            )
            .await;

        // Assert: no subscription, announcement, route or relay subscription changed
        assert!(
            ctx.namespaces
                .state()
                .subscription(SUBSCRIBER, &prefix, NamespaceInterest::Namespaces)
                .is_some()
        );
        assert_eq!(
            ctx.namespaces.state().announced(SUBSCRIBER),
            BTreeSet::from([namespace.clone()])
        );
        assert!(recorded.namespace_subscriptions().is_empty());
        assert_eq!(
            route_registry.namespace_subscriber_calls(),
            ["register APP/room"]
        );

        // Act: the held subscription's own Request ID withdraws it
        UnsubscribeNamespace {}
            .handle(
                &ctx,
                SUBSCRIBER,
                &prefix,
                NamespaceInterest::Namespaces,
                Some(1),
            )
            .await;

        // Assert
        assert!(
            ctx.namespaces
                .state()
                .subscription(SUBSCRIBER, &prefix, NamespaceInterest::Namespaces)
                .is_none()
        );
        assert!(ctx.namespaces.state().announced(SUBSCRIBER).is_empty());
        assert_eq!(
            recorded.namespace_subscriptions(),
            ["unsubscribe APP/room/cam1"]
        );
        assert_eq!(
            route_registry.namespace_subscriber_calls(),
            ["register APP/room", "unregister APP/room"]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn namespaces_announced_after_unsubscribe_namespace_are_not_forwarded() {
        // Arrange: the relay answers "APP/lobby" only after it handled the UNSUBSCRIBE_NAMESPACE
        let (relay, watcher) = spawn_relay_and_connect_client(app_token(Some(""), Some(""))).await;
        let announcer = connect_client(&relay).await;
        subscribe_namespace(&watcher, "APP/room").await;
        watcher
            .subscriber()
            .unsubscribe_namespace(ns("APP/room"))
            .await
            .unwrap();
        subscribe_namespace(&watcher, "APP/lobby").await;

        // Act
        publish_namespace(&announcer, "APP/room/y").await;
        publish_namespace(&announcer, "APP/lobby/z").await;
        let event = next_event(&watcher).await;

        // Assert: "APP/room/y" would have arrived first had it been forwarded
        let SessionEvent::PublishNamespace(announced) = event else {
            panic!("expected PUBLISH_NAMESPACE, got {event:?}");
        };
        assert_eq!(announced.track_namespace, ns("APP/lobby/z"));
        announced.ok().await.unwrap();
    }

    #[tokio::test]
    async fn the_last_client_leaving_a_prefix_ends_the_relay_subscriptions_under_it() {
        // Arrange
        const PUBLISHER_RELAY: SessionId = SessionId::new(4);
        let repository =
            session_repository_with_sessions(Vec::new(), VerifiedToken::full_access()).await;
        let recorded = add_recorded_relay_session(&repository, PUBLISHER_RELAY).await;
        let ctx = RelayContext::for_test(repository);
        for track_namespace in ["APP/room/alice", "APP/lobby/bob"] {
            ctx.namespaces
                .state()
                .relay_subscriptions
                .insert(PUBLISHER_RELAY, &ns(track_namespace));
        }

        // Act
        UnsubscribeNamespace::cleanup_empty_namespace_subscription(&ctx, &ns("APP/room")).await;

        // Assert
        assert_eq!(
            recorded.namespace_subscriptions(),
            vec!["unsubscribe APP/room/alice"]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_last_unsubscribe_namespace_of_a_prefix_removes_its_route() {
        // Arrange
        let route_registry = Arc::new(StubRouteRegistry::with_namespace_routes(&[]));
        let relay = spawn_relay(app_token(Some(""), Some("")), route_registry.clone()).await;
        let watcher = connect_client(&relay).await;
        subscribe_namespace(&watcher, "APP/room").await;

        // Act
        watcher
            .subscriber()
            .unsubscribe_namespace(ns("APP/room"))
            .await
            .unwrap();
        subscribe_namespace(&watcher, "APP/lobby").await;

        // Assert
        assert_eq!(
            route_registry.namespace_subscriber_calls(),
            [
                "register APP/room",
                "unregister APP/room",
                "register APP/lobby"
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unsubscribe_namespace_keeps_the_route_while_another_client_watches_the_prefix() {
        // Arrange
        let route_registry = Arc::new(StubRouteRegistry::with_namespace_routes(&[]));
        let relay = spawn_relay(app_token(Some(""), Some("")), route_registry.clone()).await;
        let leaving = connect_client(&relay).await;
        let staying = connect_client(&relay).await;
        subscribe_namespace(&leaving, "APP/room").await;
        subscribe_namespace(&staying, "APP/room").await;

        // Act
        leaving
            .subscriber()
            .unsubscribe_namespace(ns("APP/room"))
            .await
            .unwrap();
        subscribe_namespace(&leaving, "APP/lobby").await;

        // Assert
        assert_eq!(
            route_registry.namespace_subscriber_calls(),
            ["register APP/room", "register APP/lobby"]
        );
    }
}

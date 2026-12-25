#[cfg(test)]
use crate::modules::test_support::track_steps::TrackStep;
use crate::modules::{
    control_plane::{
        relay_context::RelayContext,
        sequences::{
            has_track_publisher, publish_namespace_done::PublishNamespaceDone,
            unsubscribe_namespace::UnsubscribeNamespace, withdraw_released_track_route,
        },
    },
    directory::track::RemovedSessionSubscriptions,
    domain::session_id::SessionId,
    namespace_registry::namespace_state::RemovedNamespaces,
};

pub(super) async fn abandon_session(session_id: SessionId, ctx: RelayContext) -> SessionId {
    {
        let repository = ctx.forwarder.repository.lock().await;
        repository.close(
            session_id,
            moqt::TerminationErrorCode::InternalError,
            "session worker failed",
        );
    }
    cleanup_session(session_id, &ctx).await;
    session_id
}

pub(crate) async fn cleanup_session(session_id: SessionId, ctx: &RelayContext) {
    let was_client = {
        let mut repository = ctx.forwarder.repository.lock().await;
        let was_client = repository.is_client_session(session_id);
        repository.remove(session_id);
        was_client
    };
    #[cfg(test)]
    ctx.directory.steps.before(TrackStep::CleanUp).await;
    let removed_namespaces = ctx.namespaces.state().remove_session(session_id);
    let removed = ctx.directory.remove_session(session_id);
    ctx.cache_store.forget_downstream_session(session_id);
    cleanup_removed_session(session_id, was_client, removed, removed_namespaces, ctx).await;
}

async fn cleanup_removed_session(
    removed_session_id: SessionId,
    was_client: bool,
    removed: RemovedSessionSubscriptions,
    removed_namespaces: RemovedNamespaces,
    ctx: &RelayContext,
) {
    let table = ctx.directory.as_ref();
    let forwarder = &ctx.forwarder;

    for removed_downstream in removed.downstream_subscriptions {
        withdraw_released_track_route(
            table,
            ctx.namespace_routes.as_ref(),
            &removed_downstream.track_key,
            &removed_downstream.released_upstream_subscriptions,
        )
        .await;
        for released in removed_downstream.released_upstream_subscriptions {
            if released.publisher_session_id != removed_session_id
                && let Err(err) = forwarder
                    .unsubscribe(released.publisher_session_id, &released.subscription)
                    .await
            {
                tracing::debug!(
                    error = ?err,
                    publisher_session_id = released.publisher_session_id,
                    request_id = released.subscription.request_id(),
                    "failed to forward upstream unsubscribe during session cleanup"
                );
            }
        }
    }

    for track_key in removed.upstream_track_keys {
        if !has_track_publisher(ctx, &track_key) {
            table.publisher_left(&ctx.cache_store, &track_key);
        }
        if was_client {
            ctx.namespace_routes.withdraw_track(&track_key, table).await;
        }
    }

    if was_client {
        for track_namespace_prefix in removed_namespaces.client_prefixes {
            UnsubscribeNamespace::cleanup_empty_namespace_subscription(
                ctx,
                &track_namespace_prefix,
            )
            .await;
        }
    }

    for track_namespace in removed_namespaces.publications {
        PublishNamespaceDone::notify_local_subscribers(
            ctx,
            removed_session_id,
            was_client,
            &track_namespace,
        )
        .await;
        if was_client {
            PublishNamespaceDone::withdraw_namespace_publication(ctx, &track_namespace).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use moqt::{QUIC, SessionEvent, TerminationErrorCode, Version};

    use crate::config::DEFAULT_RENDEZVOUS_TIMEOUT;
    use crate::modules::test_support::ns;
    use crate::modules::{
        auth::test_support::{
            app_token, client_endpoint, connect, connect_client, relay_server_offering,
            relay_token, spawn_relay,
        },
        cascading::route_registry::NoopRelayRouteRegistry,
        test_support::{
            relay_clients::{next_event, publish_namespace, subscribe_namespace},
            stub_route_registry::StubRouteRegistry,
            within,
        },
    };

    #[tokio::test]
    async fn a_client_is_told_when_the_relay_publishing_its_namespace_disconnects() {
        for version in [Version::Draft14, Version::Draft18, Version::Draft23] {
            // Arrange
            let relay = relay_server_offering(
                relay_token(),
                Arc::new(NoopRelayRouteRegistry),
                &[version],
                DEFAULT_RENDEZVOUS_TIMEOUT,
            );
            let outer = relay.server.spawn_client_transport::<QUIC>(0).unwrap();
            let inner = relay.server.spawn_inner_transport::<QUIC>(0).unwrap();
            let watcher = connect(outer.local_port, client_endpoint(None)).await;
            let publisher =
                connect(inner.local_port, client_endpoint(Some("relay".to_string()))).await;
            subscribe_namespace(&watcher, "anon/room").await;
            publish_namespace(&publisher, "anon/room/camera").await;
            let SessionEvent::PublishNamespace(announced) = next_event(&watcher).await else {
                panic!("expected the camera namespace");
            };
            announced.ok().await.unwrap();

            // Act
            publisher.close_with_error(TerminationErrorCode::NoError, "leaving");

            // Assert
            let SessionEvent::PublishNamespaceDone(done) = next_event(&watcher).await else {
                panic!("expected the camera namespace to be withdrawn");
            };
            assert_eq!(done.track_namespace, ns("anon/room/camera"));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn disconnect_of_the_last_namespace_subscriber_removes_its_route() {
        // Arrange
        let route_registry = Arc::new(StubRouteRegistry::with_namespace_routes(&[]));
        let relay = spawn_relay(app_token(Some(""), Some("")), route_registry.clone()).await;
        let watcher = connect_client(&relay).await;
        subscribe_namespace(&watcher, "APP/room").await;

        // Act
        watcher.close_with_error(TerminationErrorCode::NoError, "leaving");

        // Assert
        within(async {
            while !route_registry
                .namespace_subscriber_calls()
                .contains(&"unregister APP/room".to_string())
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
    }
}

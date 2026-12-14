use std::time::Duration;

use tokio::time::Instant;

use crate::modules::{
    control_plane::relay_context::RelayContext,
    directory::RendezvousWake,
    domain::{session_peer::SessionPeer, track_key::TrackKey},
};

/// How a SUBSCRIBE's hold for a publisher ended (draft-18 §10.2.6).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HoldEnd {
    PublisherAppeared,
    TimedOut,
}

/// Waits until the track has a publisher, at most `timeout`. Register the
/// hold that `wake` wakes before calling, so a publisher appearing during
/// the first lookup wakes it.
///
/// For a client, the namespace is marked watched first, so a publisher on
/// another relay is announced here (PUBLISH_NAMESPACE or PUBLISH) and
/// wakes the hold; one that appeared before is found by the lookup.
pub(super) async fn wait_for_publisher(
    ctx: &RelayContext,
    track_key: &TrackKey,
    requester: SessionPeer,
    timeout: Duration,
    wake: &RendezvousWake,
) -> HoldEnd {
    let deadline = Instant::now() + timeout;
    if requester == SessionPeer::Client {
        ctx.watched_namespace_routes
            .watch(&track_key.track_namespace, &ctx.namespaces)
            .await;
    }
    loop {
        let publishers = ctx
            .upstream_publisher_resolver
            .resolve(
                &ctx.directory,
                &ctx.namespaces,
                &track_key.track_namespace,
                &track_key.track_name,
                requester,
            )
            .await;
        if !publishers.is_empty() {
            return HoldEnd::PublisherAppeared;
        }
        tokio::select! {
            _ = wake.publisher_appeared() => {}
            _ = tokio::time::sleep_until(deadline) => return HoldEnd::TimedOut,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use super::*;
    use crate::modules::test_support::ns;
    use crate::modules::{
        cascading::route_registry::{NoopRelayRouteRegistry, RelayRouteRegistry},
        domain::session_id::SessionId,
        test_support::{
            mock_session::detached_session_repository,
            stub_route_registry::{PublisherLookup, StubRouteRegistry},
        },
    };

    const SUBSCRIBER_SESSION: SessionId = 2;
    const REQUEST_ID: u64 = 100;

    fn track_key() -> TrackKey {
        TrackKey::new(ns("ns"), "track")
    }

    fn context() -> RelayContext {
        context_on(Arc::new(NoopRelayRouteRegistry))
    }

    fn context_on(route_registry: Arc<dyn RelayRouteRegistry>) -> RelayContext {
        RelayContext::for_test_on(
            Arc::new(tokio::sync::Mutex::new(detached_session_repository())),
            route_registry,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn a_publisher_appearing_ends_the_wait() {
        // Arrange
        let ctx = context();
        let publisher = ctx.clone();
        let waiting = tokio::spawn(async move {
            let waiter = ctx.directory.register_rendezvous_waiter(
                SUBSCRIBER_SESSION,
                REQUEST_ID,
                track_key(),
                SessionPeer::Client,
            );
            wait_for_publisher(
                &ctx,
                &track_key(),
                SessionPeer::Client,
                Duration::from_secs(10),
                &waiter.wake(),
            )
            .await
        });
        tokio::task::yield_now().await;

        // Act: a PUBLISH_NAMESPACE of the track's namespace
        publisher
            .namespaces
            .state()
            .publish(SUBSCRIBER_SESSION, SessionPeer::Client, 0, &ns("ns"));
        publisher.directory.note_publisher_appeared(&ns("ns"), None);

        // Assert: the notification ends the wait without waiting out the deadline
        let outcome = tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("the appearing publisher should end the wait")
            .unwrap();
        assert_eq!(outcome, HoldEnd::PublisherAppeared);
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_wait_is_announced_to_other_relays_before_it_looks() {
        // Arrange
        let registry = Arc::new(StubRouteRegistry::new(PublisherLookup::NotFound));
        let ctx = context_on(registry.clone());
        let waiter = ctx.directory.register_rendezvous_waiter(
            SUBSCRIBER_SESSION,
            REQUEST_ID,
            track_key(),
            SessionPeer::Client,
        );

        // Act
        let outcome = wait_for_publisher(
            &ctx,
            &track_key(),
            SessionPeer::Client,
            Duration::from_millis(200),
            &waiter.wake(),
        )
        .await;

        // Assert: a publisher relay now sends PUBLISH_NAMESPACE here
        assert_eq!(outcome, HoldEnd::TimedOut);
        assert_eq!(registry.watched_namespace_calls(), vec!["register ns"]);
    }
}

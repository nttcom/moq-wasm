use crate::modules::{
    control_plane::relay_context::RelayContext,
    domain::{session_id::SessionId, track_key::TrackKey},
};

/// Unsubscribes the tracks a publisher announced with PUBLISH that nobody on
/// this draining relay subscribes to, so a publisher that also publishes on
/// the relay named by GOAWAY stops sending them here (draft-22 §7.6.1).
pub(crate) struct ReleaseUnwatchedPublishes;

impl ReleaseUnwatchedPublishes {
    pub(crate) async fn handle(&self, ctx: &RelayContext, publisher_session_id: SessionId) {
        for (track_key, released) in ctx
            .directory
            .release_unwatched_published_subscriptions(publisher_session_id)
        {
            super::release_upstream_subscriptions(ctx, &track_key, std::slice::from_ref(&released))
                .await;
        }
    }

    /// Only this track: another track of the same publisher may have no
    /// PUBLISH_OK yet.
    pub(crate) async fn handle_track(&self, ctx: &RelayContext, track_key: &TrackKey) {
        for released in ctx.directory.release_unwatched_published_track(track_key) {
            super::release_upstream_subscriptions(ctx, track_key, std::slice::from_ref(&released))
                .await;
        }
    }
}

#[cfg(test)]
mod tests {

    use std::sync::Arc;

    use super::*;
    use crate::modules::cascading::namespace_routes::NamespaceRoutes;
    use crate::modules::test_support::directory_fixtures::downstream_subscription;
    use crate::modules::{
        directory::track::SubscriptionInitiator,
        domain::session_peer::SessionPeer,
        test_support::{
            directory_fixtures::{
                PUBLISHER_SESSION, UPSTREAM_REQUEST_ID, UpstreamReleaseContext, delivery_control,
                register_downstream, track_key, upstream_release_context,
            },
            stub_route_registry::{PublisherLookup, StubRouteRegistry},
        },
    };

    async fn release(ctx: &UpstreamReleaseContext) {
        release_with(ctx, Arc::new(NamespaceRoutes::unregistered())).await;
    }

    async fn release_with(ctx: &UpstreamReleaseContext, namespace_routes: Arc<NamespaceRoutes>) {
        ReleaseUnwatchedPublishes
            .handle(&ctx.relay_context(namespace_routes), PUBLISHER_SESSION)
            .await;
    }

    #[tokio::test]
    async fn a_published_track_nobody_watches_is_unsubscribed() {
        // Arrange
        let ctx = upstream_release_context(SubscriptionInitiator::Publisher).await;

        // Act
        release(&ctx).await;

        // Assert
        assert_eq!(
            ctx.recorded.unsubscribed_request_ids(),
            vec![UPSTREAM_REQUEST_ID]
        );
        ctx.recorded.wait_ingest_stopped(UPSTREAM_REQUEST_ID).await;
        assert!(ctx.table.upstream_tracks.get(&track_key()).is_none());
    }

    #[tokio::test]
    async fn an_unwatched_published_track_has_its_route_withdrawn() {
        // Arrange
        let ctx = upstream_release_context(SubscriptionInitiator::Publisher).await;
        let route_registry = Arc::new(StubRouteRegistry::new(PublisherLookup::MustNotBeCalled));
        let namespace_routes = Arc::new(NamespaceRoutes::new(route_registry.clone()));
        namespace_routes
            .reconcile_track(&track_key(), &ctx.table)
            .await
            .unwrap();

        // Act
        release_with(&ctx, namespace_routes.clone()).await;

        // Assert
        assert!(!ctx.table.has_client_published_track(&track_key()));
        assert_eq!(
            route_registry.unregistered_track_publishers(),
            vec![track_key()]
        );
    }

    #[tokio::test]
    async fn a_watched_published_track_stays_until_its_last_subscriber_leaves() {
        // Arrange
        let ctx = upstream_release_context(SubscriptionInitiator::Publisher).await;
        let _registered = register_downstream(
            &ctx.table,
            100,
            10,
            SessionPeer::Client,
            downstream_subscription(track_key(), None),
            delivery_control(true),
        )
        .unwrap();

        // Act
        release(&ctx).await;

        // Assert
        assert!(ctx.recorded.unsubscribed_request_ids().is_empty());
        assert!(ctx.recorded.ingests_stopped().is_empty());
    }

    #[tokio::test]
    async fn a_published_track_with_an_unanswered_forwarded_publish_stays() {
        // Arrange
        let ctx = upstream_release_context(SubscriptionInitiator::Publisher).await;
        let _offer = ctx
            .table
            .begin_forwarded_publish(&track_key(), 100)
            .unwrap();

        // Act
        release(&ctx).await;

        // Assert
        assert!(ctx.recorded.unsubscribed_request_ids().is_empty());
        assert!(ctx.recorded.ingests_stopped().is_empty());
    }

    #[tokio::test]
    async fn a_track_the_relay_subscribed_to_is_left_to_its_subscribers() {
        // Arrange
        let ctx = upstream_release_context(SubscriptionInitiator::Subscriber).await;

        // Act
        release(&ctx).await;

        // Assert
        assert!(ctx.recorded.unsubscribed_request_ids().is_empty());
        assert!(ctx.recorded.ingests_stopped().is_empty());
    }
}

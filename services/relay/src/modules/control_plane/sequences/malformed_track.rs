use crate::modules::{control_plane::relay_context::RelayContext, domain::track_key::TrackKey};

pub(crate) struct MalformedTrackCleanup;

/// Whether `error` failed a request because its track is malformed
/// (draft-18 §2.4.2): moqt refuses a SUBSCRIBE_OK or FETCH_OK whose
/// Immutable Properties are malformed (§12.7) with MALFORMED_TRACK, as does a
/// relay that detected the track malformed.
pub(crate) fn refused_as_malformed(failure: &moqt::RequestFailure) -> bool {
    failure.code() == moqt::RequestErrorCode::MalformedTrack
}

impl MalformedTrackCleanup {
    pub(crate) async fn handle(&self, ctx: &RelayContext, track_key: &TrackKey) {
        let RelayContext {
            directory: table,
            forwarder,
            namespace_routes,
            ..
        } = ctx;
        let released = table.remove_upstream_track(track_key);
        // draft-18 §2.4.2: a held SUBSCRIBE answers MALFORMED_TRACK at once.
        table.note_publisher_appeared(&track_key.track_namespace, Some(&track_key.track_name));
        // draft-14 §2.5: the cache latch makes the whole track malformed, so
        // every publisher's subscription is ended, not only the reporting one.
        for (publisher_session_id, producer) in released {
            super::release_upstream(
                forwarder,
                publisher_session_id,
                &producer.state.subscription,
            )
            .await;
        }
        namespace_routes.withdraw_track(track_key, table).await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::modules::cascading::namespace_routes::NamespaceRoutes;
    use crate::modules::{
        directory::track::SubscriptionInitiator,
        domain::session_id::SessionId,
        test_support::{
            directory_fixtures::{
                UPSTREAM_REQUEST_ID, UpstreamReleaseContext, track_key, upstream_release_context,
            },
            stub_route_registry::{PublisherLookup, StubRouteRegistry},
        },
    };

    async fn run_cleanup(ctx: &UpstreamReleaseContext) {
        run_cleanup_with(ctx, Arc::new(NamespaceRoutes::unregistered())).await;
    }

    async fn run_cleanup_with(
        ctx: &UpstreamReleaseContext,
        namespace_routes: Arc<NamespaceRoutes>,
    ) {
        MalformedTrackCleanup
            .handle(&ctx.relay_context(namespace_routes), &track_key())
            .await;
        ctx.forwarder.queues.flushed_all().await;
    }

    #[tokio::test]
    async fn detection_unsubscribes_upstream_and_stops_ingress() {
        // Arrange
        let ctx = upstream_release_context(SubscriptionInitiator::Subscriber).await;

        // Act
        run_cleanup(&ctx).await;

        // Assert
        assert!(ctx.table.upstream_tracks.is_empty());
        assert_eq!(
            ctx.recorded.unsubscribed_request_ids(),
            vec![UPSTREAM_REQUEST_ID]
        );
        ctx.recorded.wait_ingest_stopped(UPSTREAM_REQUEST_ID).await;
    }

    #[tokio::test]
    async fn duplicate_detection_reports_are_idempotent() {
        // Arrange: the first report already ran the cleanup.
        let ctx = upstream_release_context(SubscriptionInitiator::Subscriber).await;
        run_cleanup(&ctx).await;
        ctx.recorded.wait_ingest_stopped(UPSTREAM_REQUEST_ID).await;

        // Act: a second reader reports the same detection.
        run_cleanup(&ctx).await;

        // Assert
        assert_eq!(
            ctx.recorded.unsubscribed_request_ids(),
            vec![UPSTREAM_REQUEST_ID]
        );
        assert_eq!(ctx.recorded.ingests_stopped(), vec![UPSTREAM_REQUEST_ID]);
    }

    #[tokio::test]
    async fn detection_ends_the_upstream_subscription_of_every_publisher() {
        // Arrange
        const OTHER_PUBLISHER_SESSION: SessionId = SessionId::new(3);
        const OTHER_UPSTREAM_REQUEST_ID: u64 = 43;
        let ctx = upstream_release_context(SubscriptionInitiator::Subscriber).await;
        let other = ctx
            .add_publisher(OTHER_PUBLISHER_SESSION, OTHER_UPSTREAM_REQUEST_ID)
            .await;

        // Act
        run_cleanup(&ctx).await;

        // Assert
        assert!(ctx.table.upstream_tracks.is_empty());
        ctx.recorded.wait_ingest_stopped(UPSTREAM_REQUEST_ID).await;
        other.wait_ingest_stopped(OTHER_UPSTREAM_REQUEST_ID).await;
        assert_eq!(
            ctx.recorded.unsubscribed_request_ids(),
            vec![UPSTREAM_REQUEST_ID]
        );
        assert_eq!(
            other.unsubscribed_request_ids(),
            vec![OTHER_UPSTREAM_REQUEST_ID]
        );
    }

    #[tokio::test]
    async fn detection_of_a_published_track_withdraws_its_route() {
        // Arrange
        let ctx = upstream_release_context(SubscriptionInitiator::Publisher).await;
        let route_registry = Arc::new(StubRouteRegistry::new(PublisherLookup::MustNotBeCalled));
        let namespace_routes = Arc::new(NamespaceRoutes::new(route_registry.clone()));
        namespace_routes
            .reconcile_track(&track_key(), &ctx.table)
            .await
            .unwrap();

        // Act
        run_cleanup_with(&ctx, namespace_routes.clone()).await;

        // Assert
        assert!(!ctx.table.has_client_published_track(&track_key()));
        assert_eq!(
            route_registry.unregistered_track_publishers(),
            vec![track_key()]
        );
    }
}

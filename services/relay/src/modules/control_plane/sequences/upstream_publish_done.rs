use crate::modules::{
    control_plane::relay_context::RelayContext,
    data_plane::ingress::ingest_task::UpstreamEnd,
    domain::{publish_done_reason::PublishDoneReason, session_id::SessionId},
};

pub(crate) struct UpstreamPublishDone;

impl UpstreamPublishDone {
    /// PUBLISH_DONE arrives on the control stream, often before the streams
    /// it counts (draft-18 §10.11), so the subscription's ingest first reads
    /// them; `finish` ends the subscription once it has.
    pub(crate) async fn handle(
        &self,
        ctx: &RelayContext,
        publisher_session_id: SessionId,
        upstream_request_id: u64,
        end: UpstreamEnd,
    ) {
        let Err(end) = ctx.directory.drain_upstream_subscription(
            publisher_session_id,
            upstream_request_id,
            end,
        ) else {
            tracing::debug!("PUBLISH_DONE received; reading the streams still inbound");
            return;
        };
        self.finish(ctx, publisher_session_id, upstream_request_id, end.reason)
            .await;
    }

    /// Ends the upstream subscription PUBLISH_DONE ended with `end`, and the
    /// downstream subscriptions of its track when no publisher is left.
    pub(crate) async fn finish(
        &self,
        ctx: &RelayContext,
        publisher_session_id: SessionId,
        upstream_request_id: u64,
        end: PublishDoneReason,
    ) {
        let RelayContext {
            directory: table,
            cache_store,
            namespace_routes,
            ..
        } = ctx;
        let Some(track_key) =
            table.end_upstream_subscription(publisher_session_id, upstream_request_id, end)
        else {
            tracing::debug!("PUBLISH_DONE for no active upstream subscription");
            return;
        };
        if !super::has_track_publisher(ctx, &track_key) {
            cache_store.publisher_left(&track_key);
        }
        namespace_routes.withdraw_track(&track_key, table).await;
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::oneshot::{self, error::TryRecvError};

    use std::sync::Arc;

    use super::*;
    use crate::modules::test_support::directory_fixtures::delivery_control;
    use crate::modules::test_support::directory_fixtures::downstream_subscription;
    use crate::modules::{
        cascading::namespace_routes::NamespaceRoutes, data_plane::cache::store::TrackCacheStore,
    };
    use crate::modules::{
        directory::track::SubscriptionInitiator,
        domain::session_peer::SessionPeer,
        test_support::directory_fixtures::{
            PUBLISHER_SESSION, UPSTREAM_REQUEST_ID, UpstreamReleaseContext, register_downstream,
            track_key, upstream_release_context,
        },
    };

    const DOWNSTREAM_SESSION: SessionId = 2;
    const DOWNSTREAM_SUBSCRIBE_ID: u64 = 100;

    async fn receive_publish_done(
        ctx: &UpstreamReleaseContext,
        upstream_request_id: u64,
        stream_count: u64,
    ) {
        UpstreamPublishDone
            .handle(
                &relay_context(ctx),
                PUBLISHER_SESSION,
                upstream_request_id,
                UpstreamEnd {
                    reason: PublishDoneReason::publisher_session_closed(),
                    stream_count,
                },
            )
            .await;
    }

    /// `ctx` with a cache of its own, so ending the track leaves `ctx`'s
    /// cache alone.
    fn relay_context(ctx: &UpstreamReleaseContext) -> RelayContext {
        RelayContext {
            cache_store: Arc::new(TrackCacheStore::new()),
            ..ctx.relay_context(Arc::new(NamespaceRoutes::unregistered()))
        }
    }

    fn register_client_downstream(
        ctx: &UpstreamReleaseContext,
    ) -> oneshot::Receiver<PublishDoneReason> {
        register_downstream(
            &ctx.table,
            DOWNSTREAM_SESSION,
            DOWNSTREAM_SUBSCRIBE_ID,
            SessionPeer::Client,
            downstream_subscription(track_key(), None),
            delivery_control(true),
        )
        .unwrap()
        .stop_receiver
    }

    #[tokio::test]
    async fn publish_done_keeps_the_subscription_while_its_counted_streams_are_inbound() {
        // Arrange
        let ctx = upstream_release_context(SubscriptionInitiator::Subscriber).await;
        let mut runner_stop_receiver = register_client_downstream(&ctx);

        // Act
        receive_publish_done(&ctx, UPSTREAM_REQUEST_ID, 1).await;

        // Assert
        assert_eq!(runner_stop_receiver.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(ctx.table.upstream_tracks.len(), 1);
        assert!(ctx.recorded.ingests_stopped().is_empty());
    }

    #[tokio::test]
    async fn the_drained_subscription_ends_the_downstream_subscriptions_and_stops_ingress() {
        // Arrange
        let ctx = upstream_release_context(SubscriptionInitiator::Subscriber).await;
        let mut runner_stop_receiver = register_client_downstream(&ctx);

        // Act
        UpstreamPublishDone
            .finish(
                &relay_context(&ctx),
                PUBLISHER_SESSION,
                UPSTREAM_REQUEST_ID,
                PublishDoneReason::publisher_session_closed(),
            )
            .await;

        // Assert
        assert_eq!(
            runner_stop_receiver.try_recv(),
            Ok(PublishDoneReason::publisher_session_closed())
        );
        assert!(ctx.table.upstream_tracks.is_empty());
        assert!(ctx.table.downstream_subscription_states().is_empty());
        assert!(ctx.recorded.unsubscribed_request_ids().is_empty());
        ctx.recorded.wait_ingest_stopped(UPSTREAM_REQUEST_ID).await;
    }

    #[tokio::test]
    async fn publish_done_for_another_request_changes_nothing() {
        // Arrange
        let ctx = upstream_release_context(SubscriptionInitiator::Subscriber).await;

        // Act
        receive_publish_done(&ctx, UPSTREAM_REQUEST_ID + 1, 0).await;

        // Assert
        assert_eq!(ctx.table.upstream_tracks.len(), 1);
        assert!(ctx.recorded.ingests_stopped().is_empty());
    }
}

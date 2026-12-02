use moqt::{RequestErrorCode, namespace::NamespaceInterest};

use crate::modules::{
    cascading::{
        inter_relay_connection_manager::InterRelayConnectionManager,
        namespace_routes::NamespaceRoutes, route_registry::RelayRouteRegistry,
    },
    control_plane::{
        control_message_forwarder::ControlMessageForwarder,
        sequences::{
            CascadingRelayContext, IngestRequest,
            downstream_publish::{
                DownstreamPublish, downstream_publish_task::DownstreamPublishTask,
            },
        },
    },
    data_plane::cache::store::TrackCacheStore,
    directory::{
        InMemoryLocalPubSubDirectory,
        track::{Producer, ProducerOrigin, ProducerState},
    },
    domain::{
        publish_done_reason::PublishDoneReason, session_id::SessionId, session_peer::SessionPeer,
        track_key::TrackKey,
    },
    session::{handler::publish::PublishHandler, subscription::UpstreamSubscription},
};

use moqt::subscribe::FilterType;

pub(crate) struct Publish;

impl Publish {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn handle(
        &self,
        session_id: SessionId,
        table: &InMemoryLocalPubSubDirectory,
        forwarder: &ControlMessageForwarder,
        cache_store: &TrackCacheStore,
        downstream_publish: &DownstreamPublish,
        cascading_relay_context: CascadingRelayContext<'_>,
        handler: Box<dyn PublishHandler>,
    ) {
        let upstream_subscription = handler.subscription(0, FilterType::LargestObject);
        tracing::debug!(
            session_id = %session_id,
            track_namespace = %upstream_subscription.track_namespace(),
            track_name = %upstream_subscription.track_name(),
            track_alias = %upstream_subscription.track_alias(),
            "PUBLISH received"
        );
        let publisher_peer = super::session_peer(session_id, forwarder).await;
        let is_origin_client = publisher_peer == SessionPeer::Client;
        let track_key = TrackKey::new(
            upstream_subscription.track_namespace(),
            upstream_subscription.track_name(),
        );

        let forward = match self
            .register_upstream_subscription(
                session_id,
                publisher_peer,
                table,
                forwarder,
                cache_store,
                handler.as_ref(),
                &upstream_subscription,
            )
            .await
        {
            Ok(forward) => forward,
            Err(error) => {
                tracing::error!(
                    ?error,
                    session_id = %session_id,
                    track_namespace = %upstream_subscription.track_namespace(),
                    track_name = %upstream_subscription.track_name(),
                    "failed to register upstream subscription"
                );
                if handler
                    .error(
                        RequestErrorCode::InternalError,
                        "Failed to start ingress for published track".to_string(),
                    )
                    .await
                    .is_err()
                {
                    tracing::error!("failed to send PUBLISH_ERROR. close session.");
                }
                return;
            }
        };

        if is_origin_client
            && !self
                .register_route(
                    session_id,
                    upstream_subscription.request_id(),
                    table,
                    cache_store,
                    cascading_relay_context.namespace_routes,
                    &track_key,
                    handler.as_ref(),
                )
                .await
        {
            return;
        }

        self.notify_namespace_subscribers(
            downstream_publish,
            cascading_relay_context,
            &track_key,
            is_origin_client,
            handler._forward(),
        )
        .await;

        let subscribe_kept = forward.is_none();
        let forward = forward.unwrap_or(false);
        if handler.ok(&upstream_subscription, forward).await.is_err() {
            tracing::error!("failed to send PUBLISH_OK. close session.");
            return;
        }
        if subscribe_kept
            && let Err(error) = forwarder
                .unsubscribe(session_id, &upstream_subscription)
                .await
        {
            tracing::warn!(
                ?error,
                publisher_session_id = %session_id,
                request_id = upstream_subscription.request_id(),
                "failed to unsubscribe the PUBLISH of a subscribed track"
            );
        }
        tracing::info!(
            session_id = %session_id,
            track_namespace = %upstream_subscription.track_namespace(),
            track_name = %upstream_subscription.track_name(),
            track_alias = %upstream_subscription.track_alias(),
            forward,
            "PUBLISH handled"
        );
    }

    /// Runs after the PUBLISH joins the directory, so a concurrent withdrawal
    /// sees this client and keeps the route. Returns `false` after rejecting
    /// the PUBLISH with PUBLISH_ERROR.
    #[tracing::instrument(
        level = "debug",
        name = "relay.sequence.publish.register_route",
        skip_all,
        fields(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name)
    )]
    #[allow(clippy::too_many_arguments)]
    async fn register_route(
        &self,
        session_id: SessionId,
        request_id: u64,
        table: &InMemoryLocalPubSubDirectory,
        cache_store: &TrackCacheStore,
        namespace_routes: &NamespaceRoutes,
        track_key: &TrackKey,
        handler: &dyn PublishHandler,
    ) -> bool {
        let Err(err) = namespace_routes.reconcile_track(track_key, table).await else {
            return true;
        };
        tracing::warn!(
            error = ?err,
            track_namespace = %track_key.track_namespace,
            track_name = %track_key.track_name,
            "failed to register track route"
        );
        table.end_upstream_subscription(
            session_id,
            request_id,
            PublishDoneReason::publisher_session_closed(),
        );
        if !table.has_track_publisher(track_key) {
            cache_store.publisher_left(track_key);
        }
        namespace_routes.withdraw_track(track_key, table).await;
        if handler
            .error(
                RequestErrorCode::InternalError,
                "failed to register the track route".to_string(),
            )
            .await
            .is_err()
        {
            tracing::error!("failed to send PUBLISH_ERROR. close session.");
        }
        false
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.sequence.publish.notify_namespace_subscribers",
        skip_all,
        fields(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name)
    )]
    async fn notify_namespace_subscribers(
        &self,
        downstream_publish: &DownstreamPublish,
        cascading_relay_context: CascadingRelayContext<'_>,
        track_key: &TrackKey,
        is_origin_client: bool,
        published_forward: bool,
    ) {
        self.notify_local_namespace_subscribers(downstream_publish, track_key);

        if is_origin_client {
            self.notify_remote_subscribers(
                downstream_publish,
                track_key,
                published_forward,
                cascading_relay_context.route_registry,
                cascading_relay_context.inter_relay_connection_manager,
            )
            .await;
        }
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.sequence.publish.notify_local_namespace_subscribers",
        skip_all,
        fields(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name)
    )]
    fn notify_local_namespace_subscribers(
        &self,
        downstream_publish: &DownstreamPublish,
        track_key: &TrackKey,
    ) {
        let subscribers = downstream_publish
            .table
            .get_namespace_subscribers(&track_key.track_namespace, NamespaceInterest::Tracks);
        for (subscriber_session_id, subscription) in subscribers {
            if !downstream_publish.table.offers_track(
                subscriber_session_id,
                &subscription,
                track_key,
            ) {
                continue;
            }
            let _publish_task = DownstreamPublishTask::run(
                downstream_publish.clone(),
                subscriber_session_id,
                track_key.clone(),
                subscription.forward,
            );
        }
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.sequence.publish.register_upstream_subscription",
        skip_all,
        fields(session_id = %session_id)
    )]
    #[allow(clippy::too_many_arguments)]
    async fn register_upstream_subscription(
        &self,
        session_id: SessionId,
        publisher_peer: SessionPeer,
        table: &InMemoryLocalPubSubDirectory,
        forwarder: &ControlMessageForwarder,
        cache_store: &TrackCacheStore,
        handler: &dyn PublishHandler,
        subscription: &UpstreamSubscription,
    ) -> anyhow::Result<Option<bool>> {
        let track_key = TrackKey::new(subscription.track_namespace(), subscription.track_name());
        let state = ProducerState {
            subscription: subscription.clone(),
            expires: None,
            content_exists: subscription.content_exists(),
            origin: ProducerOrigin::Publish,
            peer: publisher_peer,
            forward: true,
            on_demand: !handler._forward(),
        };

        handler.accept_data_receiver().await;

        let Some(ingest) = super::start_ingest(
            forwarder,
            cache_store,
            IngestRequest {
                subscriber_session_id: session_id,
                publisher_session_id: session_id,
                track_key: track_key.clone(),
                subscription: subscription.clone(),
            },
        )
        .await
        else {
            anyhow::bail!("publisher session not found");
        };

        Ok(super::register_published_subscription(
            table,
            forwarder,
            track_key,
            session_id,
            Producer::new(state, ingest),
        )
        .await)
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.sequence.publish.notify_remote_subscribers",
        skip_all,
        fields(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name)
    )]
    async fn notify_remote_subscribers(
        &self,
        downstream_publish: &DownstreamPublish,
        track_key: &TrackKey,
        published_forward: bool,
        route_registry: &dyn RelayRouteRegistry,
        inter_relay_connection_manager: &InterRelayConnectionManager,
    ) {
        let routes = match route_registry
            .find_namespace_subscribers(&track_key.track_namespace)
            .await
        {
            Ok(routes) => routes,
            Err(err) => {
                tracing::warn!(error = ?err, "failed to find remote publish subscribers");
                return;
            }
        };

        for relay in routes {
            let Some(session_id) =
                super::connect_relay(inter_relay_connection_manager, &relay).await
            else {
                continue;
            };

            tracing::debug!(
                relay_id = %relay.relay_id,
                session_id = session_id,
                "forwarding PUBLISH to remote relay"
            );
            // A track published on demand stays on demand on the remote
            // relay, which asks for it only while a client there takes it.
            let _publish_task = DownstreamPublishTask::run(
                downstream_publish.clone(),
                session_id,
                track_key.clone(),
                published_forward,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use moqt::{
        RequestFailure,
        publish::{GroupBoundary, Origin, OutgoingObject, PublishOption, Retention},
        subscribe::SubscribeOption,
    };

    use crate::modules::{
        auth::test_support::{app_token, connect_client, spawn_relay_with_verifier},
        test_support::{
            relay_clients::{NAMESPACE, TRACK, publish_namespace, subscribe_track},
            within,
        },
    };

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_publish_after_the_relay_s_subscribe_is_refused_and_the_open_group_keeps_flowing() {
        // Arrange: the relay's SUBSCRIBE carries group 0 to the subscriber
        let relay = spawn_relay_with_verifier(app_token(Some(""), Some(""))).await;
        let publisher = Arc::new(connect_client(&relay).await);
        let origin = Origin::default();
        origin
            .ensure_track(NAMESPACE, TRACK, 0, Retention::NewestOnly)
            .await;
        publish_namespace(&publisher, NAMESPACE).await;
        let events = tokio::spawn({
            let (publisher, origin) = (publisher.clone(), origin.clone());
            async move {
                while let Ok(event) = publisher.receive_event().await {
                    origin.handle(event).await;
                }
            }
        });
        let subscriber = connect_client(&relay).await;
        let subscription = subscribe_track(&subscriber, SubscribeOption::default()).await;
        let mut reader = subscriber.subscriber().track_reader(&subscription);
        let write = |group, payload: &'static str| {
            origin.write(
                NAMESPACE,
                TRACK,
                OutgoingObject::plain(group, payload.into()),
            )
        };
        write(GroupBoundary::Next, "a").await.unwrap();
        let first = within(reader.next_object()).await.unwrap().unwrap();

        // Act: the publisher tries PUBLISH for the track after the SUBSCRIBE_OK, then writes the next object of group 0
        let published = within(publisher.publisher().publish(
            NAMESPACE.to_string(),
            TRACK.to_string(),
            PublishOption::default(),
        ))
        .await;
        write(GroupBoundary::Within, "b").await.unwrap();
        let second = tokio::time::timeout(Duration::from_secs(2), reader.next_object()).await;
        events.abort();

        // Assert: draft-18 §5.1, the connection already has the relay's
        // subscription to the track, so the PUBLISH is not sent and the rest of
        // group 0 still reaches the subscriber
        assert!(
            matches!(published, Err(RequestFailure::DuplicateSubscription)),
            "{published:?}"
        );
        assert_eq!((first.group_id, first.object_id), (0, 0));
        let second = second
            .expect("the rest of group 0 was cut")
            .unwrap()
            .unwrap();
        assert_eq!(
            (second.group_id, second.object_id, second.payload),
            (0, 1, "b".into())
        );
    }
}

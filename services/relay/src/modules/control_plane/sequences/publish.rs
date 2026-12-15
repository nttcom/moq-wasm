use moqt::{RequestErrorCode, namespace::NamespaceInterest};

use crate::modules::{
    control_plane::{
        relay_context::RelayContext,
        sequences::{
            IngestRequest, downstream_publish::downstream_publish_task::DownstreamPublishTask,
        },
    },
    directory::track::{Producer, ProducerState, SubscriptionInitiator},
    domain::{
        publish_done_reason::PublishDoneReason, session_id::SessionId, session_peer::SessionPeer,
        track_key::TrackKey,
    },
    session::{handler::publish::PublishHandler, subscription::UpstreamSubscription},
};

use moqt::subscribe::FilterType;

pub(crate) struct Publish;

impl Publish {
    pub(crate) async fn handle(
        &self,
        ctx: &RelayContext,
        session_id: SessionId,
        handler: Box<dyn PublishHandler>,
    ) {
        let forwarder = &ctx.forwarder;
        let upstream_subscription = handler.subscription(0, FilterType::LargestObject);
        tracing::debug!(
            session_id = %session_id,
            track_namespace = %upstream_subscription.track_namespace(),
            track_name = %upstream_subscription.track_name(),
            track_alias = %upstream_subscription.track_alias(),
            "PUBLISH received"
        );
        let publisher_peer = super::session_peer(session_id, forwarder).await;
        let is_client_session = publisher_peer == SessionPeer::Client;
        let track_key = TrackKey::new(
            upstream_subscription.track_namespace().clone(),
            upstream_subscription.track_name().clone(),
        );

        let forward = match self
            .register_upstream_subscription(
                ctx,
                session_id,
                publisher_peer,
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
                if let Err(error) = handler
                    .error(
                        RequestErrorCode::InternalError,
                        "Failed to start ingress for published track".to_string(),
                    )
                    .await
                {
                    tracing::debug!(
                        ?error,
                        session_id = %session_id,
                        track_namespace = %upstream_subscription.track_namespace(),
                        track_name = %upstream_subscription.track_name(),
                        track_alias = %upstream_subscription.track_alias(),
                        "failed to send PUBLISH_ERROR"
                    );
                }
                return;
            }
        };

        if is_client_session
            && !self
                .register_route(
                    ctx,
                    session_id,
                    upstream_subscription.request_id(),
                    &track_key,
                    handler.as_ref(),
                )
                .await
        {
            return;
        }

        self.notify_namespace_subscribers(ctx, &track_key, is_client_session, handler._forward())
            .await;

        if let Err(error) = handler.ok(&upstream_subscription, forward).await {
            tracing::debug!(
                ?error,
                session_id = %session_id,
                track_namespace = %upstream_subscription.track_namespace(),
                track_name = %upstream_subscription.track_name(),
                track_alias = %upstream_subscription.track_alias(),
                "failed to send PUBLISH_OK"
            );
            return;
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
    async fn register_route(
        &self,
        ctx: &RelayContext,
        session_id: SessionId,
        request_id: u64,
        track_key: &TrackKey,
        handler: &dyn PublishHandler,
    ) -> bool {
        let RelayContext {
            directory: table,
            cache_store,
            namespace_routes,
            ..
        } = ctx;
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
        if !super::has_track_publisher(ctx, track_key) {
            cache_store.publisher_left(track_key);
        }
        namespace_routes.withdraw_track(track_key, table).await;
        if let Err(error) = handler
            .error(
                RequestErrorCode::InternalError,
                "failed to register the track route".to_string(),
            )
            .await
        {
            tracing::debug!(
                ?error,
                session_id = %session_id,
                track_namespace = %handler.track_namespace(),
                track_name = %handler.track_name(),
                track_alias = %handler.track_alias(),
                "failed to send PUBLISH_ERROR"
            );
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
        ctx: &RelayContext,
        track_key: &TrackKey,
        is_client_session: bool,
        published_forward: bool,
    ) {
        self.notify_local_namespace_subscribers(ctx, track_key);

        if is_client_session {
            self.notify_remote_subscribers(ctx, track_key, published_forward)
                .await;
        }
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.sequence.publish.notify_local_namespace_subscribers",
        skip_all,
        fields(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name)
    )]
    fn notify_local_namespace_subscribers(&self, ctx: &RelayContext, track_key: &TrackKey) {
        let subscribers = ctx
            .namespaces
            .state()
            .subscribers(&track_key.track_namespace, NamespaceInterest::Tracks);
        for (subscriber_session_id, subscription) in subscribers {
            if !ctx
                .directory
                .offers_track(subscriber_session_id, &subscription, track_key)
            {
                continue;
            }
            let _publish_task = DownstreamPublishTask::run(
                ctx.clone(),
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
    async fn register_upstream_subscription(
        &self,
        ctx: &RelayContext,
        session_id: SessionId,
        publisher_peer: SessionPeer,
        handler: &dyn PublishHandler,
        subscription: &UpstreamSubscription,
    ) -> anyhow::Result<bool> {
        let track_key = TrackKey::new(
            subscription.track_namespace().clone(),
            subscription.track_name().clone(),
        );
        let state = ProducerState {
            subscription: subscription.clone(),
            expires: None,
            content_exists: subscription.content_exists(),
            initiator: SubscriptionInitiator::Publisher,
            peer: publisher_peer,
            forward: true,
            on_demand: !handler._forward(),
        };

        handler.accept_data_receiver().await;

        let Some(ingest) = super::start_ingest(
            &ctx.forwarder,
            &ctx.cache_store,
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
            &ctx.directory,
            &ctx.forwarder,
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
        ctx: &RelayContext,
        track_key: &TrackKey,
        published_forward: bool,
    ) {
        let routes = match ctx
            .route_registry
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
                super::connect_relay(&ctx.inter_relay_connection_manager, &relay).await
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
                ctx.clone(),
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
        publish::{GroupBoundary, OriginalPublisher, OutgoingObject, PublishOption, Retention},
        subscribe::SubscribeOption,
    };

    use crate::modules::domain::track_key::TrackName;
    use crate::modules::test_support::ns;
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
        let origin = OriginalPublisher::default();
        origin
            .ensure_track(
                &ns(NAMESPACE),
                &TrackName::from(TRACK),
                0,
                Retention::NewestOnly,
            )
            .await
            .unwrap();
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
        let (namespace, track) = (ns(NAMESPACE), TrackName::from(TRACK));
        let write = |group, payload: &'static str| {
            origin.write(
                &namespace,
                &track,
                OutgoingObject::plain(group, payload.into()),
            )
        };
        write(GroupBoundary::Next, "a").await.unwrap();
        let first = within(reader.next_object()).await.unwrap().unwrap();

        // Act: the publisher tries PUBLISH for the track after the SUBSCRIBE_OK, then writes the next object of group 0
        let published = within(publisher.publisher().publish(
            ns(NAMESPACE),
            TrackName::from(TRACK),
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

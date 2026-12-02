use moqt::{RequestErrorCode, namespace::NamespaceInterest};

use crate::modules::{
    cascading::namespace_routes::ReconciledRoute,
    control_plane::{
        control_message_forwarder::ControlMessageForwarder,
        relay_context::RelayContext,
        sequences::{
            publish_namespace_done::PublishNamespaceDone,
            subscribe::pending_producer_task::subscribe_publishers,
        },
        upstream_publisher_resolver::UpstreamPublisher,
    },
    directory::InMemoryLocalPubSubDirectory,
    domain::{session_id::SessionId, session_peer::SessionPeer},
    session::handler::publish_namespace::PublishNamespaceHandler,
};

pub(crate) struct PublishNamespace;

impl PublishNamespace {
    pub(crate) async fn handle(
        &self,
        ctx: &RelayContext,
        session_id: SessionId,
        handler: &dyn PublishNamespaceHandler,
    ) {
        let RelayContext {
            directory: table,
            forwarder,
            ..
        } = ctx;
        let track_namespace = handler.track_namespace();
        tracing::info!(
            session_id = %session_id,
            request_id = handler.request_id(),
            track_namespace = %track_namespace,
            "PUBLISH_NAMESPACE received"
        );

        let peer = super::session_peer(session_id, forwarder).await;
        let is_origin = peer == SessionPeer::Client;
        // Announced on a replaced subscription that ended before this was
        // heard; the wider subscription announces it again.
        if !is_origin
            && ctx
                .inter_relay_connection_manager
                .namespace_subscriptions
                .is_superseded(session_id, handler.request_id())
        {
            tracing::debug!(session_id, request_id = handler.request_id(), %track_namespace, "namespace of a replaced namespace subscription ignored");
            return;
        }

        table.register_publish_namespace(
            session_id,
            handler.request_id(),
            track_namespace.to_string(),
            peer,
        );
        // Held until remote subscriber relays are told, so they get this
        // PUBLISH_NAMESPACE after the DONE of an earlier withdrawal.
        let _reconciled = if is_origin {
            let Some(reconciled) = self.register_route(ctx, session_id, handler).await else {
                return;
            };
            Some(reconciled)
        } else {
            None
        };

        if let Err(e) = handler.ok().await {
            tracing::error!(error = ?e, "PUBLISH_NAMESPACE failed");
            return;
        }

        self.notify_to_subscribers(track_namespace, peer, table, forwarder)
            .await;

        if is_origin {
            Self::join_tracks_wanting_publishers(
                session_id,
                track_namespace,
                SessionPeer::Client,
                Some(session_id),
                vec![UpstreamPublisher::Session(session_id)],
                ctx,
            );
            self.notify_remote_subscribers(ctx, track_namespace).await;
        } else {
            Self::join_tracks_wanting_publisher_relays(ctx, session_id, track_namespace).await;
        }
    }

    /// A relay forwards a PUBLISH_NAMESPACE on whatever session it holds to
    /// this relay, so the publishing relays are looked up in the route
    /// registry and reached over the sessions this relay keeps per relay;
    /// subscribing over the announcing session could duplicate one of them.
    async fn join_tracks_wanting_publisher_relays(
        ctx: &RelayContext,
        announcing_session_id: SessionId,
        track_namespace: &str,
    ) {
        let relays = match ctx
            .route_registry
            .find_active_namespace_publishers(track_namespace)
            .await
        {
            Ok(relays) => relays,
            Err(err) => {
                tracing::warn!(error = ?err, %track_namespace, "failed to find publisher relays to join");
                return;
            }
        };
        Self::join_tracks_wanting_publishers(
            announcing_session_id,
            track_namespace,
            SessionPeer::Relay,
            None,
            relays.into_iter().map(UpstreamPublisher::Relay).collect(),
            ctx,
        );
    }

    /// draft-14 §8.4: a publisher announcing a namespace whose tracks other
    /// publishers already feed is subscribed to each of them.
    fn join_tracks_wanting_publishers(
        announcing_session_id: SessionId,
        track_namespace: &str,
        publisher_peer: SessionPeer,
        publisher_session_id: Option<SessionId>,
        publishers: Vec<UpstreamPublisher>,
        ctx: &RelayContext,
    ) {
        if publishers.is_empty() {
            return;
        }
        for entry in ctx.directory.tracks_wanting_publisher(
            track_namespace,
            publisher_peer,
            publisher_session_id,
        ) {
            tracing::debug!(
                track_namespace = %entry.track_key.track_namespace,
                track_name = %entry.track_key.track_name,
                "subscribing newly announced publishers to an active track"
            );
            subscribe_publishers(ctx, &entry, announcing_session_id, publishers.clone(), None);
        }
    }

    /// A namespace another relay announced reaches client subscribers only
    /// (split horizon).
    #[tracing::instrument(
        level = "debug",
        name = "relay.sequence.publish_namespace.notify_to_subscribers",
        skip_all,
        fields(track_namespace = %track_namespace)
    )]
    async fn notify_to_subscribers(
        &self,
        track_namespace: &str,
        publisher_peer: SessionPeer,
        table: &InMemoryLocalPubSubDirectory,
        forwarder: &ControlMessageForwarder,
    ) {
        let subscribers =
            table.get_namespace_subscribers(track_namespace, NamespaceInterest::Namespaces);
        tracing::debug!("The namespace are subscribed by: {:?}", subscribers.keys());
        for (session_id, subscription) in subscribers {
            if publisher_peer == SessionPeer::Relay && subscription.peer == SessionPeer::Relay {
                continue;
            }
            forwarder
                .publish_namespace(session_id, track_namespace.to_string(), || {
                    table.announces_namespace_to(subscription.peer, track_namespace)
                })
                .await;
        }
    }

    /// Withdraws the publication when its route cannot be registered, from the
    /// namespace subscribers too: one that subscribed while the route was
    /// registering was told of it.
    #[tracing::instrument(
        level = "debug",
        name = "relay.sequence.publish_namespace.register_route",
        skip_all,
        fields(track_namespace = %handler.track_namespace())
    )]
    async fn register_route<'a>(
        &self,
        ctx: &'a RelayContext,
        session_id: SessionId,
        handler: &dyn PublishNamespaceHandler,
    ) -> Option<ReconciledRoute<'a>> {
        let RelayContext {
            directory: table,
            forwarder,
            namespace_routes,
            ..
        } = ctx;
        let track_namespace = handler.track_namespace();
        let err = match namespace_routes
            .reconcile_publisher(track_namespace, table)
            .await
        {
            Ok(reconciled) => return Some(reconciled),
            Err(err) => err,
        };
        tracing::warn!(error = ?err, track_namespace = %track_namespace, "failed to register namespace route");
        table.unregister_publish_namespace(session_id, Some(handler.request_id()), track_namespace);
        PublishNamespaceDone::notify_local_subscribers(
            session_id,
            true,
            track_namespace,
            table,
            forwarder,
        )
        .await;
        if let Err(err) = namespace_routes
            .reconcile_publisher(track_namespace, table)
            .await
        {
            tracing::warn!(error = ?err, track_namespace = %track_namespace, "failed to register namespace route");
        }
        if handler
            .error(
                RequestErrorCode::InternalError,
                "failed to register the namespace route".to_string(),
            )
            .await
            .is_err()
        {
            tracing::error!("failed to send `PUBLISH_NAMESPACE_ERROR`");
        }
        None
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.sequence.publish_namespace.notify_remote_subscribers",
        skip_all,
        fields(track_namespace = %track_namespace)
    )]
    async fn notify_remote_subscribers(&self, ctx: &RelayContext, track_namespace: &str) {
        let routes = match ctx
            .route_registry
            .find_namespace_subscribers(track_namespace)
            .await
        {
            Ok(routes) => routes,
            Err(err) => {
                tracing::warn!(
                    error = ?err,
                    track_namespace = %track_namespace,
                    "failed to find remote namespace subscribers"
                );
                return;
            }
        };
        for relay in routes {
            let Some(session_id) =
                super::connect_relay(&ctx.inter_relay_connection_manager, &relay).await
            else {
                continue;
            };

            ctx.forwarder
                .publish_namespace_to_relay(session_id, track_namespace.to_string())
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::modules::test_support::directory_fixtures::delivery_control;
    use crate::modules::test_support::directory_fixtures::downstream_subscription;
    use std::{sync::Arc, time::Duration};

    use moqt::{SessionEvent, namespace::join_namespace};

    use super::*;
    use crate::modules::{
        auth::{
            test_support::{app_token, connect_client, spawn_relay_with_verifier},
            verified_token::VerifiedToken,
        },
        directory::track::SubscriptionInitiator,
        domain::track_key::TrackKey,
        test_support::{
            directory_fixtures::{PUBLISHER_SESSION, register_downstream, table_with_upstream},
            mock_session::{
                MockPublishNamespaceHandler, RecordedControlMessages,
                recorded_session_answering_subscribe, session_repository_with_session, wait_until,
            },
            relay_clients::{next_event, publish_namespace, subscribe_namespace},
        },
    };

    const ANNOUNCING_PUBLISHER: SessionId = 3;

    const ANNOUNCING_UPSTREAM_REQUEST_ID: u64 = 1;

    async fn announce(table: &Arc<InMemoryLocalPubSubDirectory>) -> RecordedControlMessages {
        let (session, recorded) =
            recorded_session_answering_subscribe(|| moqt::object::ContentExists::False);
        let repository = session_repository_with_session(
            ANNOUNCING_PUBLISHER,
            session,
            VerifiedToken::full_access(),
        )
        .await;
        let ctx = RelayContext {
            directory: table.clone(),
            ..RelayContext::for_test(repository)
        };
        PublishNamespace
            .handle(
                &ctx,
                ANNOUNCING_PUBLISHER,
                &MockPublishNamespaceHandler::new("ns"),
            )
            .await;
        recorded
    }

    #[tokio::test]
    async fn a_publisher_announcing_the_namespace_of_a_watched_track_is_subscribed_to_it() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let table = Arc::new(table);
        register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap();

        // Act
        let recorded = announce(&table).await;

        // Assert
        recorded
            .wait_ingest_started(ANNOUNCING_UPSTREAM_REQUEST_ID)
            .await;
        let publishers = || {
            table
                .track_state(&TrackKey::new("ns", "track"))
                .map(|track| track.producers.into_keys().collect::<Vec<_>>())
        };
        wait_until(|| publishers() == Some(vec![PUBLISHER_SESSION, ANNOUNCING_PUBLISHER]))
            .await
            .expect("the announcing publisher should join the track");
    }

    #[tokio::test]
    async fn a_track_nobody_watches_is_not_subscribed_on_announcement() {
        // Arrange
        let (table, _) = table_with_upstream(SubscriptionInitiator::Publisher);
        let table = Arc::new(table);

        // Act
        let recorded = announce(&table).await;

        // Assert
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(recorded.data_receivers().is_empty());
    }

    #[tokio::test]
    async fn a_namespace_element_containing_slash_reaches_a_watcher_as_one_element() {
        // Arrange
        let relay = spawn_relay_with_verifier(app_token(Some(""), Some(""))).await;
        let watcher = connect_client(&relay).await;
        let publisher = connect_client(&relay).await;
        subscribe_namespace(&watcher, "APP").await;
        let namespace = ["APP", "directory/filename"];

        // Act
        publish_namespace(&publisher, &join_namespace(&namespace)).await;

        // Assert
        let SessionEvent::PublishNamespace(announced) = next_event(&watcher).await else {
            panic!("expected the namespace to be forwarded");
        };
        assert_eq!(announced.track_namespace_tuple, namespace);
    }
}

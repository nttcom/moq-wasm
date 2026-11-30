use crate::modules::{
    cascading::{
        inter_relay_connection_manager::InterRelayConnectionManager,
        namespace_routes::NamespaceRoutes,
    },
    control_plane::{
        control_message_forwarder::ControlMessageForwarder,
        sequences::{
            CascadingRelayContext,
            downstream_publish::{
                DownstreamPublish, downstream_publish_task::DownstreamPublishTask,
            },
            unsubscribe_namespace::UnsubscribeNamespace,
        },
    },
    directory::{
        InMemoryLocalPubSubDirectory,
        track::{NamespaceSubscription, PrefixMatch},
    },
    domain::{session_id::SessionId, session_peer::SessionPeer, track_key::namespace_has_prefix},
    session::handler::{
        subscribe_namespace::SubscribeNamespaceHandler,
        subscribe_namespace_update::SubscribeNamespaceUpdateHandler,
    },
};
use std::collections::HashSet;

use moqt::{
    RequestErrorCode,
    namespace::{NamespaceInterest, PrefixUpdateAnswer},
};

pub(crate) struct SubscribeNameSpace;

/// What a namespace subscription is offered: the tracks and namespaces under
/// `prefix`, less those under `already_offered`, the prefix it was moved
/// from, which were offered when it got that prefix. draft-18 §10.9.2:
/// updating the prefix has no effect on existing subscriptions.
#[derive(Clone, Copy)]
struct Offer<'a> {
    prefix: &'a str,
    already_offered: Option<&'a str>,
}

impl Offer<'_> {
    fn was_offered(&self, track_namespace: &str) -> bool {
        self.already_offered
            .is_some_and(|prefix| namespace_has_prefix(track_namespace, prefix))
    }
}

impl SubscribeNameSpace {
    pub(crate) async fn handle(
        &self,
        session_id: SessionId,
        downstream_publish: &DownstreamPublish,
        cascading_relay_context: CascadingRelayContext<'_>,
        handler: &dyn SubscribeNamespaceHandler,
    ) {
        let DownstreamPublish {
            table, forwarder, ..
        } = downstream_publish;
        let track_namespace_prefix = handler.track_namespace_prefix();
        let subscription = NamespaceSubscription {
            interest: handler.interest(),
            peer: super::session_peer(session_id, forwarder).await,
            forward: handler.forward(),
        };
        tracing::info!(
            session_id = %session_id,
            track_namespace_prefix = %track_namespace_prefix,
            ?subscription,
            "SUBSCRIBE_NAMESPACE received"
        );
        if table.has_overlapping_namespace_subscription(
            session_id,
            track_namespace_prefix,
            subscription.interest,
            None,
        ) {
            tracing::warn!(
                session_id = %session_id,
                track_namespace_prefix = %track_namespace_prefix,
                "SUBSCRIBE_NAMESPACE overlaps an active one of the session"
            );
            if let Err(error) = handler
                .error(
                    RequestErrorCode::NamespacePrefixOverlap,
                    "the prefix overlaps an active SUBSCRIBE_NAMESPACE".to_string(),
                )
                .await
            {
                tracing::warn!(%error, session_id = %session_id, "failed to send SUBSCRIBE_NAMESPACE_ERROR");
            }
            return;
        }
        table.register_subscribe_namespace(
            session_id,
            track_namespace_prefix.to_string(),
            subscription,
        );
        if !self
            .register_route(
                session_id,
                track_namespace_prefix,
                subscription,
                table,
                cascading_relay_context.namespace_routes,
            )
            .await
        {
            if let Err(error) = handler
                .error(
                    RequestErrorCode::InternalError,
                    "failed to register the namespace route".to_string(),
                )
                .await
            {
                tracing::warn!(%error, session_id = %session_id, "failed to send SUBSCRIBE_NAMESPACE_ERROR");
            }
            forget_refused_announcements(
                forwarder,
                session_id,
                track_namespace_prefix,
                subscription,
            )
            .await;
            return;
        }
        if let Err(e) = handler.ok().await {
            tracing::error!(error = ?e, "SUBSCRIBE_NAMESPACE failed");
            return;
        }
        let offer = Offer {
            prefix: track_namespace_prefix,
            already_offered: None,
        };
        let local_namespaces = self
            .forward_matching_publications(session_id, offer, subscription, downstream_publish)
            .await;
        self.subscribe_remote_namespaces(
            session_id,
            offer,
            subscription,
            &local_namespaces,
            table,
            forwarder,
            cascading_relay_context,
        )
        .await;
    }

    /// draft-18 §10.9.2: moves the session's subscription of the handler's
    /// interest to the new prefix, or refuses it with PREFIX_OVERLAP
    /// (§10.2.14). Only what the new prefix covers and the old one did not
    /// is offered, so no track is PUBLISHed nor namespace announced twice. A
    /// refused update ends the subscription, which moqt reports as
    /// UNSUBSCRIBE_NAMESPACE.
    pub(crate) async fn handle_update(
        &self,
        session_id: SessionId,
        downstream_publish: &DownstreamPublish,
        cascading_relay_context: CascadingRelayContext<'_>,
        handler: &dyn SubscribeNamespaceUpdateHandler,
    ) {
        let DownstreamPublish {
            table, forwarder, ..
        } = downstream_publish;
        let track_namespace_prefix = handler.track_namespace_prefix();
        let new_track_namespace_prefix = handler.new_track_namespace_prefix();
        let interest = handler.interest();
        tracing::info!(
            track_namespace_prefix = %track_namespace_prefix,
            new_track_namespace_prefix = %new_track_namespace_prefix,
            ?interest,
            "SUBSCRIBE_NAMESPACE update received"
        );
        let Some(subscription) =
            table.namespace_subscription(session_id, track_namespace_prefix, interest)
        else {
            tracing::warn!("update of a namespace subscription the session does not hold");
            handler
                .error(
                    RequestErrorCode::InternalError,
                    "no such namespace subscription".to_string(),
                )
                .await;
            return;
        };
        // Nothing moves; registering and then releasing the same prefix
        // would drop the subscription.
        if new_track_namespace_prefix == track_namespace_prefix {
            handler.ok().await;
            return;
        }
        if table.has_overlapping_namespace_subscription(
            session_id,
            new_track_namespace_prefix,
            interest,
            Some(track_namespace_prefix),
        ) {
            tracing::info!("updated prefix overlaps another namespace subscription of the session");
            handler
                .error(
                    RequestErrorCode::NamespacePrefixOverlap,
                    "overlaps another namespace subscription of the session".to_string(),
                )
                .await;
            return;
        }
        table.register_subscribe_namespace(
            session_id,
            new_track_namespace_prefix.to_string(),
            subscription,
        );
        if !self
            .register_route(
                session_id,
                new_track_namespace_prefix,
                subscription,
                table,
                cascading_relay_context.namespace_routes,
            )
            .await
        {
            handler
                .error(
                    RequestErrorCode::InternalError,
                    "namespace route not registered".to_string(),
                )
                .await;
            forget_refused_announcements(
                forwarder,
                session_id,
                new_track_namespace_prefix,
                subscription,
            )
            .await;
            return;
        }
        // A failed update ended the subscription (§10.9.1); the
        // UNSUBSCRIBE_NAMESPACE moqt reports for it releases the old prefix.
        let failed = handler.ok().await == PrefixUpdateAnswer::Failed;
        let released_prefix = if failed {
            new_track_namespace_prefix
        } else {
            track_namespace_prefix
        };
        let no_clients_remain =
            table.unregister_subscribe_namespace(session_id, released_prefix, interest);
        if no_clients_remain && subscription.peer == SessionPeer::Client {
            UnsubscribeNamespace::cleanup_empty_namespace_subscription(
                released_prefix,
                table,
                forwarder,
                cascading_relay_context,
            )
            .await;
        }
        if failed {
            tracing::info!("namespace prefix update failed; not applied");
            return;
        }
        if interest.includes_namespaces() {
            forwarder
                .forget_announced_namespaces(
                    session_id,
                    track_namespace_prefix,
                    Some(new_track_namespace_prefix),
                )
                .await;
        }
        let offer = Offer {
            prefix: new_track_namespace_prefix,
            already_offered: Some(track_namespace_prefix),
        };
        let local_namespaces = self
            .forward_matching_publications(session_id, offer, subscription, downstream_publish)
            .await;
        self.subscribe_remote_namespaces(
            session_id,
            offer,
            subscription,
            &local_namespaces,
            table,
            forwarder,
            cascading_relay_context,
        )
        .await;
    }

    /// Registers the prefix's route for a client subscription; withdraws the
    /// subscription when the route cannot be registered.
    #[tracing::instrument(
        level = "debug",
        name = "relay.sequence.subscribe_namespace.register_route",
        skip_all,
        fields(track_namespace_prefix = %track_namespace_prefix)
    )]
    async fn register_route(
        &self,
        session_id: SessionId,
        track_namespace_prefix: &str,
        subscription: NamespaceSubscription,
        table: &InMemoryLocalPubSubDirectory,
        namespace_routes: &NamespaceRoutes,
    ) -> bool {
        if subscription.peer != SessionPeer::Client {
            return true;
        }
        let Err(error) = namespace_routes
            .reconcile_subscriber(track_namespace_prefix, table)
            .await
        else {
            return true;
        };
        tracing::warn!(?error, %track_namespace_prefix, "failed to register namespace subscription route");
        table.unregister_subscribe_namespace(
            session_id,
            track_namespace_prefix,
            subscription.interest,
        );
        if let Err(error) = namespace_routes
            .reconcile_subscriber(track_namespace_prefix, table)
            .await
        {
            tracing::warn!(?error, %track_namespace_prefix, "failed to register namespace subscription route");
        }
        false
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.sequence.subscribe_namespace.forward_matching_publications",
        skip_all,
        fields(session_id = %session_id, track_namespace_prefix = %offer.prefix)
    )]
    /// Returns the namespaces it sent PUBLISH_NAMESPACE for.
    async fn forward_matching_publications(
        &self,
        session_id: SessionId,
        offer: Offer<'_>,
        subscription: NamespaceSubscription,
        downstream_publish: &DownstreamPublish,
    ) -> HashSet<String> {
        let matches = downstream_publish.table.prefix_matches(offer.prefix);
        let mut namespaces = HashSet::new();
        for matched in matches {
            let track_namespace = match &matched {
                PrefixMatch::Track(track_key) => &track_key.track_namespace,
                PrefixMatch::Namespace(track_namespace) => track_namespace,
            };
            if offer.was_offered(track_namespace) {
                continue;
            }
            match matched {
                PrefixMatch::Track(track_key)
                    if downstream_publish.table.offers_track(
                        session_id,
                        &subscription,
                        &track_key,
                    ) =>
                {
                    let _publish_task = DownstreamPublishTask::run(
                        downstream_publish.clone(),
                        session_id,
                        track_key,
                        subscription.forward,
                    );
                }
                PrefixMatch::Namespace(track_namespace)
                    if subscription.interest.includes_namespaces() =>
                {
                    let table = &downstream_publish.table;
                    let announced =
                        || table.announces_namespace_to(subscription.peer, &track_namespace);
                    downstream_publish
                        .forwarder
                        .publish_namespace(session_id, track_namespace.clone(), announced)
                        .await;
                    if announced() {
                        namespaces.insert(track_namespace);
                    }
                }
                PrefixMatch::Track(_) | PrefixMatch::Namespace(_) => {}
            }
        }
        namespaces
    }

    /// Subscribes each namespace other relays publish under the prefix at
    /// those relays, so their NAMESPACE and NAMESPACE_DONE reach the client as
    /// from any publisher. A relay subscriber is skipped (split horizon).
    #[tracing::instrument(
        level = "debug",
        name = "relay.sequence.subscribe_namespace.subscribe_remote_namespaces",
        skip_all,
        fields(session_id = %session_id, track_namespace_prefix = %offer.prefix)
    )]
    #[allow(clippy::too_many_arguments)]
    async fn subscribe_remote_namespaces(
        &self,
        session_id: SessionId,
        offer: Offer<'_>,
        subscription: NamespaceSubscription,
        local_namespaces: &HashSet<String>,
        table: &InMemoryLocalPubSubDirectory,
        forwarder: &ControlMessageForwarder,
        cascading_relay_context: CascadingRelayContext<'_>,
    ) {
        if subscription.peer != SessionPeer::Client || !subscription.interest.includes_namespaces()
        {
            return;
        }
        let mut track_namespaces = match cascading_relay_context
            .route_registry
            .find_namespace_publishers_by_prefix(offer.prefix)
            .await
        {
            Ok(track_namespaces) => track_namespaces,
            Err(err) => {
                tracing::warn!(
                    error = ?err,
                    session_id = session_id,
                    track_namespace_prefix = %offer.prefix,
                    "failed to find remote namespace routes"
                );
                return;
            }
        };

        // Sorted, a namespace comes before those under it, so it is subscribed
        // first and covers them; subscribed after them, it would be refused as
        // overlapping (draft-18 §10.18).
        track_namespaces.sort_unstable();
        // The route registry lists this relay's own namespaces too, which
        // `local_namespaces` holds.
        for track_namespace in track_namespaces {
            if offer.was_offered(&track_namespace) || local_namespaces.contains(&track_namespace) {
                continue;
            }
            subscribe_at_publisher_relays(
                &track_namespace,
                table,
                forwarder,
                cascading_relay_context,
            )
            .await;
        }
    }
}

/// Forgets the namespaces recorded as announced on a refused subscription,
/// since moqt drops them with the request. Call it after sending the error:
/// until then moqt still holds them.
async fn forget_refused_announcements(
    forwarder: &ControlMessageForwarder,
    session_id: SessionId,
    track_namespace_prefix: &str,
    subscription: NamespaceSubscription,
) {
    if subscription.interest.includes_namespaces() {
        forwarder
            .forget_announced_namespaces(session_id, track_namespace_prefix, None)
            .await;
    }
}

async fn subscribe_at_publisher_relays(
    track_namespace: &str,
    table: &InMemoryLocalPubSubDirectory,
    forwarder: &ControlMessageForwarder,
    cascading_relay_context: CascadingRelayContext<'_>,
) {
    let relays = match cascading_relay_context
        .route_registry
        .find_active_namespace_publishers(track_namespace)
        .await
    {
        Ok(relays) => relays,
        Err(err) => {
            tracing::warn!(error = ?err, %track_namespace, "failed to find publisher relays of the namespace");
            return;
        }
    };
    let manager = cascading_relay_context.inter_relay_connection_manager;
    for relay in relays {
        let Some(session_id) = super::connect_relay(manager, &relay).await else {
            continue;
        };
        let _serialized = manager
            .namespace_subscriptions
            .lock_session(session_id)
            .await;
        let Some(replaced) = manager
            .namespace_subscriptions
            .insert(session_id, track_namespace)
        else {
            continue;
        };
        let superseded =
            end_replaced_subscriptions(session_id, &replaced, table, forwarder, manager).await;
        let subscribed = forwarder
            .subscribe_namespace(session_id, track_namespace.to_string())
            .await;
        if let Err(error) = &subscribed {
            manager
                .namespace_subscriptions
                .remove(session_id, track_namespace);
            tracing::warn!(
                %error,
                relay_id = %relay.relay_id,
                session_id = session_id,
                %track_namespace,
                "failed to subscribe the namespace at its publisher relay"
            );
        }
        if !replaced.is_empty() {
            let mut withdrawn = superseded;
            withdrawn.extend(
                manager
                    .namespace_subscriptions
                    .finish_replacement(session_id),
            );
            withdrawn.sort_unstable();
            withdrawn.dedup();
            withdraw_unpublished(
                track_namespace,
                withdrawn,
                subscribed.is_ok(),
                table,
                forwarder,
                cascading_relay_context,
            )
            .await;
        }
    }
}

/// Unsubscribes each of `replaced` and returns the namespaces they brought.
/// Call before subscribing the wider namespace (draft-18 §10.18 refuses an
/// overlap). Their publications leave the directory here. The
/// PUBLISH_NAMESPACEs the unsubscribe ended, heard yet or not, are ignored
/// with their PUBLISH_NAMESPACE_DONEs, so clients keep the namespaces the
/// wider subscription announces again; any other PUBLISH_NAMESPACE_DONE
/// under them waits for `RelayNamespaceSubscriptions::finish_replacement`.
async fn end_replaced_subscriptions(
    session_id: SessionId,
    replaced: &[String],
    table: &InMemoryLocalPubSubDirectory,
    forwarder: &ControlMessageForwarder,
    manager: &InterRelayConnectionManager,
) -> Vec<String> {
    let mut superseded = Vec::new();
    for track_namespace_prefix in replaced {
        let publications =
            table.unregister_publish_namespaces_under(session_id, track_namespace_prefix);
        manager.namespace_subscriptions.supersede(
            session_id,
            publications.iter().map(|(_, request_id)| *request_id),
        );
        superseded.extend(
            publications
                .into_iter()
                .map(|(track_namespace, _)| track_namespace),
        );
        match forwarder
            .unsubscribe_namespace(session_id, track_namespace_prefix.clone())
            .await
        {
            // Includes those announced but not heard of yet.
            Ok(ended) => manager.namespace_subscriptions.supersede(session_id, ended),
            Err(error) => {
                tracing::debug!(%error, session_id, %track_namespace_prefix, "failed to unsubscribe the replaced namespace subscription")
            }
        }
    }
    superseded
}

/// Sends client subscribers PUBLISH_NAMESPACE_DONE for each of
/// `track_namespaces` the route registry no longer lists under
/// `replacement`; a listed one is kept because `replacement` announces it
/// again after its answer. When `replacement` was refused, withdraws all.
async fn withdraw_unpublished(
    replacement: &str,
    track_namespaces: Vec<String>,
    replacement_accepted: bool,
    table: &InMemoryLocalPubSubDirectory,
    forwarder: &ControlMessageForwarder,
    cascading_relay_context: CascadingRelayContext<'_>,
) {
    let published: HashSet<String> = if replacement_accepted {
        cascading_relay_context
            .route_registry
            .find_namespace_publishers_by_prefix(replacement)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(?error, track_namespace_prefix = %replacement, "failed to find remote namespace routes");
                Vec::new()
            })
            .into_iter()
            .collect()
    } else {
        HashSet::new()
    };
    for track_namespace in track_namespaces {
        if published.contains(&track_namespace) {
            continue;
        }
        for (subscriber_session_id, subscription) in
            table.get_namespace_subscribers(&track_namespace, NamespaceInterest::Namespaces)
        {
            if subscription.peer != SessionPeer::Client {
                continue;
            }
            forwarder
                .publish_namespace_done(subscriber_session_id, track_namespace.clone(), || {
                    !table.announces_namespace_to(SessionPeer::Client, &track_namespace)
                })
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::modules::test_support::directory_fixtures::unused_inter_relay_client_config;
    use std::{collections::BTreeSet, sync::Arc, time::Duration};

    use super::*;
    use crate::modules::{
        cascading::{
            inter_relay_connection_manager::InterRelayConnectionManager,
            namespace_routes::NamespaceRoutes,
            route_registry::{NoopRelayRouteRegistry, RelayRouteRegistry},
        },
        control_plane::sequences::{
            CascadingRelayContext, publish_namespace::PublishNamespace,
            publish_namespace_done::PublishNamespaceDone,
        },
        directory::{InMemoryLocalPubSubDirectory, track::ProducerOrigin},
        domain::{session_peer::SessionPeer, track_key::TrackKey},
        test_support::{
            directory_fixtures::{
                DownstreamPublishContext, NAMESPACE_SUBSCRIBER_SESSION, PUBLISHER_SESSION,
                active_upstream, client_subscription, downstream_publish_context,
                downstream_publish_context_for, downstream_publish_context_with_session,
                inter_relay_connection_manager, local_publisher_resolver, namespaces_and_tracks,
                producer, producer_with, table_with_upstream, track_key,
            },
            in_memory_route_registry::InMemoryRouteRegistry,
            mock_session::{
                MockPublishNamespaceHandler, MockSubscribeNamespaceHandler,
                MockSubscribeNamespaceUpdateHandler, PUBLISH_REQUEST_ID, RecordedControlMessages,
                SentMessages, add_recorded_relay_session, detached_session_repository,
                recorded_session_holding_publish_namespace, wait_until,
            },
            stub_route_registry::{PublisherLookup, StubRouteRegistry},
        },
    };

    /// Publishes `ns/alice` from inside SUBSCRIBE_NAMESPACE_OK: after the
    /// subscription is registered and before the existing namespaces are read.
    struct AnnouncingWhileAnswered {
        ctx: DownstreamPublishContext,
    }

    #[async_trait::async_trait]
    impl SubscribeNamespaceHandler for AnnouncingWhileAnswered {
        fn trace_context(&self) -> Option<&moqt::TraceContext> {
            None
        }
        fn track_namespace_prefix(&self) -> &str {
            "ns"
        }

        fn track_namespace_prefix_tuple(&self) -> &[String] {
            &[]
        }

        fn interest(&self) -> NamespaceInterest {
            NamespaceInterest::NamespacesAndTracks
        }

        fn forward(&self) -> bool {
            true
        }

        async fn ok(&self) -> Result<(), moqt::TransportSendError> {
            let inter_relay_connection_manager = InterRelayConnectionManager::new(
                Arc::new(tokio::sync::Mutex::new(detached_session_repository())),
                unused_inter_relay_client_config(),
            );
            PublishNamespace
                .handle(
                    PUBLISHER_SESSION,
                    &self.ctx.table,
                    &self.ctx.forwarder,
                    &self.ctx.cache_store,
                    &Arc::new(local_publisher_resolver()),
                    CascadingRelayContext {
                        route_registry: &NoopRelayRouteRegistry,
                        namespace_routes: &NamespaceRoutes::new(Arc::new(NoopRelayRouteRegistry)),
                        inter_relay_connection_manager: &inter_relay_connection_manager,
                    },
                    &MockPublishNamespaceHandler::new("ns/alice"),
                )
                .await;
            Ok(())
        }

        async fn error(
            &self,
            _code: RequestErrorCode,
            _reason_phrase: String,
        ) -> Result<(), moqt::TransportSendError> {
            Ok(())
        }
    }

    async fn context_with_published_track(sent: SentMessages) -> DownstreamPublishContext {
        let table = Arc::new(table_with_upstream(ProducerOrigin::Publish).0);
        downstream_publish_context(table, move || {
            sent.lock().unwrap().push("PUBLISH");
            Ok(true)
        })
        .await
    }

    async fn subscribe_namespace_until_publish_accepted(
        ctx: &mut DownstreamPublishContext,
        sent: SentMessages,
    ) {
        handle_subscribe_namespace(
            ctx,
            Arc::new(NoopRelayRouteRegistry),
            &MockSubscribeNamespaceHandler {
                sent,
                ..MockSubscribeNamespaceHandler::new("ns")
            },
        )
        .await;
        ctx.wait_registered(PUBLISH_REQUEST_ID).await;
    }

    #[tokio::test]
    async fn subscribe_namespace_ok_is_sent_before_existing_publishes() {
        // Arrange
        let sent = SentMessages::default();
        let mut ctx = context_with_published_track(sent.clone()).await;

        // Act
        subscribe_namespace_until_publish_accepted(&mut ctx, sent.clone()).await;

        // Assert
        assert_eq!(
            *sent.lock().unwrap(),
            vec!["SUBSCRIBE_NAMESPACE_OK", "PUBLISH"]
        );
    }

    #[tokio::test]
    async fn existing_publish_accepted_by_a_new_namespace_subscriber_is_a_downstream_subscription()
    {
        // Arrange
        let sent = SentMessages::default();
        let mut ctx = context_with_published_track(sent.clone()).await;

        // Act
        subscribe_namespace_until_publish_accepted(&mut ctx, sent).await;

        // Assert
        let registered = ctx
            .table
            .get_downstream_subscription(NAMESPACE_SUBSCRIBER_SESSION, PUBLISH_REQUEST_ID)
            .expect("PUBLISH_OK should register a downstream subscription");
        assert_eq!(registered.track_key, track_key());
    }

    #[tokio::test]
    async fn a_subscribe_namespace_overlapping_the_session_s_own_is_rejected() {
        // Arrange
        let sent = SentMessages::default();
        let mut ctx = context_with_published_track(sent.clone()).await;
        subscribe_namespace_until_publish_accepted(&mut ctx, sent.clone()).await;

        // Act
        handle_subscribe_namespace(
            &ctx,
            Arc::new(NoopRelayRouteRegistry),
            &MockSubscribeNamespaceHandler {
                sent: sent.clone(),
                ..MockSubscribeNamespaceHandler::new("ns/alice")
            },
        )
        .await;

        // Assert
        assert_eq!(
            *sent.lock().unwrap(),
            vec![
                "SUBSCRIBE_NAMESPACE_OK",
                "PUBLISH",
                "SUBSCRIBE_NAMESPACE_ERROR"
            ]
        );
    }

    /// Calls `handle` with an inter-relay connection manager that reaches the
    /// sessions of `ctx`'s repository.
    async fn handle_subscribe_namespace(
        ctx: &DownstreamPublishContext,
        route_registry: Arc<dyn RelayRouteRegistry>,
        handler: &dyn SubscribeNamespaceHandler,
    ) {
        let inter_relay_connection_manager =
            inter_relay_connection_manager(ctx.forwarder.repository.clone());
        handle_subscribe_namespace_with(
            ctx,
            route_registry,
            &inter_relay_connection_manager,
            handler,
        )
        .await;
    }

    async fn handle_subscribe_namespace_with(
        ctx: &DownstreamPublishContext,
        route_registry: Arc<dyn RelayRouteRegistry>,
        inter_relay_connection_manager: &InterRelayConnectionManager,
        handler: &dyn SubscribeNamespaceHandler,
    ) {
        SubscribeNameSpace
            .handle(
                NAMESPACE_SUBSCRIBER_SESSION,
                &ctx.downstream_publish(),
                CascadingRelayContext {
                    route_registry: route_registry.as_ref(),
                    namespace_routes: &NamespaceRoutes::new(route_registry.clone()),
                    inter_relay_connection_manager,
                },
                handler,
            )
            .await;
    }

    #[tokio::test]
    async fn a_namespace_withdrawn_while_existing_ones_are_announced_stays_withdrawn() {
        // Arrange: `ns/alice` and `ns/bob` are published; each PUBLISH_NAMESPACE is held
        const BOB_SESSION: SessionId = 41;
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        table.register_publish_namespace(
            PUBLISHER_SESSION,
            0,
            "ns/alice".to_string(),
            SessionPeer::Client,
        );
        table.register_publish_namespace(BOB_SESSION, 0, "ns/bob".to_string(), SessionPeer::Client);
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (session, subscriber) = recorded_session_holding_publish_namespace(gate.clone());
        let ctx = Arc::new(downstream_publish_context_with_session(
            SessionPeer::Client,
            table,
            session,
            subscriber,
        ));
        let subscribe_namespace = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                handle_subscribe_namespace(
                    &ctx,
                    Arc::new(NoopRelayRouteRegistry),
                    &MockSubscribeNamespaceHandler::new("ns"),
                )
                .await;
            }
        });
        wait_until(|| ctx.subscriber.publish_namespaces().len() == 1)
            .await
            .unwrap();
        let (withdrawn_session, withdrawn) = if ctx.subscriber.publish_namespaces()[0] == "ns/alice"
        {
            (BOB_SESSION, "ns/bob")
        } else {
            (PUBLISHER_SESSION, "ns/alice")
        };

        // Act: the other namespace is withdrawn while the first PUBLISH_NAMESPACE is held
        ctx.table
            .unregister_publish_namespace(withdrawn_session, None, withdrawn);
        let withdrawal = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                PublishNamespaceDone::notify_local_subscribers(
                    withdrawn_session,
                    true,
                    withdrawn,
                    &ctx.table,
                    &ctx.forwarder,
                )
                .await;
            }
        });
        gate.add_permits(2);
        subscribe_namespace.await.unwrap();
        withdrawal.await.unwrap();

        // Assert: every PUBLISH_NAMESPACE of the withdrawn namespace is matched by a PUBLISH_NAMESPACE_DONE
        let announced = ctx
            .subscriber
            .publish_namespaces()
            .iter()
            .filter(|ns| *ns == withdrawn)
            .count();
        let withdrawals = ctx
            .subscriber
            .publish_namespace_dones()
            .iter()
            .filter(|ns| *ns == withdrawn)
            .count();
        assert_eq!(announced, withdrawals);
    }

    const PUBLISHER_RELAY_SESSION: SessionId = 40;

    /// Adds the session this relay dialed to `relay-b`.
    async fn dial_publisher_relay(
        ctx: &DownstreamPublishContext,
        inter_relay_connection_manager: &InterRelayConnectionManager,
    ) -> RecordedControlMessages {
        let recorded =
            add_recorded_relay_session(&ctx.forwarder.repository, PUBLISHER_RELAY_SESSION).await;
        inter_relay_connection_manager.record_dialed("relay-b", PUBLISHER_RELAY_SESSION);
        recorded
    }

    #[tokio::test]
    async fn a_namespace_another_relay_publishes_is_subscribed_there_instead_of_announced() {
        // Arrange: the registry lists this relay's own `ns/alice` next to `ns/bob` on relay-b
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        table.register_publish_namespace(
            PUBLISHER_SESSION,
            0,
            "ns/alice".to_string(),
            SessionPeer::Client,
        );
        let ctx = downstream_publish_context(table, || Ok(true)).await;
        let manager = inter_relay_connection_manager(ctx.forwarder.repository.clone());
        let publisher_relay = dial_publisher_relay(&ctx, &manager).await;

        // Act
        handle_subscribe_namespace_with(
            &ctx,
            Arc::new(StubRouteRegistry::with_remote_namespaces(
                &["ns/alice", "ns/bob"],
                vec!["relay-b"],
            )),
            &manager,
            &MockSubscribeNamespaceHandler::new("ns"),
        )
        .await;

        // Assert: relay-b's NAMESPACE for ns/bob reaches the client later, as from any publisher
        assert_eq!(ctx.subscriber.publish_namespaces(), vec!["ns/alice"]);
        assert_eq!(
            publisher_relay.namespace_subscriptions(),
            vec!["subscribe ns/bob"]
        );
    }

    #[tokio::test]
    async fn a_namespace_is_subscribed_at_its_relay_before_the_namespaces_under_it() {
        // Arrange
        let ctx =
            downstream_publish_context(Arc::new(InMemoryLocalPubSubDirectory::new()), || Ok(true))
                .await;
        let manager = inter_relay_connection_manager(ctx.forwarder.repository.clone());
        let publisher_relay = dial_publisher_relay(&ctx, &manager).await;

        // Act: the registry lists the narrower namespace first
        handle_subscribe_namespace_with(
            &ctx,
            Arc::new(StubRouteRegistry::with_remote_namespaces(
                &["ns/bob/transcript", "ns/bob"],
                vec!["relay-b"],
            )),
            &manager,
            &MockSubscribeNamespaceHandler::new("ns"),
        )
        .await;

        // Assert: only ns/bob is subscribed; it covers ns/bob/transcript
        assert_eq!(
            publisher_relay.namespace_subscriptions(),
            vec!["subscribe ns/bob"]
        );
    }

    #[tokio::test]
    async fn a_namespace_already_subscribed_at_its_relay_is_not_subscribed_again() {
        // Arrange
        let ctx =
            downstream_publish_context(Arc::new(InMemoryLocalPubSubDirectory::new()), || Ok(true))
                .await;
        let manager = inter_relay_connection_manager(ctx.forwarder.repository.clone());
        let publisher_relay = dial_publisher_relay(&ctx, &manager).await;
        manager
            .namespace_subscriptions
            .insert(PUBLISHER_RELAY_SESSION, "ns/bob");

        // Act
        handle_subscribe_namespace_with(
            &ctx,
            Arc::new(StubRouteRegistry::with_remote_namespaces(
                &["ns/bob"],
                vec!["relay-b"],
            )),
            &manager,
            &MockSubscribeNamespaceHandler::new("ns"),
        )
        .await;

        // Assert
        assert!(publisher_relay.namespace_subscriptions().is_empty());
    }

    /// Request ID of the PUBLISH_NAMESPACE the publisher relay sent on the
    /// narrower subscription.
    const NARROWER_REQUEST_ID: u64 = 7;

    /// A client subscribing `ns` after this relay subscribed `narrower` at
    /// relay-b, which announced `ns/bob/transcript` on it; the route registry
    /// lists `listed` on relay-b.
    async fn subscribe_over_narrower_subscriptions(
        narrower: &[&str],
        listed: &[&str],
        refuse_replacement: bool,
    ) -> (
        DownstreamPublishContext,
        InterRelayConnectionManager,
        RecordedControlMessages,
    ) {
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        table.register_publish_namespace(
            PUBLISHER_RELAY_SESSION,
            NARROWER_REQUEST_ID,
            "ns/bob/transcript".to_string(),
            SessionPeer::Relay,
        );
        let ctx = downstream_publish_context(table, || Ok(true)).await;
        let manager = inter_relay_connection_manager(ctx.forwarder.repository.clone());
        let publisher_relay = dial_publisher_relay(&ctx, &manager).await;
        for track_namespace in narrower {
            manager
                .namespace_subscriptions
                .insert(PUBLISHER_RELAY_SESSION, track_namespace);
        }
        if refuse_replacement {
            publisher_relay.refuse_namespace_subscriptions();
        }
        handle_subscribe_namespace_with(
            &ctx,
            Arc::new(StubRouteRegistry::with_remote_namespaces(
                listed,
                vec!["relay-b"],
            )),
            &manager,
            &MockSubscribeNamespaceHandler::new("ns"),
        )
        .await;
        (ctx, manager, publisher_relay)
    }

    async fn announce_from_publisher_relay(
        ctx: &DownstreamPublishContext,
        manager: &InterRelayConnectionManager,
        track_namespace: &str,
        request_id: u64,
    ) {
        PublishNamespace
            .handle(
                PUBLISHER_RELAY_SESSION,
                &ctx.table,
                &ctx.forwarder,
                &ctx.cache_store,
                &Arc::new(local_publisher_resolver()),
                CascadingRelayContext {
                    route_registry: &NoopRelayRouteRegistry,
                    namespace_routes: &NamespaceRoutes::new(Arc::new(NoopRelayRouteRegistry)),
                    inter_relay_connection_manager: manager,
                },
                &MockPublishNamespaceHandler::new(track_namespace).with_request_id(request_id),
            )
            .await;
    }

    async fn withdraw_from_publisher_relay(
        ctx: &DownstreamPublishContext,
        manager: &InterRelayConnectionManager,
        track_namespace: &str,
        request_id: u64,
    ) {
        PublishNamespaceDone
            .handle(
                PUBLISHER_RELAY_SESSION,
                &ctx.table,
                &ctx.forwarder,
                CascadingRelayContext {
                    route_registry: &NoopRelayRouteRegistry,
                    namespace_routes: &NamespaceRoutes::new(Arc::new(NoopRelayRouteRegistry)),
                    inter_relay_connection_manager: manager,
                },
                &moqt::namespace::PublishNamespaceDoneHandler {
                    track_namespace: track_namespace.to_string(),
                    track_namespace_tuple: track_namespace.split('/').map(str::to_string).collect(),
                    request_id: Some(request_id),
                },
            )
            .await;
    }

    /// relay-b's PUBLISH_NAMESPACE_DONE for `ns/bob/transcript` on the
    /// narrower request, then with `reannounced` its PUBLISH_NAMESPACE on the
    /// wider subscription.
    async fn end_narrower_request(
        ctx: &DownstreamPublishContext,
        manager: &InterRelayConnectionManager,
        reannounced: bool,
    ) {
        withdraw_from_publisher_relay(ctx, manager, "ns/bob/transcript", NARROWER_REQUEST_ID).await;
        if reannounced {
            announce_from_publisher_relay(ctx, manager, "ns/bob/transcript", 0).await;
        }
    }

    #[tokio::test]
    async fn a_namespace_over_one_subscribed_at_its_relay_replaces_it_there() {
        // Arrange / Act: ns/bob/transcript was subscribed at relay-b for an earlier client
        let (ctx, manager, publisher_relay) = subscribe_over_narrower_subscriptions(
            &["ns/bob/transcript"],
            &["ns/bob", "ns/bob/transcript"],
            false,
        )
        .await;
        end_narrower_request(&ctx, &manager, true).await;

        // Assert: the client sees ns/bob/transcript announced once and never withdrawn
        assert_eq!(
            publisher_relay.namespace_subscriptions(),
            vec!["unsubscribe ns/bob/transcript", "subscribe ns/bob"]
        );
        assert_eq!(
            ctx.subscriber.publish_namespaces(),
            vec!["ns/bob/transcript"]
        );
        assert!(ctx.subscriber.publish_namespace_dones().is_empty());
        assert!(
            ctx.table
                .session_publishes_namespace("ns/bob/transcript", PUBLISHER_RELAY_SESSION)
        );
    }

    #[tokio::test]
    async fn every_subscription_under_the_new_namespace_is_replaced() {
        // Arrange / Act
        let (_ctx, _manager, publisher_relay) = subscribe_over_narrower_subscriptions(
            &["ns/bob/transcript", "ns/bob/screen", "ns/carol"],
            &["ns/bob"],
            false,
        )
        .await;

        // Assert: ns/carol lies outside ns/bob
        let mut sent = publisher_relay.namespace_subscriptions();
        let subscribe = sent.pop();
        sent.sort();
        assert_eq!(
            sent,
            ["unsubscribe ns/bob/screen", "unsubscribe ns/bob/transcript"]
        );
        assert_eq!(subscribe.as_deref(), Some("subscribe ns/bob"));
    }

    #[tokio::test]
    async fn a_namespace_of_a_replaced_subscription_nobody_publishes_is_withdrawn() {
        // Arrange / Act: the route registry no longer lists ns/bob/transcript
        let (ctx, manager, _publisher_relay) =
            subscribe_over_narrower_subscriptions(&["ns/bob/transcript"], &["ns/bob"], false).await;
        end_narrower_request(&ctx, &manager, false).await;

        // Assert: withdrawn once, by the reconciliation rather than the end of the narrower request
        assert_eq!(
            ctx.subscriber.publish_namespace_dones(),
            vec!["ns/bob/transcript"]
        );
    }

    #[tokio::test]
    async fn a_refused_replacement_withdraws_the_namespaces_of_the_replaced_subscription() {
        // Arrange / Act
        let (ctx, manager, publisher_relay) = subscribe_over_narrower_subscriptions(
            &["ns/bob/transcript"],
            &["ns/bob", "ns/bob/transcript"],
            true,
        )
        .await;

        // Assert
        assert_eq!(
            publisher_relay.namespace_subscriptions(),
            vec!["unsubscribe ns/bob/transcript", "subscribe ns/bob"]
        );
        assert_eq!(
            ctx.subscriber.publish_namespace_dones(),
            vec!["ns/bob/transcript"]
        );
        assert_eq!(
            manager
                .namespace_subscriptions
                .insert(PUBLISHER_RELAY_SESSION, "ns/bob"),
            Some(vec![])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_namespace_announced_while_its_subscription_is_replaced_is_not_withdrawn() {
        // Arrange: relay-b answers the wider SUBSCRIBE_NAMESPACE only when let through
        const MID_SWAP_REQUEST_ID: u64 = 9;
        let ctx = Arc::new(
            downstream_publish_context(Arc::new(InMemoryLocalPubSubDirectory::new()), || Ok(true))
                .await,
        );
        let manager = Arc::new(inter_relay_connection_manager(
            ctx.forwarder.repository.clone(),
        ));
        let publisher_relay = dial_publisher_relay(&ctx, &manager).await;
        manager
            .namespace_subscriptions
            .insert(PUBLISHER_RELAY_SESSION, "ns/bob/transcript");
        let gate = publisher_relay.hold_namespace_subscriptions();
        let subscribe_namespace = tokio::spawn({
            let (ctx, manager) = (ctx.clone(), manager.clone());
            async move {
                handle_subscribe_namespace_with(
                    &ctx,
                    Arc::new(StubRouteRegistry::with_remote_namespaces(
                        &["ns/bob", "ns/bob/transcript", "ns/bob/transcript/ja"],
                        vec!["relay-b"],
                    )),
                    &manager,
                    &MockSubscribeNamespaceHandler::new("ns"),
                )
                .await;
            }
        });
        wait_until(|| !publisher_relay.namespace_subscriptions().is_empty())
            .await
            .unwrap();

        // Act: relay-b announces ns/bob/transcript/ja on the narrower request just before it ends, then on the wider one
        announce_from_publisher_relay(&ctx, &manager, "ns/bob/transcript/ja", MID_SWAP_REQUEST_ID)
            .await;
        withdraw_from_publisher_relay(&ctx, &manager, "ns/bob/transcript/ja", MID_SWAP_REQUEST_ID)
            .await;
        gate.add_permits(1);
        subscribe_namespace.await.unwrap();
        announce_from_publisher_relay(&ctx, &manager, "ns/bob/transcript/ja", 0).await;

        // Assert
        assert_eq!(
            ctx.subscriber.publish_namespaces(),
            vec!["ns/bob/transcript/ja"]
        );
        assert!(ctx.subscriber.publish_namespace_dones().is_empty());
    }

    #[tokio::test]
    async fn a_namespace_announced_mid_replacement_but_heard_late_is_not_withdrawn() {
        // Arrange: the narrower request's end withdraws ns/bob/transcript/ja, which relay-b announced on it before the end reached it
        const MID_SWAP_REQUEST_ID: u64 = 9;
        let ctx =
            downstream_publish_context(Arc::new(InMemoryLocalPubSubDirectory::new()), || Ok(true))
                .await;
        let manager = inter_relay_connection_manager(ctx.forwarder.repository.clone());
        let publisher_relay = dial_publisher_relay(&ctx, &manager).await;
        manager
            .namespace_subscriptions
            .insert(PUBLISHER_RELAY_SESSION, "ns/bob/transcript");
        publisher_relay.end_on_namespace_unsubscribe(&[MID_SWAP_REQUEST_ID]);

        // Act: this relay hears of it only after the wider subscription was answered
        handle_subscribe_namespace_with(
            &ctx,
            Arc::new(StubRouteRegistry::with_remote_namespaces(
                &["ns/bob", "ns/bob/transcript", "ns/bob/transcript/ja"],
                vec!["relay-b"],
            )),
            &manager,
            &MockSubscribeNamespaceHandler::new("ns"),
        )
        .await;
        announce_from_publisher_relay(&ctx, &manager, "ns/bob/transcript/ja", MID_SWAP_REQUEST_ID)
            .await;
        withdraw_from_publisher_relay(&ctx, &manager, "ns/bob/transcript/ja", MID_SWAP_REQUEST_ID)
            .await;
        announce_from_publisher_relay(&ctx, &manager, "ns/bob/transcript/ja", 0).await;
        let dones_while_published = ctx.subscriber.publish_namespace_dones();
        withdraw_from_publisher_relay(&ctx, &manager, "ns/bob/transcript/ja", 0).await;

        // Assert: announced once by the wider subscription, and withdrawn with it
        assert_eq!(
            publisher_relay.namespace_subscriptions(),
            vec!["unsubscribe ns/bob/transcript", "subscribe ns/bob"]
        );
        assert_eq!(
            ctx.subscriber.publish_namespaces(),
            vec!["ns/bob/transcript/ja"]
        );
        assert!(dones_while_published.is_empty());
        assert_eq!(
            ctx.subscriber.publish_namespace_dones(),
            vec!["ns/bob/transcript/ja"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_namespace_subscribed_at_a_relay_while_a_wider_one_replaces_it_never_overlaps_it() {
        // Arrange: relay-b lets each SUBSCRIBE_NAMESPACE through only when told
        let ctx = Arc::new(
            downstream_publish_context(Arc::new(InMemoryLocalPubSubDirectory::new()), || Ok(true))
                .await,
        );
        let manager = Arc::new(inter_relay_connection_manager(
            ctx.forwarder.repository.clone(),
        ));
        let publisher_relay = dial_publisher_relay(&ctx, &manager).await;
        let gate = publisher_relay.hold_namespace_subscriptions();
        let subscribe = |track_namespace: &'static str| {
            let (ctx, manager) = (ctx.clone(), manager.clone());
            tokio::spawn(async move {
                let route_registry: Arc<dyn RelayRouteRegistry> = Arc::new(
                    StubRouteRegistry::with_remote_namespaces(&[], vec!["relay-b"]),
                );
                subscribe_at_publisher_relays(
                    track_namespace,
                    &ctx.table,
                    &ctx.forwarder,
                    CascadingRelayContext {
                        route_registry: route_registry.as_ref(),
                        namespace_routes: &NamespaceRoutes::new(route_registry.clone()),
                        inter_relay_connection_manager: &manager,
                    },
                )
                .await;
            })
        };
        let narrower = subscribe("ns/bob/transcript");
        tokio::time::sleep(Duration::from_millis(1)).await;

        // Act: the wider namespace is subscribed while the narrower SUBSCRIBE_NAMESPACE is not sent yet
        let wider = subscribe("ns/bob");
        tokio::time::sleep(Duration::from_millis(1)).await;
        gate.add_permits(2);
        narrower.await.unwrap();
        wider.await.unwrap();

        // Assert: relay-b never gets a SUBSCRIBE_NAMESPACE overlapping one it holds
        assert_eq!(
            publisher_relay.namespace_subscriptions(),
            vec![
                "subscribe ns/bob/transcript",
                "unsubscribe ns/bob/transcript",
                "subscribe ns/bob"
            ]
        );
    }

    #[tokio::test]
    async fn a_relay_subscriber_is_told_of_namespaces_clients_publish_here_only() {
        // Arrange: ns/bob came from another relay; the route registry must not be read
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        table.register_publish_namespace(
            PUBLISHER_SESSION,
            0,
            "ns/alice".to_string(),
            SessionPeer::Client,
        );
        table.register_publish_namespace(
            PUBLISHER_RELAY_SESSION,
            0,
            "ns/bob".to_string(),
            SessionPeer::Relay,
        );
        let ctx = downstream_publish_context_for(SessionPeer::Relay, table, || Ok(true)).await;

        // Act
        handle_subscribe_namespace(
            &ctx,
            Arc::new(StubRouteRegistry::new(PublisherLookup::MustNotBeCalled)),
            &MockSubscribeNamespaceHandler::new("ns"),
        )
        .await;

        // Assert
        assert_eq!(ctx.subscriber.publish_namespaces(), vec!["ns/alice"]);
    }

    #[tokio::test]
    async fn a_namespace_published_while_subscribe_namespace_is_answered_is_announced_once() {
        // Arrange
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        let handler = AnnouncingWhileAnswered {
            ctx: downstream_publish_context(table, || Ok(true)).await,
        };
        let ctx = &handler.ctx;

        // Act
        handle_subscribe_namespace(ctx, Arc::new(NoopRelayRouteRegistry), &handler).await;

        // Assert
        assert_eq!(ctx.subscriber.publish_namespaces(), vec!["ns/alice"]);
    }

    /// How long a PUBLISH that should not come is waited for. The tests that
    /// wait run on paused time, which advances only once every task is
    /// idle, so a PUBLISH on its way is sent before the wait ends.
    const NO_PUBLISH_TIMEOUT: Duration = Duration::from_millis(200);

    async fn subscribe_namespace(
        ctx: &DownstreamPublishContext,
        handler: &MockSubscribeNamespaceHandler,
    ) {
        handle_subscribe_namespace(ctx, Arc::new(NoopRelayRouteRegistry), handler).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_namespaces_subscription_is_sent_no_publish() {
        // Arrange
        let ctx = context_with_published_track(SentMessages::default()).await;
        let handler = MockSubscribeNamespaceHandler {
            interest: NamespaceInterest::Namespaces,
            ..MockSubscribeNamespaceHandler::new("ns")
        };

        // Act
        subscribe_namespace(&ctx, &handler).await;
        tokio::time::sleep(NO_PUBLISH_TIMEOUT).await;

        // Assert: draft-18 §6.1 sends PUBLISH for SUBSCRIBE_TRACKS only
        assert!(ctx.subscriber.publishes().is_empty());
    }

    #[tokio::test]
    async fn a_tracks_subscription_is_sent_the_publish_with_its_forward_state() {
        // Arrange
        let ctx = context_with_published_track(SentMessages::default()).await;
        let handler = MockSubscribeNamespaceHandler {
            interest: NamespaceInterest::Tracks,
            forward: false,
            ..MockSubscribeNamespaceHandler::new("ns")
        };

        // Act
        subscribe_namespace(&ctx, &handler).await;
        ctx.wait_registered(PUBLISH_REQUEST_ID).await;

        // Assert: draft-18 §10.19
        let publishes = ctx.subscriber.publishes();
        assert_eq!(publishes.len(), 1);
        assert!(!publishes[0].forward);
    }

    #[tokio::test(start_paused = true)]
    async fn a_tracks_subscription_is_not_sent_a_track_its_session_publishes() {
        // Arrange
        let ctx = context_with_published_track(SentMessages::default()).await;
        ctx.table.register_upstream_subscription(
            track_key(),
            NAMESPACE_SUBSCRIBER_SESSION,
            producer(ProducerOrigin::Publish),
        );
        let handler = MockSubscribeNamespaceHandler {
            interest: NamespaceInterest::Tracks,
            ..MockSubscribeNamespaceHandler::new("ns")
        };

        // Act
        subscribe_namespace(&ctx, &handler).await;
        tokio::time::sleep(NO_PUBLISH_TIMEOUT).await;

        // Assert: draft-18 §6.1 leaves out the tracks published by the subscriber
        assert!(ctx.subscriber.publishes().is_empty());
    }

    #[tokio::test]
    async fn a_draft14_namespace_subscription_is_echoed_a_track_its_session_publishes() {
        // Arrange
        let ctx = context_with_published_track(SentMessages::default()).await;
        ctx.table.register_upstream_subscription(
            track_key(),
            NAMESPACE_SUBSCRIBER_SESSION,
            producer(ProducerOrigin::Publish),
        );
        let handler = MockSubscribeNamespaceHandler::new("ns");

        // Act
        subscribe_namespace(&ctx, &handler).await;
        ctx.wait_registered(PUBLISH_REQUEST_ID).await;

        // Assert: draft-14 §6.1 echoes back the tracks published to the relay
        assert_eq!(ctx.subscriber.publishes().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_tracks_subscription_is_sent_only_tracks_that_arrived_by_publish() {
        // Arrange: the track is known from an upstream SUBSCRIBE to a PUBLISH_NAMESPACE publisher
        let table = Arc::new(table_with_upstream(ProducerOrigin::Subscribe).0);
        table.register_publish_namespace(
            PUBLISHER_SESSION,
            0,
            "ns".to_string(),
            SessionPeer::Client,
        );
        let ctx = downstream_publish_context(table, || Ok(true)).await;
        let handler = MockSubscribeNamespaceHandler {
            interest: NamespaceInterest::Tracks,
            ..MockSubscribeNamespaceHandler::new("ns")
        };

        // Act
        subscribe_namespace(&ctx, &handler).await;
        tokio::time::sleep(NO_PUBLISH_TIMEOUT).await;

        // Assert: a relay sends PUBLISH for the tracks published to it
        assert!(ctx.subscriber.publishes().is_empty());
    }

    async fn context_holding_namespace_subscription(prefix: &str) -> DownstreamPublishContext {
        let ctx = context_with_published_track(SentMessages::default()).await;
        ctx.table.register_subscribe_namespace(
            NAMESPACE_SUBSCRIBER_SESSION,
            prefix.to_string(),
            namespaces_and_tracks(SessionPeer::Client),
        );
        ctx
    }

    #[tokio::test(start_paused = true)]
    async fn a_wider_namespace_subscription_after_a_narrower_one_is_refused_with_prefix_overlap() {
        // Arrange
        let ctx = context_holding_namespace_subscription("ns/track").await;
        let handler = MockSubscribeNamespaceHandler::new("ns");

        // Act
        subscribe_namespace(&ctx, &handler).await;
        tokio::time::sleep(NO_PUBLISH_TIMEOUT).await;

        // Assert: draft-14 §9.28 / draft-18 §10.18
        assert_eq!(*handler.sent.lock().unwrap(), ["SUBSCRIBE_NAMESPACE_ERROR"]);
        assert_eq!(
            *handler.error_codes.lock().unwrap(),
            [RequestErrorCode::NamespacePrefixOverlap]
        );
        assert!(ctx.table.subscriber_namespaces.get("ns").is_none());
        assert!(ctx.subscriber.publishes().is_empty());
    }

    #[tokio::test]
    async fn a_narrower_namespace_subscription_after_a_wider_one_is_refused_with_prefix_overlap() {
        // Arrange
        let ctx = context_holding_namespace_subscription("ns").await;
        let handler = MockSubscribeNamespaceHandler::new("ns/track");

        // Act
        subscribe_namespace(&ctx, &handler).await;

        // Assert: draft-14 §9.28 / draft-18 §10.18
        assert_eq!(*handler.sent.lock().unwrap(), ["SUBSCRIBE_NAMESPACE_ERROR"]);
        assert_eq!(
            *handler.error_codes.lock().unwrap(),
            [RequestErrorCode::NamespacePrefixOverlap]
        );
        assert!(ctx.table.subscriber_namespaces.get("ns/track").is_none());
    }

    async fn update_namespace_subscription(
        ctx: &DownstreamPublishContext,
        handler: &MockSubscribeNamespaceUpdateHandler,
    ) {
        update_namespace_subscription_with(
            ctx,
            handler,
            &NamespaceRoutes::new(Arc::new(NoopRelayRouteRegistry)),
        )
        .await;
    }

    async fn update_namespace_subscription_with(
        ctx: &DownstreamPublishContext,
        handler: &MockSubscribeNamespaceUpdateHandler,
        namespace_routes: &NamespaceRoutes,
    ) {
        let inter_relay_connection_manager = InterRelayConnectionManager::new(
            Arc::new(tokio::sync::Mutex::new(detached_session_repository())),
            unused_inter_relay_client_config(),
        );
        SubscribeNameSpace
            .handle_update(
                NAMESPACE_SUBSCRIBER_SESSION,
                &ctx.downstream_publish(),
                CascadingRelayContext {
                    route_registry: &NoopRelayRouteRegistry,
                    namespace_routes,
                    inter_relay_connection_manager: &inter_relay_connection_manager,
                },
                handler,
            )
            .await;
    }

    /// Moves the session's subscription from `ns/old` to `ns/new`. `ns/old`
    /// starts with the route the session's SUBSCRIBE_NAMESPACE registered.
    async fn routes_after_a_prefix_update(
        ctx: &DownstreamPublishContext,
    ) -> Arc<InMemoryRouteRegistry> {
        let route_registry = Arc::new(InMemoryRouteRegistry::default());
        let namespace_routes = NamespaceRoutes::new(route_registry.clone());
        ctx.table.register_subscribe_namespace(
            NAMESPACE_SUBSCRIBER_SESSION,
            "ns/old".to_string(),
            client_subscription(NamespaceInterest::Namespaces),
        );
        namespace_routes
            .reconcile_subscriber("ns/old", &ctx.table)
            .await
            .unwrap();
        let handler = MockSubscribeNamespaceUpdateHandler::new(
            "ns/old",
            "ns/new",
            NamespaceInterest::Namespaces,
        );
        update_namespace_subscription_with(ctx, &handler, &namespace_routes).await;
        route_registry
    }

    #[tokio::test]
    async fn a_namespace_prefix_update_withdraws_the_route_of_the_prefix_it_leaves() {
        // Arrange
        let ctx = context_with_published_track(SentMessages::default()).await;

        // Act
        let route_registry = routes_after_a_prefix_update(&ctx).await;

        // Assert
        assert_eq!(
            route_registry.routes().namespace_subscribers,
            BTreeSet::from(["ns/new".to_string()])
        );
    }

    #[tokio::test]
    async fn a_namespace_prefix_update_keeps_the_route_of_a_prefix_another_client_subscribes_to() {
        // Arrange
        const OTHER_SUBSCRIBER_SESSION: SessionId = 9;
        let ctx = context_with_published_track(SentMessages::default()).await;
        ctx.table.register_subscribe_namespace(
            OTHER_SUBSCRIBER_SESSION,
            "ns/old".to_string(),
            client_subscription(NamespaceInterest::Namespaces),
        );

        // Act
        let route_registry = routes_after_a_prefix_update(&ctx).await;

        // Assert
        assert_eq!(
            route_registry.routes().namespace_subscribers,
            BTreeSet::from(["ns/new".to_string(), "ns/old".to_string()])
        );
    }

    #[tokio::test]
    async fn a_namespace_prefix_update_overlapping_another_subscription_is_refused() {
        // Arrange
        let ctx = context_with_published_track(SentMessages::default()).await;
        for prefix in ["ns", "other"] {
            ctx.table.register_subscribe_namespace(
                NAMESPACE_SUBSCRIBER_SESSION,
                prefix.to_string(),
                client_subscription(NamespaceInterest::Namespaces),
            );
        }
        let handler = MockSubscribeNamespaceUpdateHandler::new(
            "other",
            "ns/room",
            NamespaceInterest::Namespaces,
        );

        // Act
        update_namespace_subscription(&ctx, &handler).await;

        // Assert: draft-18 §10.2.14 PREFIX_OVERLAP; the subscription stays where it was
        assert_eq!(
            handler.answers(),
            [Some(RequestErrorCode::NamespacePrefixOverlap)]
        );
        assert!(
            ctx.table
                .namespace_subscription(
                    NAMESPACE_SUBSCRIBER_SESSION,
                    "other",
                    NamespaceInterest::Namespaces
                )
                .is_some()
        );
        assert!(ctx.table.subscriber_namespaces.get("ns/room").is_none());
    }

    #[tokio::test]
    async fn a_namespace_prefix_update_moves_the_subscription_and_offers_what_now_matches() {
        // Arrange: the old prefix overlaps only the subscription being moved
        let ctx = context_with_published_track(SentMessages::default()).await;
        ctx.table.register_subscribe_namespace(
            NAMESPACE_SUBSCRIBER_SESSION,
            "ns/old".to_string(),
            client_subscription(NamespaceInterest::Tracks),
        );
        let handler =
            MockSubscribeNamespaceUpdateHandler::new("ns/old", "ns", NamespaceInterest::Tracks);

        // Act
        update_namespace_subscription(&ctx, &handler).await;
        ctx.wait_registered(PUBLISH_REQUEST_ID).await;

        // Assert: draft-18 §10.9.2
        assert_eq!(handler.answers(), [None]);
        assert!(ctx.table.subscriber_namespaces.get("ns/old").is_none());
        assert_eq!(
            ctx.table.namespace_subscription(
                NAMESPACE_SUBSCRIBER_SESSION,
                "ns",
                NamespaceInterest::Tracks
            ),
            Some(client_subscription(NamespaceInterest::Tracks))
        );
        assert_eq!(ctx.subscriber.publishes().len(), 1);
    }

    #[tokio::test]
    async fn a_namespace_prefix_update_to_the_same_prefix_keeps_the_subscription() {
        // Arrange
        let ctx = context_with_published_track(SentMessages::default()).await;
        ctx.table.register_subscribe_namespace(
            NAMESPACE_SUBSCRIBER_SESSION,
            "ns".to_string(),
            client_subscription(NamespaceInterest::Namespaces),
        );
        let handler =
            MockSubscribeNamespaceUpdateHandler::new("ns", "ns", NamespaceInterest::Namespaces);

        // Act
        update_namespace_subscription(&ctx, &handler).await;

        // Assert
        assert_eq!(handler.answers(), [None]);
        assert_eq!(
            ctx.table.namespace_subscription(
                NAMESPACE_SUBSCRIBER_SESSION,
                "ns",
                NamespaceInterest::Namespaces
            ),
            Some(client_subscription(NamespaceInterest::Namespaces))
        );
    }

    /// A session that refuses every PUBLISH, so no subscription records that
    /// it was offered a track, holding `interest` on "room", under which
    /// "room/alice" publishes the track "video" and its namespace.
    async fn context_subscribed_to_room(interest: NamespaceInterest) -> DownstreamPublishContext {
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        let track_key = TrackKey::new("room/alice", "video");
        table.register_upstream_subscription(
            track_key,
            PUBLISHER_SESSION,
            producer_with(active_upstream(ProducerOrigin::Publish)),
        );
        table.register_publish_namespace(
            PUBLISHER_SESSION,
            0,
            "room/alice".to_string(),
            SessionPeer::Client,
        );
        let ctx = downstream_publish_context(table, || anyhow::bail!("PUBLISH refused")).await;
        let handler = MockSubscribeNamespaceHandler {
            interest,
            ..MockSubscribeNamespaceHandler::new("room")
        };
        subscribe_namespace(&ctx, &handler).await;
        tokio::time::sleep(NO_PUBLISH_TIMEOUT).await;
        ctx
    }

    #[tokio::test(start_paused = true)]
    async fn a_narrowed_prefix_does_not_publish_again_a_track_the_old_prefix_covered() {
        // Arrange
        let ctx = context_subscribed_to_room(NamespaceInterest::Tracks).await;
        let handler = MockSubscribeNamespaceUpdateHandler::new(
            "room",
            "room/alice",
            NamespaceInterest::Tracks,
        );

        // Act
        update_namespace_subscription(&ctx, &handler).await;
        tokio::time::sleep(NO_PUBLISH_TIMEOUT).await;

        // Assert: draft-18 §10.9.2, updating a SUBSCRIBE_TRACKS prefix has no effect on existing subscriptions
        assert_eq!(handler.answers(), [None]);
        assert_eq!(ctx.subscriber.publishes().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_narrowed_prefix_does_not_announce_again_a_namespace_the_old_prefix_covered() {
        // Arrange
        let ctx = context_subscribed_to_room(NamespaceInterest::Namespaces).await;
        let handler = MockSubscribeNamespaceUpdateHandler::new(
            "room",
            "room/alice",
            NamespaceInterest::Namespaces,
        );

        // Act
        update_namespace_subscription(&ctx, &handler).await;

        // Assert: draft-18 §10.9.2, the subscriber already heard of the namespace
        assert_eq!(handler.answers(), [None]);
        assert_eq!(ctx.subscriber.publish_namespaces(), ["room/alice"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_namespace_is_announced_again_after_the_prefix_moved_away_and_back() {
        // Arrange
        let ctx = context_subscribed_to_room(NamespaceInterest::Namespaces).await;
        update_namespace_subscription(
            &ctx,
            &MockSubscribeNamespaceUpdateHandler::new(
                "room",
                "lobby",
                NamespaceInterest::Namespaces,
            ),
        )
        .await;

        // Act
        update_namespace_subscription(
            &ctx,
            &MockSubscribeNamespaceUpdateHandler::new(
                "lobby",
                "room",
                NamespaceInterest::Namespaces,
            ),
        )
        .await;

        // Assert: draft-18 §10.9.2, the namespaces the old prefix covered and the new one leaves out are forgotten
        assert_eq!(
            ctx.subscriber.publish_namespaces(),
            ["room/alice", "room/alice"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_namespace_the_narrowed_prefix_still_covers_is_withdrawn_when_its_publisher_leaves() {
        // Arrange
        let ctx = context_subscribed_to_room(NamespaceInterest::Namespaces).await;
        update_namespace_subscription(
            &ctx,
            &MockSubscribeNamespaceUpdateHandler::new(
                "room",
                "room/alice",
                NamespaceInterest::Namespaces,
            ),
        )
        .await;
        ctx.table
            .unregister_publish_namespace(PUBLISHER_SESSION, None, "room/alice");

        // Act
        PublishNamespaceDone::notify_local_subscribers(
            PUBLISHER_SESSION,
            true,
            "room/alice",
            &ctx.table,
            &ctx.forwarder,
        )
        .await;

        // Assert
        assert_eq!(ctx.subscriber.publish_namespace_dones(), ["room/alice"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_namespace_prefix_update_is_not_applied() {
        // Arrange: moqt answered TIMEOUT before the relay accepted the update
        let ctx = context_with_published_track(SentMessages::default()).await;
        ctx.table.register_subscribe_namespace(
            NAMESPACE_SUBSCRIBER_SESSION,
            "ns/old".to_string(),
            client_subscription(NamespaceInterest::Tracks),
        );
        let handler = MockSubscribeNamespaceUpdateHandler {
            ok_answer: PrefixUpdateAnswer::Failed,
            ..MockSubscribeNamespaceUpdateHandler::new("ns/old", "ns", NamespaceInterest::Tracks)
        };

        // Act
        update_namespace_subscription(&ctx, &handler).await;
        tokio::time::sleep(NO_PUBLISH_TIMEOUT).await;

        // Assert: draft-18 §10.9.1, the failed update ended the subscription; UNSUBSCRIBE_NAMESPACE releases the old prefix
        assert!(ctx.table.subscriber_namespaces.get("ns").is_none());
        assert!(
            ctx.table
                .namespace_subscription(
                    NAMESPACE_SUBSCRIBER_SESSION,
                    "ns/old",
                    NamespaceInterest::Tracks
                )
                .is_some()
        );
        assert!(ctx.subscriber.publishes().is_empty());
    }

    #[tokio::test]
    async fn a_namespace_prefix_update_may_share_the_prefix_of_the_other_kind() {
        // Arrange
        let ctx = context_with_published_track(SentMessages::default()).await;
        ctx.table.register_subscribe_namespace(
            NAMESPACE_SUBSCRIBER_SESSION,
            "ns".to_string(),
            client_subscription(NamespaceInterest::Namespaces),
        );
        ctx.table.register_subscribe_namespace(
            NAMESPACE_SUBSCRIBER_SESSION,
            "other".to_string(),
            client_subscription(NamespaceInterest::Tracks),
        );
        let handler =
            MockSubscribeNamespaceUpdateHandler::new("other", "ns", NamespaceInterest::Tracks);

        // Act
        update_namespace_subscription(&ctx, &handler).await;

        // Assert: draft-18 §10.9.2 applies the overlap rule per type
        assert_eq!(handler.answers(), [None]);
    }
}

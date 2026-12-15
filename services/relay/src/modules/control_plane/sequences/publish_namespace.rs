use moqt::RequestErrorCode;

use crate::modules::domain::track_key::TrackNamespace;
use crate::modules::{
    cascading::namespace_routes::ReconciledRoute,
    control_plane::{
        relay_context::RelayContext,
        sequences::{
            publish_namespace_done::PublishNamespaceDone,
            subscribe::pending_producer_task::subscribe_publishers,
        },
        upstream_publisher_resolver::{ResolvedPublisher, UpstreamPublisher},
    },
    domain::{publisher_match::PublisherMatch, session_id::SessionId, session_peer::SessionPeer},
    namespace_registry::announcement::AnnouncementKind,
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
        let track_namespace = handler.track_namespace();
        tracing::info!(
            session_id = %session_id,
            request_id = handler.request_id(),
            track_namespace = %track_namespace,
            "PUBLISH_NAMESPACE received"
        );

        let peer = super::session_peer(session_id, &ctx.forwarder).await;
        let is_origin = peer == SessionPeer::Client;
        if !ctx
            .namespaces
            .state()
            .publish(session_id, peer, handler.request_id(), track_namespace)
        {
            tracing::debug!(session_id, request_id = handler.request_id(), %track_namespace, "namespace of a replaced namespace subscription ignored");
            return;
        }
        ctx.directory.note_publisher_appeared(track_namespace, None);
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

        self.notify_to_subscribers(ctx, track_namespace, peer).await;

        if is_origin {
            Self::join_tracks_wanting_publishers(
                session_id,
                track_namespace,
                SessionPeer::Client,
                Some(session_id),
                vec![UpstreamPublisher::Session(session_id)],
                ctx,
            );
            super::announce_to_subscriber_relays(ctx, track_namespace, AnnouncementKind::ToRelay)
                .await;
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
        track_namespace: &TrackNamespace,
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
        track_namespace: &TrackNamespace,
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
            let match_kind = if entry.track_key.track_namespace == *track_namespace {
                PublisherMatch::Exact
            } else {
                PublisherMatch::Prefix
            };
            let publishers = publishers
                .iter()
                .cloned()
                .map(|publisher| ResolvedPublisher::new(publisher, match_kind))
                .collect();
            subscribe_publishers(ctx, &entry, announcing_session_id, publishers, None);
        }
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.sequence.publish_namespace.notify_to_subscribers",
        skip_all,
        fields(track_namespace = %track_namespace)
    )]
    async fn notify_to_subscribers(
        &self,
        ctx: &RelayContext,
        track_namespace: &TrackNamespace,
        publisher_peer: SessionPeer,
    ) {
        let announcements = ctx
            .namespaces
            .state()
            .announcements_of(track_namespace, publisher_peer);
        for announcement in announcements {
            ctx.namespaces
                .deliver(&ctx.forwarder.repository, announcement)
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
        let track_namespace = handler.track_namespace();
        let err = match ctx
            .namespace_routes
            .reconcile_publisher(track_namespace, &ctx.namespaces)
            .await
        {
            Ok(reconciled) => return Some(reconciled),
            Err(err) => err,
        };
        tracing::warn!(error = ?err, track_namespace = %track_namespace, "failed to register namespace route");
        ctx.namespaces
            .state()
            .unpublish(session_id, Some(handler.request_id()), track_namespace);
        PublishNamespaceDone::notify_local_subscribers(ctx, session_id, true, track_namespace)
            .await;
        if let Err(err) = ctx
            .namespace_routes
            .reconcile_publisher(track_namespace, &ctx.namespaces)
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
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use bytes::Bytes;
    use moqt::{
        SessionEvent, TrackName, TrackNamespace,
        namespace::NamespaceInterest,
        publish::{OriginalPublisher, Retention},
        subscribe::SubscribeOption,
    };

    use super::*;
    use crate::modules::test_support::directory_fixtures::delivery_control;
    use crate::modules::test_support::directory_fixtures::downstream_subscription;
    use crate::modules::test_support::ns;
    use crate::modules::{
        auth::{
            test_support::{
                app_token, connect_client, connect_draft14_client, connect_draft18_client,
                spawn_relay_offering, spawn_relay_with_verifier,
            },
            verified_token::VerifiedToken,
        },
        cascading::route_registry::NoopRelayRouteRegistry,
        directory::{InMemoryLocalPubSubDirectory, track::SubscriptionInitiator},
        domain::track_key::TrackKey,
        test_support::{
            directory_fixtures::{PUBLISHER_SESSION, register_downstream, table_with_upstream},
            mock_session::{
                MockPublishNamespaceHandler, RecordedControlMessages,
                recorded_session_answering_subscribe, session_repository_with_session, wait_until,
            },
            relay_clients::{next_event, subscribe_namespace},
            within,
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
                .track_state(&TrackKey::new(ns("ns"), "track"))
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
        within(
            publisher
                .publisher()
                .publish_namespace(TrackNamespace::from(namespace)),
        )
        .await
        .unwrap();

        // Assert
        let SessionEvent::PublishNamespace(announced) = next_event(&watcher).await else {
            panic!("expected the namespace to be forwarded");
        };
        assert_eq!(announced.track_namespace, TrackNamespace::from(namespace));
    }

    #[tokio::test]
    async fn a_namespace_and_a_track_name_outside_utf8_are_routed_by_their_bytes() {
        // Arrange: a draft-14 publisher serves the track to a draft-18 subscriber
        let relay = spawn_relay_offering(
            app_token(Some(""), Some("")),
            Arc::new(NoopRelayRouteRegistry),
            &[moqt::Version::Draft14, moqt::Version::Draft18],
        );
        let publisher = connect_draft14_client(&relay).await;
        let subscriber = connect_draft18_client(&relay).await;
        let namespace = TrackNamespace::from_fields([&b"APP"[..], b"\xff", b"\xc3\x28"]);
        let one_byte_apart = TrackNamespace::from_fields([&b"APP"[..], b"\xfe", b"\xc3\x28"]);
        let track_name = TrackName::from(&b"\x80"[..]);
        let origin = OriginalPublisher::default();
        origin
            .ensure_track(&namespace, &track_name, 0, Retention::NewestOnly)
            .await
            .unwrap();
        origin
            .write_group(&namespace, &track_name, Bytes::from_static(b"object"))
            .await
            .unwrap();
        within(subscriber.subscriber().subscribe_namespace(
            TrackNamespace::from_fields([&b"APP"[..], b"\xff"]),
            NamespaceInterest::Namespaces,
        ))
        .await
        .unwrap();

        // Act
        within(publisher.publisher().publish_namespace(one_byte_apart))
            .await
            .unwrap();
        within(publisher.publisher().publish_namespace(namespace.clone()))
            .await
            .unwrap();
        let serving = tokio::spawn(async move {
            while let Ok(event) = publisher.receive_event().await {
                origin.handle(event).await;
            }
        });
        let subscribed = within(subscriber.subscriber().subscribe_current_group(
            namespace.clone(),
            track_name,
            SubscribeOption::default(),
        ))
        .await;

        // Assert: only the namespace under the prefix is forwarded, and its track is served
        let SessionEvent::PublishNamespace(announced) = next_event(&subscriber).await else {
            panic!("expected the namespace under the prefix to be forwarded");
        };
        assert_eq!(announced.track_namespace, namespace);
        let (_subscription, mut reader) = subscribed.unwrap();
        let object = within(reader.next_object()).await.unwrap().unwrap();
        assert_eq!(&object.payload[..], b"object");
        serving.abort();
    }
}

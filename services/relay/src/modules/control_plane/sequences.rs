use crate::modules::domain::track_key::TrackNamespace;
pub(crate) mod downstream_publish;
pub(crate) mod drain_release;
pub(crate) mod fetch;
pub(crate) mod go_away;
pub(crate) mod malformed_track;
pub(crate) mod new_group_request;
pub(crate) mod publish;
pub(crate) mod publish_namespace;
pub(crate) mod publish_namespace_cancel;
pub(crate) mod publish_namespace_done;
pub(crate) mod subscribe;
pub(crate) mod subscribe_namespace;
pub(crate) mod subscribe_update;
pub(crate) mod track_status;
pub(crate) mod unsubscribe;
pub(crate) mod unsubscribe_namespace;
pub(crate) mod upstream_forward;
pub(crate) mod upstream_publish_done;

use crate::modules::{
    cascading::{
        inter_relay_connection_manager::InterRelayConnectionManager,
        namespace_routes::NamespaceRoutes, route_registry::RelayInfo,
    },
    control_plane::{
        control_message_forwarder::ControlMessageForwarder, relay_context::RelayContext,
    },
    data_plane::{
        cache::{cached_object::CacheStamp, store::TrackCacheStore},
        egress::{
            egress_task::{EgressStart, EgressTask},
            fetch_delivery::{EgressFetchRequest, FetchDeliveryTask},
        },
        ingress::ingest_task::{IngestStart, IngestTask},
    },
    directory::{
        InMemoryLocalPubSubDirectory, TrackReservation,
        track::{
            Producer, ReleasedUpstreamSubscription, RemovedDownstreamSubscription,
            SubscriptionInitiator,
        },
    },
    domain::{
        request_key::{DownstreamRequestKey, UpstreamRequestKey},
        runner_signals::DownstreamRunnerSignals,
        session_id::SessionId,
        session_peer::SessionPeer,
        track_key::TrackKey,
    },
    namespace_registry::announcement::{Announcement, AnnouncementKind},
    session::{
        running_fetches::RunningFetch,
        session_closed::session_left,
        subscription::{DownstreamSubscription, UpstreamSubscription},
    },
};
use tokio::sync::oneshot;
use tracing::Span;

/// `tracing` ignores a field the current span did not declare.
pub(crate) async fn record_upstream_relay(
    forwarder: &ControlMessageForwarder,
    key: UpstreamRequestKey,
) {
    let relay_id = forwarder
        .repository
        .lock()
        .await
        .verified_token(key.session_id)
        .and_then(|token| token.relay_id.clone());
    if let Some(relay_id) = relay_id {
        let span = tracing::Span::current();
        span.record("upstream_relay_id", relay_id.as_str());
        span.record("upstream_request_id", key.request_id);
    }
}

pub(crate) async fn session_peer(
    session_id: SessionId,
    forwarder: &ControlMessageForwarder,
) -> SessionPeer {
    forwarder.repository.lock().await.session_peer(session_id)
}

pub(crate) async fn connect_relay(
    inter_relay_connection_manager: &InterRelayConnectionManager,
    relay: &RelayInfo,
) -> Option<SessionId> {
    inter_relay_connection_manager
        .get_or_connect(relay)
        .await
        .inspect_err(
            |err| tracing::warn!(error = ?err, peer_relay_id = %relay.relay_id, "failed to connect relay"),
        )
        .ok()
}

#[tracing::instrument(
    level = "debug",
    name = "relay.sequence.announce_to_subscriber_relays",
    skip_all,
    fields(track_namespace = %track_namespace)
)]
pub(crate) async fn announce_to_subscriber_relays(
    ctx: &RelayContext,
    track_namespace: &TrackNamespace,
    kind: AnnouncementKind,
) {
    let relays = match ctx
        .route_registry
        .find_namespace_subscribers(track_namespace)
        .await
    {
        Ok(relays) => relays,
        Err(error) => {
            tracing::warn!(?error, %track_namespace, "failed to find remote namespace subscribers");
            return;
        }
    };
    for relay in relays {
        let Some(session_id) = connect_relay(&ctx.inter_relay_connection_manager, &relay).await
        else {
            continue;
        };
        let announcement = Announcement {
            session_id,
            track_namespace: track_namespace.clone(),
            kind,
        };
        ctx.namespaces
            .deliver(&ctx.forwarder.repository, announcement)
            .await;
    }
}

pub(crate) async fn remove_downstream_subscription(ctx: &RelayContext, key: DownstreamRequestKey) {
    let Some(removed) = ctx.directory.remove_downstream_subscription(key) else {
        return;
    };
    release_removed_subscription(ctx, &removed).await;
}

pub(crate) async fn release_reservation(ctx: &RelayContext, reservation: TrackReservation) {
    let Some(removed) = reservation.release() else {
        return;
    };
    release_removed_subscription(ctx, &removed).await;
}

async fn release_removed_subscription(ctx: &RelayContext, removed: &RemovedDownstreamSubscription) {
    release_upstream_subscriptions(
        ctx,
        &removed.track_key,
        &removed.released_upstream_subscriptions,
    )
    .await;
}

pub(crate) async fn release_upstream_subscriptions(
    ctx: &RelayContext,
    track_key: &TrackKey,
    released: &[ReleasedUpstreamSubscription],
) {
    for released in released {
        release_upstream(
            &ctx.forwarder,
            released.publisher_session_id,
            &released.subscription,
        )
        .await;
    }
    withdraw_released_track_route(&ctx.directory, &ctx.namespace_routes, track_key, released).await;
}

fn has_track_publisher(ctx: &RelayContext, track_key: &TrackKey) -> bool {
    ctx.directory.has_track(track_key)
        || ctx
            .namespaces
/// Tells the cache that its publisher left, unless the track still has one.
pub(crate) fn publisher_left_unless_replaced(ctx: &RelayContext, track_key: &TrackKey) {
    if !has_track_publisher(ctx, track_key) {
        ctx.directory.publisher_left(&ctx.cache_store, track_key);
    }
}

            .state()
            .has_client_publisher(&track_key.track_namespace)
}

pub(crate) async fn withdraw_released_track_route(
    table: &InMemoryLocalPubSubDirectory,
    namespace_routes: &NamespaceRoutes,
    track_key: &TrackKey,
    released: &[ReleasedUpstreamSubscription],
) {
    if released
        .iter()
        .any(|released| released.initiator == SubscriptionInitiator::Publisher)
    {
        namespace_routes.withdraw_track(track_key, table).await;
    }
}

/// Queues the UNSUBSCRIBE behind what is already waiting for the publisher.
pub(crate) async fn release_upstream(
    forwarder: &ControlMessageForwarder,
    publisher_session_id: SessionId,
    subscription: &UpstreamSubscription,
) {
    let subscription = subscription.clone();
    let send = |sender: ControlMessageForwarder| async move {
        let upstream_request_id = subscription.request_id();
        match sender
            .unsubscribe(publisher_session_id, &subscription)
            .await
        {
            Ok(()) => tracing::debug!(
                publisher_session_id = %publisher_session_id,
                request_id = %upstream_request_id,
                "forwarded upstream UNSUBSCRIBE"
            ),
            Err(error) if session_left(&error) => tracing::debug!(
                ?error,
                publisher_session_id = %publisher_session_id,
                request_id = %upstream_request_id,
                "publisher left before the upstream UNSUBSCRIBE"
            ),
            Err(error) => tracing::warn!(
                ?error,
                publisher_session_id = %publisher_session_id,
                request_id = %upstream_request_id,
                "failed to forward upstream unsubscribe"
            ),
        }
    };
    forwarder.queue(publisher_session_id, None, send).await;
}

pub(crate) async fn register_published_subscription(
    table: &InMemoryLocalPubSubDirectory,
    forwarder: &ControlMessageForwarder,
    track_key: TrackKey,
    publisher_session_id: SessionId,
    producer: Producer,
) -> bool {
    let (forward, replaced) =
        table.register_published_subscription(track_key, publisher_session_id, producer);
    if let Some(replaced) = replaced {
        release_upstream(
            forwarder,
            publisher_session_id,
            &replaced.state.subscription,
        )
        .await;
    }
    forward
}

pub(crate) struct IngestRequest {
    pub(crate) subscriber_session_id: SessionId,
    pub(crate) publisher_session_id: SessionId,
    pub(crate) track_key: TrackKey,
    pub(crate) subscription: UpstreamSubscription,
}

pub(crate) async fn start_ingest(
    forwarder: &ControlMessageForwarder,
    cache_store: &TrackCacheStore,
    request: IngestRequest,
) -> Option<IngestTask> {
    let IngestRequest {
        subscriber_session_id,
        publisher_session_id,
        track_key,
        subscription,
    } = request;
    let (subscriber, publisher_mailbox_sender, publisher_session_span, publisher_peer) = {
        let repository = forwarder.repository.lock().await;
        let Some((subscriber, publisher_mailbox_sender)) = repository
            .subscriber(publisher_session_id)
            .zip(repository.mailbox(publisher_session_id))
        else {
            tracing::warn!(track_namespace = %track_key.track_namespace, track_name = %track_key.track_name, publisher_session_id = publisher_session_id.as_u64(), "publisher session not found; ingest not started");
            return None;
        };
        (
            subscriber,
            publisher_mailbox_sender,
            repository
                .session_span(publisher_session_id)
                .unwrap_or_else(Span::none),
            repository.session_peer(publisher_session_id),
        )
    };
    let stamp = CacheStamp {
        max_cache_duration: subscription.max_cache_duration(),
        persist: publisher_peer == SessionPeer::Client,
        status_may_change: false,
    };
    let unfinished = cache_store.unfinished_bytes_of(publisher_session_id, publisher_peer);
    Some(IngestTask::run(
        IngestStart {
            cache: cache_store.get_or_create(&track_key),
            track_key,
            subscriber_session_id,
            publisher_session_id,
            publisher_peer,
            subscriber,
            subscription,
            publisher_mailbox_sender,
            stamp,
            publisher_session_span,
            unfinished,
        },
        &Span::current(),
    ))
}

pub(crate) struct EgressRequest {
    pub(crate) key: DownstreamRequestKey,
    pub(crate) track_key: TrackKey,
    pub(crate) downstream_subscription: DownstreamSubscription,
    pub(crate) ready_sender: oneshot::Sender<()>,
    pub(crate) runner_signals: DownstreamRunnerSignals,
    pub(crate) subscribe_ok_receiver: oneshot::Receiver<()>,
}

pub(crate) async fn start_egress(ctx: &RelayContext, request: EgressRequest) -> bool {
    let (egress, subscriber_peer, subscriber_mailbox_sender) = {
        let repository = ctx.forwarder.repository.lock().await;
        (
            repository.egress(request.key.session_id),
            repository.session_peer(request.key.session_id),
            repository.mailbox(request.key.session_id),
        )
    };
    let (Some(egress), Some(subscriber_mailbox_sender)) = (egress, subscriber_mailbox_sender)
    else {
        tracing::error!(
            subscriber_session_id = request.key.session_id.as_u64(),
            request_id = request.key.request_id,
            "subscriber session not found; egress not started"
        );
        remove_downstream_subscription(ctx, request.key).await;
        return false;
    };
    let _egress = EgressTask::run(EgressStart {
        subscriber_session_id: request.key.session_id,
        subscriber_peer,
        request_id: request.key.request_id,
        cache: ctx.cache_store.get_or_create(&request.track_key),
        track_key: request.track_key,
        downstream_subscription: request.downstream_subscription,
        publisher: egress.publisher,
        preemptible_streams: egress.preemptible_streams,
        sending_bytes: egress.sending_bytes,
        subscriber_mailbox_sender,
        parent_span: Span::current(),
        ready_sender: request.ready_sender,
        runner_signals: request.runner_signals,
        subscribe_ok_receiver: request.subscribe_ok_receiver,
    });
    true
}

pub(crate) async fn start_fetch_delivery(
    forwarder: &ControlMessageForwarder,
    request: EgressFetchRequest,
    running_fetch: RunningFetch,
) -> bool {
    let egress = forwarder
        .repository
        .lock()
        .await
        .egress(request.key.session_id);
    let Some(egress) = egress else {
        tracing::error!(
            subscriber_session_id = request.key.session_id.as_u64(),
            request_id = request.key.request_id,
            "subscriber session not found; fetch not delivered"
        );
        return false;
    };
    let _delivery = FetchDeliveryTask::run(
        egress.publisher,
        request,
        egress.sending_bytes,
        running_fetch,
    );
    true
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::modules::test_support::directory_fixtures::downstream_subscription;
    use crate::modules::test_support::ns;
    use crate::modules::{
        directory::track::{ProducerState, SubscriptionInitiator},
        test_support::{
            directory_fixtures::{
                PUBLISHER_SESSION, UPSTREAM_REQUEST_ID, active_upstream, delivery_control,
                producer_with, register_downstream, table_with_upstream, track_key,
                upstream_release_context,
            },
            mock_session::{detached_session_repository, wait_until},
            relay_harness::fixtures::subscription::upstream_subscription,
        },
    };

    const PUBLISH_REQUEST_ID: u64 = 43;

    fn published() -> Producer {
        producer_with(ProducerState {
            subscription: upstream_subscription(PUBLISH_REQUEST_ID),
            ..active_upstream(SubscriptionInitiator::Publisher)
        })
    }

    #[tokio::test]
    async fn a_publish_of_a_track_unsubscribes_its_publisher_s_earlier_upstream_subscription() {
        for initiator in [
            SubscriptionInitiator::Publisher,
            SubscriptionInitiator::Subscriber,
        ] {
            // Arrange: moqt admits the PUBLISH once the earlier subscription has ended, while the relay still reads the streams its PUBLISH_DONE counted
            let ctx = upstream_release_context(initiator).await;

            // Act
            let forward = register_published_subscription(
                &ctx.table,
                &ctx.forwarder,
                track_key(),
                PUBLISHER_SESSION,
                published(),
            )
            .await;
            ctx.forwarder.queues.flushed_all().await;

            // Assert
            assert!(forward, "{initiator:?}");
            assert_eq!(
                ctx.recorded.unsubscribed_request_ids(),
                vec![UPSTREAM_REQUEST_ID],
                "{initiator:?}"
            );
            ctx.recorded.wait_ingest_stopped(UPSTREAM_REQUEST_ID).await;
            assert!(
                ctx.table.has_client_published_track(&track_key()),
                "{initiator:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_publish_racing_the_last_subscriber_of_a_draining_relay_leaves_no_route_owner() {
        // Arrange: the PUBLISH replaces the session's earlier PUBLISH, whose UNSUBSCRIBE it awaits
        let ctx = upstream_release_context(SubscriptionInitiator::Publisher).await;
        register_downstream(
            &ctx.table,
            SessionId::new(100),
            10,
            SessionPeer::Client,
            downstream_subscription(track_key(), None),
            delivery_control(true),
        )
        .unwrap();
        ctx.table.begin_draining(0);
        let unsubscribe_gate = ctx.recorded.hold_unsubscribes();

        // Act: the last subscriber leaves while the PUBLISH awaits the UNSUBSCRIBE
        tokio::join!(
            register_published_subscription(
                &ctx.table,
                &ctx.forwarder,
                track_key(),
                PUBLISHER_SESSION,
                published(),
            ),
            async {
                wait_until(|| ctx.recorded.unsubscribed_request_ids() == [UPSTREAM_REQUEST_ID])
                    .await
                    .unwrap();
                ctx.table
                    .remove_downstream_subscription(DownstreamRequestKey::new(
                        SessionId::new(100),
                        10,
                    ))
                    .unwrap();
                unsubscribe_gate.notify_one();
            },
        );

        // Assert
        assert!(ctx.table.upstream_tracks.get(&track_key()).is_none());
        assert!(!ctx.table.has_client_published_track(&track_key()));
    }

    #[tokio::test]
    async fn a_track_keeps_a_publisher_while_another_session_publishes_its_namespace() {
        // Arrange: session 1 serves the track, session 2 publishes the namespace
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let ctx = RelayContext {
            directory: Arc::new(table),
            ..RelayContext::for_test(Arc::new(tokio::sync::Mutex::new(
                detached_session_repository(),
            )))
        };
        ctx.namespaces.state().publish(
            UpstreamRequestKey::new(SessionId::new(2), 0),
            SessionPeer::Client,
            &ns("ns"),
        );

        // Act
        ctx.directory.remove_session(PUBLISHER_SESSION);

        // Assert
        assert!(has_track_publisher(&ctx, &track_key));
    }
}

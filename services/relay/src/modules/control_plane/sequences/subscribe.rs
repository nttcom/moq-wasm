use moqt::RequestErrorCode;
use std::{sync::Arc, time::Duration};

use crate::modules::directory::track::DownstreamSubscription;
use crate::{
    config::DEFAULT_RENDEZVOUS_TIMEOUT,
    modules::{
        cascading::namespace_routes::NamespaceRoutes,
        control_plane::{
            control_message_forwarder::ControlMessageForwarder,
            sequences::new_group_request::NewGroupRequest,
            upstream_publisher_resolver::UpstreamPublisherResolver,
        },
        data_plane::cache::store::TrackCacheStore,
        directory::{
            InMemoryLocalPubSubDirectory, TrackEntry, TrackLookup, TrackReservation,
            track::{CreationFailure, CreationState, TrackState},
        },
        domain::{
            delivery_control::DeliveryControl, session_id::SessionId, session_peer::SessionPeer,
            track_key::TrackKey,
        },
        session::handler::subscribe::SubscribeHandler,
    },
};

use moqt::object::ContentExists;

pub(crate) mod pending_producer_task;
mod rendezvous_task;

use pending_producer_task::{PendingProducerDeps, subscribe_publishers};

pub(crate) use self::rendezvous_task::HeldSubscribe;
use self::rendezvous_task::RendezvousTask;

#[derive(Clone, Copy)]
pub(crate) struct Subscribe {
    /// The most the relay holds a SUBSCRIBE for a publisher to appear,
    /// whatever RENDEZVOUS_TIMEOUT its subscriber asks for (draft-18 §10.2.6).
    pub(crate) rendezvous_timeout: Duration,
}

impl Default for Subscribe {
    fn default() -> Self {
        Self {
            rendezvous_timeout: DEFAULT_RENDEZVOUS_TIMEOUT,
        }
    }
}

/// Another session's cleanup can remove the track between finding it and
/// registering on it; each attempt finds or creates it again.
pub(crate) const UPSTREAM_ATTEMPTS: usize = 3;

enum Acceptance {
    Answered,
    /// Sent SUBSCRIBE_ERROR, or failed to send the answer; the subscriber
    /// has no consumer left.
    Refused,
    UpstreamGone,
}

pub(super) fn cached_largest(
    cache_store: &TrackCacheStore,
    track_key: &TrackKey,
) -> Option<moqt::object::Location> {
    cache_store
        .get(track_key)
        .and_then(|cache| cache.largest_location())
}

/// The upstream SUBSCRIBE uses the Largest Object filter, which starts after
/// the Largest Location its SUBSCRIBE_OK reports (§9.7), so the cache lacks
/// that object until the track's next one; a catalog sends that only when it
/// changes or, when its publisher refreshes it, up to 30 s later.
pub(super) fn existing_track_largest(
    cache_store: &TrackCacheStore,
    track_key: &TrackKey,
    upstream_track: &TrackState,
) -> Option<moqt::object::Location> {
    cached_largest(cache_store, track_key).max(upstream_track.largest_location())
}

/// draft-18 §2.4.2: once latched, the whole track is malformed.
pub(super) fn is_latched_malformed(cache_store: &TrackCacheStore, track_key: &TrackKey) -> bool {
    cache_store
        .get(track_key)
        .is_some_and(|cache| cache.is_malformed())
}

/// The track as found or created for a SUBSCRIBE, held wanting its producers
/// (`reservation`) until the downstream subscription is registered on the
/// entry it reserved.
struct UpstreamTrackAccess {
    upstream_track: TrackState,
    largest_location: Option<moqt::object::Location>,
    reservation: TrackReservation,
}

pub(crate) enum UpstreamSubscriptionError {
    PublisherNotFound,
    SubscribeFailed(anyhow::Error),
}

impl UpstreamSubscriptionError {
    pub(crate) fn failure(&self) -> CreationFailure {
        let (code, reason) = self.subscribe_error_response();
        CreationFailure { code, reason }
    }

    /// SUBSCRIBE_ERROR (code, reason) for the downstream subscriber. An
    /// upstream SUBSCRIBE_ERROR is relayed verbatim; an upstream timeout maps
    /// to TIMEOUT so one slow upstream request stays a request-scoped failure.
    fn subscribe_error_response(&self) -> (RequestErrorCode, String) {
        match self {
            Self::PublisherNotFound => (
                RequestErrorCode::TrackDoesNotExist,
                "Designated namespace and track name do not exist.".to_string(),
            ),
            Self::SubscribeFailed(error) => match error.downcast_ref::<moqt::RequestFailure>() {
                Some(moqt::RequestFailure::Rejected { code, reason, .. }) => {
                    (*code, reason.clone())
                }
                Some(moqt::RequestFailure::Timeout) => (
                    RequestErrorCode::Timeout,
                    "Upstream subscribe timed out".to_string(),
                ),
                _ => (
                    RequestErrorCode::InternalError,
                    "Failed to create upstream subscription.".to_string(),
                ),
            },
        }
    }
}

impl Subscribe {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn handle(
        &self,
        session_id: SessionId,
        table: &Arc<InMemoryLocalPubSubDirectory>,
        forwarder: &ControlMessageForwarder,
        upstream_publisher_resolver: &Arc<UpstreamPublisherResolver>,
        cache_store: &Arc<TrackCacheStore>,
        namespace_routes: &NamespaceRoutes,
        handler: Box<dyn SubscribeHandler>,
    ) {
        let Some(timeout) = self.hold(&*handler) else {
            self.serve(
                session_id,
                table,
                forwarder,
                upstream_publisher_resolver,
                cache_store,
                namespace_routes,
                &*handler,
            )
            .await;
            return;
        };
        let Some(mailbox_sender) = forwarder.repository.lock().await.mailbox(session_id) else {
            // The session left; nobody awaits an answer.
            handler.cancelled();
            return;
        };
        let requester = super::session_peer(session_id, forwarder).await;
        // Registered here, in the session's order, so that its later
        // UNSUBSCRIBE finds the hold.
        let waiter = table.register_rendezvous_waiter(
            session_id,
            handler.subscribe_id(),
            TrackKey::new(handler.track_namespace(), handler.track_name()),
            requester,
        );
        tracing::debug!(
            session_id = %session_id,
            request_id = handler.subscribe_id(),
            track_namespace = handler.track_namespace(),
            track_name = handler.track_name(),
            timeout_ms = timeout.as_millis(),
            "holding SUBSCRIBE for a publisher"
        );
        // Waited for in a task of its own so that the session keeps handling
        // its later events, an UNSUBSCRIBE among them (draft-18 §10.2.6).
        let _task = RendezvousTask::run(
            table.clone(),
            upstream_publisher_resolver.clone(),
            handler,
            waiter,
            requester,
            timeout,
            mailbox_sender,
        );
    }

    /// Serves or refuses a SUBSCRIBE whose hold ended, unless its subscriber
    /// cancelled it while the hold was being handed back.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn resume(
        &self,
        session_id: SessionId,
        table: &Arc<InMemoryLocalPubSubDirectory>,
        forwarder: &ControlMessageForwarder,
        upstream_publisher_resolver: &Arc<UpstreamPublisherResolver>,
        cache_store: &Arc<TrackCacheStore>,
        namespace_routes: &NamespaceRoutes,
        held: HeldSubscribe,
    ) {
        let HeldSubscribe {
            handler,
            mut waiter,
            publisher_appeared,
        } = held;
        if waiter.is_cancelled() {
            handler.cancelled();
            return;
        }
        // An UNSUBSCRIBE from here on finds the downstream subscription.
        drop(waiter);
        if !publisher_appeared {
            self.timeout(session_id, &*handler).await;
            return;
        }
        self.serve(
            session_id,
            table,
            forwarder,
            upstream_publisher_resolver,
            cache_store,
            namespace_routes,
            &*handler,
        )
        .await;
    }

    /// How long to hold the SUBSCRIBE for a publisher, capped at the relay's
    /// limit. `None` when RENDEZVOUS_TIMEOUT is 0 or absent (always absent on
    /// draft-14), which asks for an immediate answer (draft-18 §10.2.6).
    fn hold(&self, handler: &dyn SubscribeHandler) -> Option<Duration> {
        let requested = handler.rendezvous_timeout()?;
        (!requested.is_zero()).then(|| requested.min(self.rendezvous_timeout))
    }

    /// Refuses the held SUBSCRIBE with TIMEOUT: no publisher appeared within
    /// its RENDEZVOUS_TIMEOUT (draft-18 §10.2.6).
    async fn timeout(&self, session_id: SessionId, handler: &dyn SubscribeHandler) {
        if let Err(error) = self
            .response_error(
                session_id,
                handler,
                RequestErrorCode::Timeout,
                "No publisher appeared within the rendezvous timeout.".to_string(),
            )
            .await
        {
            tracing::debug!(
                session_id = %session_id,
                request_id = handler.subscribe_id(),
                ?error,
                "failed to send the rendezvous SUBSCRIBE_ERROR"
            );
        }
    }

    /// Serves the SUBSCRIBE with the track's publishers, or refuses it with
    /// DOES_NOT_EXIST when there is none.
    #[allow(clippy::too_many_arguments)]
    async fn serve(
        &self,
        session_id: SessionId,
        table: &Arc<InMemoryLocalPubSubDirectory>,
        forwarder: &ControlMessageForwarder,
        upstream_publisher_resolver: &Arc<UpstreamPublisherResolver>,
        cache_store: &Arc<TrackCacheStore>,
        namespace_routes: &NamespaceRoutes,
        handler: &dyn SubscribeHandler,
    ) {
        let track_namespace = handler.track_namespace();
        let track_name = handler.track_name();
        tracing::debug!(
            session_id = %session_id,
            track_namespace = %track_namespace,
            track_name = %track_name,
            "SUBSCRIBE received"
        );
        if is_latched_malformed(cache_store, &TrackKey::new(track_namespace, track_name)) {
            self.response_malformed(session_id, handler).await;
            return;
        }
        let requester = super::session_peer(session_id, forwarder).await;

        for _ in 0..UPSTREAM_ATTEMPTS {
            let access = match self
                .get_or_create_upstream_subscription(
                    session_id,
                    requester,
                    track_namespace,
                    track_name,
                    handler.new_group_request(),
                    table,
                    forwarder,
                    upstream_publisher_resolver,
                    cache_store,
                )
                .await
            {
                Ok(upstream_subscription) => upstream_subscription,
                Err(failure) => {
                    if let Err(send_error) = self
                        .response_error(session_id, handler, failure.code, failure.reason)
                        .await
                    {
                        tracing::error!(
                            request_id = handler.subscribe_id(),
                            track_namespace = %track_namespace,
                            track_name = %track_name,
                            error = ?send_error,
                            "failed to send SUBSCRIBE_ERROR"
                        );
                    }
                    return;
                }
            };

            if let Some((publisher_session_id, upstream)) = access
                .upstream_track
                .producers
                .iter()
                .rev()
                .find(|(_, producer)| producer.peer == SessionPeer::Relay)
            {
                super::record_upstream_relay(
                    forwarder,
                    *publisher_session_id,
                    upstream.subscription.request_id(),
                )
                .await;
            }
            let acceptance = self
                .accept_downstream_subscription(
                    session_id,
                    requester,
                    access.reservation.entry(),
                    access.upstream_track,
                    access.largest_location,
                    table,
                    forwarder,
                    cache_store,
                    namespace_routes,
                    handler,
                )
                .await;
            match acceptance {
                Acceptance::Answered => return,
                Acceptance::Refused => {
                    if let Some(removed) = access.reservation.release() {
                        super::release_upstream_subscriptions(
                            table,
                            forwarder,
                            namespace_routes,
                            &removed.track_key,
                            &removed.released_upstream_subscriptions,
                        )
                        .await;
                    }
                    return;
                }
                Acceptance::UpstreamGone => {}
            }
            tracing::info!(
                request_id = handler.subscribe_id(),
                track_namespace = %track_namespace,
                track_name = %track_name,
                "upstream subscription ended before the downstream subscription was accepted; retrying"
            );
        }
        self.response_track_gone(session_id, handler).await;
    }

    /// Finds the track or creates it: the first SUBSCRIBE for a track sends
    /// the upstream SUBSCRIBEs, with its `new_group_request` (draft-18
    /// §10.2.13), and every SUBSCRIBE for it waits for the first producer, or
    /// for the creation to fail (draft-14 §8.4).
    #[allow(clippy::too_many_arguments)]
    #[tracing::instrument(
        level = "debug",
        name = "relay.sequence.subscribe.get_or_create_upstream_subscription",
        skip_all,
        fields(
            session_id = %session_id,
            track_namespace = %track_namespace,
            track_name = %track_name
        )
    )]
    async fn get_or_create_upstream_subscription(
        &self,
        session_id: SessionId,
        requester: SessionPeer,
        track_namespace: &str,
        track_name: &str,
        new_group_request: Option<u64>,
        table: &Arc<InMemoryLocalPubSubDirectory>,
        forwarder: &ControlMessageForwarder,
        upstream_publisher_resolver: &Arc<UpstreamPublisherResolver>,
        cache_store: &Arc<TrackCacheStore>,
    ) -> Result<UpstreamTrackAccess, CreationFailure> {
        let track_key = TrackKey::new(track_namespace, track_name);
        loop {
            // A refusal as malformed removes the track, so a SUBSCRIBE that
            // waited for its creation finds it latched instead.
            if is_latched_malformed(cache_store, &track_key) {
                return Err(CreationFailure {
                    code: RequestErrorCode::MalformedTrack,
                    reason: "malformed track".to_string(),
                });
            }
            let (mut receiver, reservation, cache_before_subscribe) =
                match table.track_or_begin_creation(&track_key, requester) {
                    TrackLookup::Ready(upstream_track, reservation) => {
                        let largest_location =
                            existing_track_largest(cache_store, &track_key, &upstream_track);
                        return Ok(UpstreamTrackAccess {
                            upstream_track,
                            largest_location,
                            reservation,
                        });
                    }
                    TrackLookup::Creating(receiver, reservation) => {
                        tracing::debug!("another SUBSCRIBE is creating the track; waiting");
                        (receiver, reservation, None)
                    }
                    TrackLookup::Started(receiver, reservation) => {
                        let cache_before_subscribe = cached_largest(cache_store, &track_key);
                        if let Some(new_group_request) = new_group_request {
                            table.record_new_group_request(reservation.entry(), new_group_request);
                        }
                        self.create_upstream_subscription(
                            session_id,
                            requester,
                            reservation.entry(),
                            new_group_request,
                            table,
                            forwarder,
                            upstream_publisher_resolver,
                            cache_store,
                        )
                        .await;
                        (receiver, reservation, Some(cache_before_subscribe))
                    }
                };
            let state = receiver
                .wait_for(|state| *state != CreationState::Creating)
                .await
                .map(|state| state.clone());
            if let Ok(CreationState::Failed(failure)) = state {
                return Err(failure);
            }
            // Created, or the entry went away meanwhile.
            let Some(upstream_track) = table.entry_state(reservation.entry()) else {
                continue;
            };
            // The creator advertises the Largest Location of subscribe time:
            // the upstream SUBSCRIBE uses the Largest Object filter, so the
            // objects a burst cached meanwhile are delivered, not skipped.
            let largest_location = match cache_before_subscribe {
                Some(cache_before_subscribe) => {
                    let upstream_largest = match upstream_track.content_exists() {
                        ContentExists::True { location } => Some(location),
                        ContentExists::False => None,
                    };
                    upstream_largest.max(cache_before_subscribe)
                }
                None => existing_track_largest(cache_store, &track_key, &upstream_track),
            };
            return Ok(UpstreamTrackAccess {
                upstream_track,
                largest_location,
                reservation,
            });
        }
    }

    /// Resolves the track's publishers, sends each a SUBSCRIBE in a
    /// `PendingProducerTask`, then ends the creator's pending producer.
    /// With no publisher found, the creation fails unless a producer feeds
    /// the track or another upstream SUBSCRIBE for it is in flight.
    #[allow(clippy::too_many_arguments)]
    #[tracing::instrument(
        level = "debug",
        name = "relay.sequence.subscribe.create_upstream_subscription",
        skip_all,
        fields(
            session_id = %session_id,
            track_namespace = %entry.track_key.track_namespace,
            track_name = %entry.track_key.track_name
        )
    )]
    async fn create_upstream_subscription(
        &self,
        session_id: SessionId,
        requester: SessionPeer,
        entry: &TrackEntry,
        new_group_request: Option<u64>,
        table: &Arc<InMemoryLocalPubSubDirectory>,
        forwarder: &ControlMessageForwarder,
        upstream_publisher_resolver: &Arc<UpstreamPublisherResolver>,
        cache_store: &Arc<TrackCacheStore>,
    ) {
        let track_key = &entry.track_key;
        if requester == SessionPeer::Client {
            upstream_publisher_resolver
                .watched_namespace_routes
                .watch(&track_key.track_namespace)
                .await;
        }
        let publishers = upstream_publisher_resolver
            .resolve(
                table,
                &track_key.track_namespace,
                &track_key.track_name,
                requester,
            )
            .await;
        let failure = publishers
            .is_empty()
            .then(|| UpstreamSubscriptionError::PublisherNotFound.failure());
        subscribe_publishers(
            &PendingProducerDeps {
                table: table.clone(),
                forwarder: forwarder.clone(),
                cache_store: cache_store.clone(),
                resolver: upstream_publisher_resolver.clone(),
            },
            entry,
            session_id,
            publishers,
            new_group_request,
        );
        if table.pending_producer_ended(entry, failure) {
            cache_store.publisher_left(track_key);
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[tracing::instrument(
        level = "debug",
        name = "relay.sequence.subscribe.accept_downstream_subscription",
        skip_all,
        fields(
            session_id = %session_id
        )
    )]
    async fn accept_downstream_subscription(
        &self,
        session_id: SessionId,
        subscriber_peer: SessionPeer,
        entry: &TrackEntry,
        upstream_track: TrackState,
        largest_location: Option<moqt::object::Location>,
        table: &InMemoryLocalPubSubDirectory,
        forwarder: &ControlMessageForwarder,
        cache_store: &Arc<TrackCacheStore>,
        namespace_routes: &NamespaceRoutes,
        handler: &dyn SubscribeHandler,
    ) -> Acceptance {
        let track_key = entry.track_key.clone();
        // The track may have been latched while the upstream SUBSCRIBE was
        // in flight.
        if is_latched_malformed(cache_store, &track_key) {
            self.response_malformed(session_id, handler).await;
            return Acceptance::Refused;
        }
        let track_properties = upstream_track.track_properties();
        if !handler.understands(&track_properties) {
            let _ = self
                .response_error(
                    session_id,
                    handler,
                    RequestErrorCode::UnsupportedExtension,
                    "mandatory track property not understood".to_string(),
                )
                .await;
            return Acceptance::Refused;
        }

        let subscriber_track_alias = handler.allocate_track_alias();

        let content_exists = match largest_location {
            Some(location) => ContentExists::True { location },
            None => upstream_track.content_exists(),
        };

        let downstream_subscription = handler.to_downstream_subscription(subscriber_track_alias);
        let filter_type = downstream_subscription.filter_type();
        let Some(runner_signals) = table.register_downstream_subscription(
            entry,
            session_id,
            handler.subscribe_id(),
            subscriber_peer,
            DownstreamSubscription {
                track_key: track_key.clone(),
                filter_type,
                joining_location: largest_location,
            },
            DeliveryControl::new(
                downstream_subscription.subscriber_priority(),
                handler.forward(),
                &filter_type,
                largest_location,
            )
            .with_delivery_timeout(handler.delivery_timeout()),
        ) else {
            tracing::debug!(
                request_id = handler.subscribe_id(),
                track_namespace = %track_key.track_namespace,
                track_name = %track_key.track_name,
                "upstream subscription removed before the downstream subscription was registered"
            );
            return Acceptance::UpstreamGone;
        };

        let (ready_sender, ready_receiver) = tokio::sync::oneshot::channel();
        let (subscribe_ok_sender, subscribe_ok_receiver) = tokio::sync::oneshot::channel();
        if !super::start_egress(
            table,
            forwarder,
            namespace_routes,
            cache_store,
            super::EgressRequest {
                subscriber_session_id: session_id,
                request_id: handler.subscribe_id(),
                track_key: track_key.clone(),
                downstream_subscription,
                ready_sender,
                runner_signals,
                subscribe_ok_receiver,
                largest_location,
            },
        )
        .await
        {
            return Acceptance::Refused;
        }
        match ready_receiver.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::error!(
                    ?error,
                    request_id = handler.subscribe_id(),
                    "failed to start egress runner"
                );
                return Acceptance::Answered;
            }
            Err(_) => {
                tracing::debug!(
                    request_id = handler.subscribe_id(),
                    "downstream subscription removed before its egress runner became ready"
                );
                return Acceptance::UpstreamGone;
            }
        }

        if let Err(error) = handler
            .ok_with_track_alias(
                subscriber_track_alias,
                upstream_track.expires().unwrap_or(0),
                content_exists,
                track_properties,
            )
            .await
        {
            tracing::error!(
                %error,
                request_id = handler.subscribe_id(),
                track_alias = subscriber_track_alias,
                "failed to send SUBSCRIBE_OK"
            );
            super::remove_downstream_subscription(
                table,
                forwarder,
                namespace_routes,
                session_id,
                handler.subscribe_id(),
            )
            .await;
            return Acceptance::Refused;
        }
        let _ = subscribe_ok_sender.send(());
        tracing::info!(
            session_id = %session_id,
            request_id = handler.subscribe_id(),
            track_namespace = %track_key.track_namespace,
            track_name = %track_key.track_name,
            track_alias = subscriber_track_alias,
            "SUBSCRIBE accepted"
        );
        if let Some(new_group_request) = handler.new_group_request() {
            NewGroupRequest
                .handle(
                    session_id,
                    &track_key,
                    new_group_request,
                    table,
                    cache_store,
                    forwarder,
                )
                .await;
        }
        Acceptance::Answered
    }

    async fn response_malformed(&self, session_id: SessionId, handler: &dyn SubscribeHandler) {
        let _ = self
            .response_error(
                session_id,
                handler,
                RequestErrorCode::MalformedTrack,
                "malformed track".to_string(),
            )
            .await;
    }

    async fn response_track_gone(&self, session_id: SessionId, handler: &dyn SubscribeHandler) {
        let _ = self
            .response_error(
                session_id,
                handler,
                RequestErrorCode::TrackDoesNotExist,
                "track is no longer available".to_string(),
            )
            .await;
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.sequence.subscribe.response_error",
        skip_all
    )]
    async fn response_error(
        &self,
        session_id: SessionId,
        handler: &dyn SubscribeHandler,
        code: RequestErrorCode,
        reason_phrase: String,
    ) -> Result<(), moqt::TransportSendError> {
        let track_namespace = handler.track_namespace();
        let track_name = handler.track_name();
        tracing::warn!(
            session_id,
            request_id = handler.subscribe_id(),
            track_namespace = %track_namespace,
            track_name = %track_name,
            error_code = ?code,
            reason_phrase = %reason_phrase,
            "Sending `SUBSCRIBE_ERROR`"
        );
        handler.error(code, reason_phrase).await
    }
}

#[cfg(test)]
mod tests {
    use crate::modules::test_support::directory_fixtures::downstream_subscription;
    use crate::modules::test_support::directory_fixtures::unused_inter_relay_client_config;
    use std::sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    };

    use super::*;
    use crate::modules::auth::verified_token::VerifiedToken;
    use crate::modules::cascading::inter_relay_connection_manager::InterRelayConnectionManager;
    use crate::modules::cascading::route_registry::NoopRelayRouteRegistry;
    use crate::modules::data_plane::cache::track_cache::TrackCache;
    use crate::modules::session::session_repository::SessionRepository;
    use crate::modules::test_support::directory_fixtures::delivery_control;
    use crate::modules::test_support::directory_fixtures::{
        PUBLISHER_SESSION, UPSTREAM_REQUEST_ID, local_publisher_resolver, producer, producer_with,
        register_downstream, table_with_upstream, track_key, upstream_carrying, upstream_track,
    };
    use crate::modules::test_support::mock_session::{
        MockSubscribeHandler, MockUpstreamSession, RecordedControlMessages,
        detached_session_repository, mock_session_answering_subscribe,
        mock_session_never_answering_subscribe, mock_session_refusing_subscribe,
        recorded_session_answering_subscribe, recorded_session_answering_subscribe_after,
        session_repository_with_session, session_repository_with_sessions,
        session_repository_with_upstream_session_and_mailbox, wait_until,
    };
    use crate::modules::test_support::relay_harness::fixtures::cached_object::insert_closed_group;
    use crate::modules::test_support::relay_harness::fixtures::subscription::unknown_track_properties;
    use crate::modules::test_support::within;
    use crate::modules::{
        directory::{InMemoryLocalPubSubDirectory, track::ProducerOrigin},
        domain::session_peer::SessionPeer,
    };

    fn append_one_object(cache: &TrackCache, group_id: u64) {
        insert_closed_group(cache, group_id, &[0]);
    }

    #[test]
    fn upstream_timeout_maps_to_subscribe_error_timeout() {
        let error =
            UpstreamSubscriptionError::SubscribeFailed(moqt::RequestFailure::Timeout.into());
        let (code, _reason) = error.subscribe_error_response();
        assert_eq!(code, RequestErrorCode::Timeout);
    }

    #[test]
    fn upstream_subscribe_error_code_is_relayed_verbatim() {
        let error = UpstreamSubscriptionError::SubscribeFailed(anyhow::Error::new(
            moqt::RequestFailure::Rejected {
                request_id: 7,
                code: RequestErrorCode::Unauthorized,
                reason: "unauthorized".to_string(),
            },
        ));
        let (code, reason) = error.subscribe_error_response();
        assert_eq!(code, RequestErrorCode::Unauthorized);
        assert_eq!(reason, "unauthorized");
    }

    #[test]
    fn publisher_not_found_maps_to_track_does_not_exist() {
        let (code, _reason) =
            UpstreamSubscriptionError::PublisherNotFound.subscribe_error_response();
        assert_eq!(code, RequestErrorCode::TrackDoesNotExist);
    }

    async fn create_upstream_and_resolve_largest(
        cache_store: Arc<TrackCacheStore>,
        track_key: TrackKey,
        content_exists: moqt::object::ContentExists,
        bursts_on_subscribe: bool,
    ) -> Option<moqt::object::Location> {
        resolve_largest_per_subscribe(
            cache_store,
            track_key,
            content_exists,
            bursts_on_subscribe,
            1,
        )
        .await[0]
    }

    async fn resolve_largest_per_subscribe(
        cache_store: Arc<TrackCacheStore>,
        track_key: TrackKey,
        content_exists: moqt::object::ContentExists,
        bursts_on_subscribe: bool,
        subscribe_count: usize,
    ) -> Vec<Option<moqt::object::Location>> {
        const SUBSCRIBER_SESSION: SessionId = 2;

        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        table.register_publish_namespace(
            PUBLISHER_SESSION,
            0,
            track_key.track_namespace.clone(),
            SessionPeer::Client,
        );

        let session = mock_session_answering_subscribe({
            let cache_store = cache_store.clone();
            let track_key = track_key.clone();
            move || {
                if bursts_on_subscribe {
                    append_one_object(&cache_store.get_or_create(&track_key), 0);
                }
                content_exists
            }
        });
        let repository = session_repository_with_session(
            PUBLISHER_SESSION,
            session,
            VerifiedToken::full_access(),
        )
        .await;
        let forwarder = ControlMessageForwarder { repository };
        let resolver = Arc::new(local_publisher_resolver());

        let mut largest_locations = Vec::new();
        for _ in 0..subscribe_count {
            let Ok(UpstreamTrackAccess {
                largest_location, ..
            }) = within(Subscribe::default().get_or_create_upstream_subscription(
                SUBSCRIBER_SESSION,
                SessionPeer::Client,
                &track_key.track_namespace,
                &track_key.track_name,
                None,
                &table,
                &forwarder,
                &resolver,
                &cache_store,
            ))
            .await
            else {
                panic!("upstream subscription should be created");
            };
            largest_locations.push(largest_location);
        }
        largest_locations
    }

    const DEAD_PUBLISHER_SESSION: SessionId = 1;
    const NEW_PUBLISHER_SESSION: SessionId = 3;

    async fn subscribe_to_publishers(
        publishers: Vec<(SessionId, Box<dyn crate::modules::session::Session>)>,
    ) -> (
        Arc<InMemoryLocalPubSubDirectory>,
        Result<UpstreamTrackAccess, CreationFailure>,
    ) {
        subscribe_to_publishers_with_cache(publishers, &Arc::new(TrackCacheStore::new())).await
    }

    async fn subscribe_to_publishers_with_cache(
        publishers: Vec<(SessionId, Box<dyn crate::modules::session::Session>)>,
        cache_store: &Arc<TrackCacheStore>,
    ) -> (
        Arc<InMemoryLocalPubSubDirectory>,
        Result<UpstreamTrackAccess, CreationFailure>,
    ) {
        let publisher_session_ids = publishers.iter().map(|(id, _)| *id).collect();
        let repository =
            session_repository_with_sessions(publishers, VerifiedToken::full_access()).await;
        subscribe_through(repository, publisher_session_ids, cache_store).await
    }

    async fn subscribe_through(
        repository: Arc<tokio::sync::Mutex<SessionRepository>>,
        publisher_session_ids: Vec<SessionId>,
        cache_store: &Arc<TrackCacheStore>,
    ) -> (
        Arc<InMemoryLocalPubSubDirectory>,
        Result<UpstreamTrackAccess, CreationFailure>,
    ) {
        const SUBSCRIBER_SESSION: SessionId = 2;
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        for publisher_session_id in publisher_session_ids {
            table.register_publish_namespace(
                publisher_session_id,
                0,
                "ns".to_string(),
                SessionPeer::Client,
            );
        }
        let forwarder = ControlMessageForwarder { repository };
        let resolver = Arc::new(local_publisher_resolver());
        let created = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            Subscribe::default().get_or_create_upstream_subscription(
                SUBSCRIBER_SESSION,
                SessionPeer::Client,
                "ns",
                "track",
                None,
                &table,
                &forwarder,
                &resolver,
                cache_store,
            ),
        )
        .await
        .expect("the SUBSCRIBE must not wait for a publisher that never answers");
        if let Ok(access) = &created {
            register_downstream(
                &table,
                SUBSCRIBER_SESSION,
                1,
                SessionPeer::Client,
                downstream_subscription(access.reservation.entry().track_key.clone(), None),
                delivery_control(true),
            )
            .unwrap();
        }
        (table, created)
    }

    async fn wait_track_publishers(
        table: &InMemoryLocalPubSubDirectory,
        expected: Vec<SessionId>,
    ) -> Vec<SessionId> {
        let track_key = TrackKey::new("ns", "track");
        let publishers = || {
            table
                .track_state(&track_key)
                .map(|track| track.producers.into_keys().collect::<Vec<_>>())
                .unwrap_or_default()
        };
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while publishers() != expected {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await;
        publishers()
    }

    #[tokio::test]
    async fn a_publisher_that_never_answers_does_not_hold_back_the_subscribe() {
        // Arrange
        let publishers = vec![
            (
                DEAD_PUBLISHER_SESSION,
                mock_session_never_answering_subscribe(),
            ),
            (
                NEW_PUBLISHER_SESSION,
                mock_session_answering_subscribe(|| moqt::object::ContentExists::False),
            ),
        ];

        // Act
        let (table, created) = subscribe_to_publishers(publishers).await;

        // Assert
        assert!(created.is_ok());
        assert_eq!(
            wait_track_publishers(&table, vec![NEW_PUBLISHER_SESSION]).await,
            vec![NEW_PUBLISHER_SESSION]
        );
    }

    #[tokio::test]
    async fn a_subscribe_ok_refused_as_malformed_latches_the_track_and_answers_malformed_track() {
        // Arrange
        let cache_store = Arc::new(TrackCacheStore::new());
        let publishers = vec![(
            DEAD_PUBLISHER_SESSION,
            mock_session_refusing_subscribe(RequestErrorCode::MalformedTrack),
        )];

        // Act
        let (_table, created) = subscribe_to_publishers_with_cache(publishers, &cache_store).await;

        // Assert: draft-18 §2.4.2, §12.7
        let Err(failure) = created else {
            panic!("a malformed track must not be subscribed");
        };
        assert_eq!(failure.code, RequestErrorCode::MalformedTrack);
        assert!(is_latched_malformed(
            &cache_store,
            &TrackKey::new("ns", "track")
        ));
    }

    #[tokio::test]
    async fn a_malformed_refusal_ends_the_subscribe_without_waiting_for_other_publishers() {
        // Arrange
        let publishers = vec![
            (
                DEAD_PUBLISHER_SESSION,
                mock_session_refusing_subscribe(RequestErrorCode::MalformedTrack),
            ),
            (
                NEW_PUBLISHER_SESSION,
                mock_session_never_answering_subscribe(),
            ),
        ];

        // Act
        let (_table, created) = subscribe_to_publishers(publishers).await;

        // Assert: draft-18 §2.4.2, the track is malformed whoever else publishes it
        assert_eq!(
            created.err().map(|failure| failure.code),
            Some(RequestErrorCode::MalformedTrack)
        );
    }

    #[tokio::test]
    async fn a_publisher_answering_after_a_malformed_refusal_is_unsubscribed() {
        // Arrange
        let gate = Arc::new(tokio::sync::Notify::new());
        let (late_publisher, recorded) = recorded_session_answering_subscribe_after(gate.clone());
        let publishers = vec![
            (
                DEAD_PUBLISHER_SESSION,
                mock_session_refusing_subscribe(RequestErrorCode::MalformedTrack),
            ),
            (NEW_PUBLISHER_SESSION, late_publisher),
        ];
        let (_table, created) = subscribe_to_publishers(publishers).await;
        assert!(created.is_err());

        // Act
        gate.notify_one();
        let unsubscribed = wait_until(|| !recorded.unsubscribed_request_ids().is_empty()).await;

        // Assert: draft-18 §2.4.2, the latched track takes no publisher, and
        // the one that accepted is not left subscribed
        assert!(
            unsubscribed.is_ok(),
            "the late SUBSCRIBE_OK is unsubscribed"
        );
    }

    #[tokio::test]
    async fn every_answering_publisher_feeds_the_track() {
        // Arrange
        let publishers = vec![
            (
                DEAD_PUBLISHER_SESSION,
                mock_session_answering_subscribe(|| moqt::object::ContentExists::False),
            ),
            (
                NEW_PUBLISHER_SESSION,
                mock_session_answering_subscribe(|| moqt::object::ContentExists::False),
            ),
        ];

        // Act
        let (table, created) = subscribe_to_publishers(publishers).await;

        // Assert
        assert!(created.is_ok());
        assert_eq!(
            wait_track_publishers(&table, vec![DEAD_PUBLISHER_SESSION, NEW_PUBLISHER_SESSION])
                .await,
            vec![DEAD_PUBLISHER_SESSION, NEW_PUBLISHER_SESSION]
        );
    }

    #[tokio::test]
    async fn a_subscribe_answered_while_a_publish_of_its_publisher_feeds_the_track_is_unsubscribed()
    {
        // Arrange: the publisher's PUBLISH of the track, ended but still read, feeds it when the SUBSCRIBE is answered
        let table_cell = Arc::new(OnceLock::<Arc<InMemoryLocalPubSubDirectory>>::new());
        let publishing_cell = table_cell.clone();
        let (session, recorded) = recorded_session_answering_subscribe(move || {
            publishing_cell
                .get()
                .unwrap()
                .register_upstream_subscription(
                    track_key(),
                    PUBLISHER_SESSION,
                    producer(ProducerOrigin::Publish),
                );
            moqt::object::ContentExists::False
        });
        let repository = session_repository_with_session(
            PUBLISHER_SESSION,
            session,
            VerifiedToken::full_access(),
        )
        .await;
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        table.register_publish_namespace(
            PUBLISHER_SESSION,
            0,
            "ns".to_string(),
            SessionPeer::Client,
        );
        let _ = table_cell.set(table.clone());
        let forwarder = ControlMessageForwarder { repository };

        // Act
        let created = within(Subscribe::default().get_or_create_upstream_subscription(
            2,
            SessionPeer::Client,
            "ns",
            "track",
            None,
            &table,
            &forwarder,
            &Arc::new(local_publisher_resolver()),
            &Arc::new(TrackCacheStore::new()),
        ))
        .await;

        // Assert: only the SUBSCRIBE (request 1) is unsubscribed, and its ingest never starts
        assert!(created.is_ok());
        assert_eq!(recorded.unsubscribed_request_ids(), vec![1]);
        assert!(recorded.data_receivers().is_empty());
        assert!(table.has_upstream_subscription(
            &track_key(),
            PUBLISHER_SESSION,
            UPSTREAM_REQUEST_ID
        ));
    }

    #[tokio::test]
    async fn a_publisher_closing_while_answering_is_not_registered() {
        // Arrange: the session leaves the repository as it sends SUBSCRIBE_OK
        let cell = Arc::new(OnceLock::<Arc<tokio::sync::Mutex<SessionRepository>>>::new());
        let closing_cell = cell.clone();
        let closing_session = mock_session_answering_subscribe(move || {
            let repository = closing_cell.get().unwrap();
            repository
                .try_lock()
                .unwrap()
                .remove(DEAD_PUBLISHER_SESSION);
            moqt::object::ContentExists::False
        });
        let repository = session_repository_with_sessions(
            vec![(DEAD_PUBLISHER_SESSION, closing_session)],
            VerifiedToken::full_access(),
        )
        .await;
        let _ = cell.set(repository.clone());

        // Act
        let (table, created) = subscribe_through(
            repository,
            vec![DEAD_PUBLISHER_SESSION],
            &Arc::new(TrackCacheStore::new()),
        )
        .await;

        // Assert
        assert!(matches!(
            created,
            Err(CreationFailure {
                code: RequestErrorCode::TrackDoesNotExist,
                ..
            })
        ));
        assert!(table.track_state(&TrackKey::new("ns", "track")).is_none());
    }

    #[tokio::test]
    async fn burst_during_upstream_subscribe_does_not_shift_the_largest() {
        let cache_store = Arc::new(TrackCacheStore::new());
        let track_key = TrackKey::new("ns", "video");

        let largest = create_upstream_and_resolve_largest(
            cache_store,
            track_key,
            moqt::object::ContentExists::False,
            true,
        )
        .await;

        assert_eq!(
            largest, None,
            "objects that landed during the upstream SUBSCRIBE must not shift the largest"
        );
    }

    #[tokio::test]
    async fn pre_subscribe_snapshot_keeps_stale_cache_of_rejoined_publisher() {
        let cache_store = Arc::new(TrackCacheStore::new());
        let track_key = TrackKey::new("ns", "catalog");
        let cache = cache_store.get_or_create(&track_key);
        for group_id in 0..=4 {
            append_one_object(&cache, group_id);
        }

        let largest = create_upstream_and_resolve_largest(
            cache_store,
            track_key,
            moqt::object::ContentExists::False,
            false,
        )
        .await;

        assert_eq!(
            largest,
            Some(moqt::object::Location {
                group_id: 4,
                object_id: 0,
            })
        );
    }

    #[tokio::test]
    async fn subscribe_ok_largest_wins_when_ahead_of_cache() {
        let cache_store = Arc::new(TrackCacheStore::new());
        let track_key = TrackKey::new("ns", "catalog");
        let cache = cache_store.get_or_create(&track_key);
        append_one_object(&cache, 3);

        let largest = create_upstream_and_resolve_largest(
            cache_store,
            track_key,
            moqt::object::ContentExists::True {
                location: moqt::object::Location {
                    group_id: 10,
                    object_id: 0,
                },
            },
            false,
        )
        .await;

        assert_eq!(
            largest,
            Some(moqt::object::Location {
                group_id: 10,
                object_id: 0,
            })
        );
    }

    #[tokio::test]
    async fn a_subscribe_joining_the_upstream_takes_its_subscribe_ok_largest() {
        // Arrange: SUBSCRIBE_OK reports Largest {7, 0}; the cache is empty
        let location = moqt::object::Location {
            group_id: 7,
            object_id: 0,
        };

        // Act
        let largest_locations = resolve_largest_per_subscribe(
            Arc::new(TrackCacheStore::new()),
            TrackKey::new("ns", "catalog"),
            moqt::object::ContentExists::True { location },
            false,
            2,
        )
        .await;

        // Assert: both the creating and the joining SUBSCRIBE take it
        assert_eq!(largest_locations, vec![Some(location), Some(location)]);
    }

    async fn accept_downstream(
        table: &InMemoryLocalPubSubDirectory,
        handler: &MockSubscribeHandler,
    ) -> Acceptance {
        accept_downstream_with_cache(table, handler, &Arc::new(TrackCacheStore::new())).await
    }

    async fn accept_downstream_with_cache(
        table: &InMemoryLocalPubSubDirectory,
        handler: &MockSubscribeHandler,
        cache_store: &Arc<TrackCacheStore>,
    ) -> Acceptance {
        let entry = table.track_entry(&track_key()).unwrap();
        accept_downstream_on(&entry, table, handler, cache_store).await
    }

    async fn accept_downstream_on(
        entry: &TrackEntry,
        table: &InMemoryLocalPubSubDirectory,
        handler: &MockSubscribeHandler,
        cache_store: &Arc<TrackCacheStore>,
    ) -> Acceptance {
        let (repository, _subscriber, _mailbox_receiver) =
            session_repository_with_upstream_session_and_mailbox(2);
        Subscribe::default()
            .accept_downstream_subscription(
                2,
                SessionPeer::Client,
                entry,
                upstream_track(ProducerOrigin::Subscribe),
                None,
                table,
                &ControlMessageForwarder { repository },
                cache_store,
                &NamespaceRoutes::unregistered(),
                handler,
            )
            .await
    }

    #[tokio::test]
    async fn a_subscribe_to_a_latched_track_is_answered_malformed_track() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer(ProducerOrigin::Subscribe),
        );
        let cache_store = Arc::new(TrackCacheStore::new());
        cache_store.get_or_create(&track_key()).mark_malformed();
        let handler = MockSubscribeHandler::default();

        // Act
        let acceptance = accept_downstream_with_cache(&table, &handler, &cache_store).await;

        // Assert: draft-18 §2.4.2, the track is malformed, not missing
        assert!(matches!(acceptance, Acceptance::Refused));
        assert_eq!(
            *handler.subscribe_errors.lock().unwrap(),
            vec![RequestErrorCode::MalformedTrack]
        );
        assert!(table.get_downstream_subscription(2, 0).is_none());
    }

    #[tokio::test]
    async fn a_subscribe_ok_that_cannot_be_encoded_leaves_no_downstream_subscription() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer(ProducerOrigin::Subscribe),
        );
        let handler = MockSubscribeHandler {
            subscribe_ok_unencodable: true,
            ..MockSubscribeHandler::default()
        };

        // Act
        let acceptance = accept_downstream(&table, &handler).await;

        // Assert
        assert!(matches!(acceptance, Acceptance::Refused));
        assert_eq!(
            *handler.subscribe_errors.lock().unwrap(),
            vec![RequestErrorCode::InternalError]
        );
        assert!(table.get_downstream_subscription(2, 0).is_none());
    }

    #[tokio::test]
    async fn a_subscribe_to_a_latched_track_sends_no_upstream_subscribe() {
        // Arrange
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        table.register_publish_namespace(
            PUBLISHER_SESSION,
            0,
            "ns".to_string(),
            SessionPeer::Client,
        );
        let (publisher, recorded) = recorded_session_answering_subscribe(|| ContentExists::False);
        let repository = session_repository_with_sessions(
            vec![(PUBLISHER_SESSION, publisher)],
            VerifiedToken::full_access(),
        )
        .await;
        let cache_store = Arc::new(TrackCacheStore::new());
        cache_store.get_or_create(&track_key()).mark_malformed();
        let handler = MockSubscribeHandler::default();

        // Act
        Subscribe::default()
            .handle(
                2,
                &table,
                &ControlMessageForwarder { repository },
                &Arc::new(local_publisher_resolver()),
                &cache_store,
                &NamespaceRoutes::unregistered(),
                Box::new(handler.clone()),
            )
            .await;

        // Assert: draft-18 §2.4.2, the latch answers it before going upstream
        assert_eq!(
            *handler.subscribe_errors.lock().unwrap(),
            vec![RequestErrorCode::MalformedTrack]
        );
        assert!(recorded.subscribed_track_names().is_empty());
    }

    /// Resumes a SUBSCRIBE of `track_key()` held for session 2 whose
    /// publisher appeared, after `before_resume` ran in the session's order.
    async fn resume_held_subscribe(
        before_resume: impl FnOnce(&InMemoryLocalPubSubDirectory),
    ) -> (MockSubscribeHandler, RecordedControlMessages) {
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        table.register_publish_namespace(
            PUBLISHER_SESSION,
            0,
            "ns".to_string(),
            SessionPeer::Client,
        );
        let (publisher, recorded) = recorded_session_answering_subscribe(|| ContentExists::False);
        let repository = session_repository_with_sessions(
            vec![(PUBLISHER_SESSION, publisher)],
            VerifiedToken::full_access(),
        )
        .await;
        let handler = MockSubscribeHandler::default();
        let waiter = table.register_rendezvous_waiter(
            2,
            handler.subscribe_id(),
            track_key(),
            SessionPeer::Client,
        );
        before_resume(&table);

        Subscribe::default()
            .resume(
                2,
                &table,
                &ControlMessageForwarder { repository },
                &Arc::new(local_publisher_resolver()),
                &Arc::new(TrackCacheStore::new()),
                &NamespaceRoutes::unregistered(),
                HeldSubscribe {
                    handler: Box::new(handler.clone()),
                    waiter,
                    publisher_appeared: true,
                },
            )
            .await;
        (handler, recorded)
    }

    #[tokio::test]
    async fn a_held_subscribe_unsubscribed_before_it_resumes_is_left_unanswered() {
        // Arrange / Act: the UNSUBSCRIBE comes first in the session's order
        let (handler, recorded) = resume_held_subscribe(|table| {
            table.cancel_rendezvous_waiter(2, 100);
        })
        .await;

        // Assert
        assert!(handler.cancelled.load(Ordering::SeqCst));
        assert_unanswered(&handler);
        assert!(recorded.subscribed_track_names().is_empty());
    }

    #[tokio::test]
    async fn a_held_subscribe_resumes_by_subscribing_upstream() {
        // Arrange / Act
        let (handler, recorded) = resume_held_subscribe(|_| {}).await;

        // Assert
        assert!(!handler.cancelled.load(Ordering::SeqCst));
        assert_eq!(recorded.subscribed_track_names(), vec!["track".to_string()]);
    }

    fn assert_unanswered(handler: &MockSubscribeHandler) {
        assert!(handler.subscribe_errors.lock().unwrap().is_empty());
        assert_eq!(handler.subscribe_oks.lock().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn upstream_removed_before_registration_leaves_the_subscribe_unanswered() {
        // Arrange
        let (table, track_key) = table_with_upstream(ProducerOrigin::Subscribe);
        let entry = table.track_entry(&track_key).unwrap();
        table.remove_upstream_track(&track_key);
        let handler = MockSubscribeHandler::default();

        // Act
        let acceptance =
            accept_downstream_on(&entry, &table, &handler, &Arc::new(TrackCacheStore::new())).await;

        // Assert
        assert!(matches!(acceptance, Acceptance::UpstreamGone));
        assert_unanswered(&handler);
    }

    #[tokio::test]
    async fn subscribe_ok_carries_the_upstream_track_properties() {
        // Arrange
        let mut track_properties = unknown_track_properties(1);
        track_properties.set_max_cache_duration(Some(2_000));
        let table = InMemoryLocalPubSubDirectory::new();
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer_with(upstream_carrying(track_properties.clone())),
        );
        let handler = MockSubscribeHandler::default();

        // Act
        Subscribe::default()
            .accept_downstream_subscription(
                2,
                SessionPeer::Client,
                &table.track_entry(&track_key()).unwrap(),
                table.track_state(&track_key()).unwrap(),
                None,
                &table,
                &ControlMessageForwarder {
                    repository: session_repository_with_session(
                        2,
                        Box::new(MockUpstreamSession::new(RecordedControlMessages::default())),
                        VerifiedToken::full_access(),
                    )
                    .await,
                },
                &Arc::new(TrackCacheStore::new()),
                &NamespaceRoutes::unregistered(),
                &handler,
            )
            .await;

        // Assert
        assert_eq!(
            *handler.subscribe_oks.lock().unwrap(),
            vec![track_properties]
        );
    }

    #[tokio::test]
    async fn a_subscriber_that_cannot_carry_the_track_is_refused_before_it_is_registered() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer(ProducerOrigin::Subscribe),
        );
        let handler = MockSubscribeHandler {
            understands_track_properties: false,
            ..Default::default()
        };

        // Act
        let acceptance = accept_downstream(&table, &handler).await;

        // Assert: draft-18 §2.5.1; nothing is registered for it
        assert!(matches!(acceptance, Acceptance::Refused));
        assert_eq!(
            *handler.subscribe_errors.lock().unwrap(),
            vec![RequestErrorCode::UnsupportedExtension]
        );
        assert!(
            table
                .get_downstream_subscription(2, handler.subscribe_id())
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_subscribe_whose_session_left_before_its_egress_started_keeps_no_subscription() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer(ProducerOrigin::Subscribe),
        );

        // Act
        Subscribe::default()
            .accept_downstream_subscription(
                2,
                SessionPeer::Client,
                &table.track_entry(&track_key()).unwrap(),
                upstream_track(ProducerOrigin::Subscribe),
                None,
                &table,
                &ControlMessageForwarder {
                    repository: Arc::new(tokio::sync::Mutex::new(detached_session_repository())),
                },
                &Arc::new(TrackCacheStore::new()),
                &NamespaceRoutes::unregistered(),
                &MockSubscribeHandler::default(),
            )
            .await;

        // Assert
        assert!(table.downstream_subscription_states().is_empty());
    }

    #[tokio::test]
    async fn a_subscribe_with_forward_off_registers_its_downstream_subscription_with_forward_off() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer(ProducerOrigin::Subscribe),
        );
        let handler = MockSubscribeHandler {
            forward: false,
            ..Default::default()
        };

        // Act
        accept_downstream(&table, &handler).await;

        // Assert
        let delivery_control = table
            .downstream_delivery_control(2, handler.subscribe_id())
            .expect("the SUBSCRIBE registers its downstream subscription");
        assert!(!delivery_control.forward);
    }

    #[tokio::test]
    async fn a_subscribe_whose_upstream_ends_while_it_is_accepted_is_answered_on_a_new_upstream() {
        // Arrange: the upstream ends between the SUBSCRIBE finding it and registering on it,
        // as when the last other subscriber leaves; the publisher answers a new SUBSCRIBE
        const SUBSCRIBER_SESSION: SessionId = 2;
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        table.register_publish_namespace(
            PUBLISHER_SESSION,
            0,
            "ns".to_string(),
            SessionPeer::Client,
        );
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer(ProducerOrigin::Subscribe),
        );
        let repository = session_repository_with_sessions(
            vec![
                (
                    PUBLISHER_SESSION,
                    mock_session_answering_subscribe(|| moqt::object::ContentExists::False),
                ),
                (
                    SUBSCRIBER_SESSION,
                    Box::new(MockUpstreamSession::new(RecordedControlMessages::default())),
                ),
            ],
            VerifiedToken::full_access(),
        )
        .await;
        let resolver = UpstreamPublisherResolver::new(
            Arc::new(NoopRelayRouteRegistry),
            Arc::new(InterRelayConnectionManager::new(
                repository.clone(),
                unused_inter_relay_client_config(),
            )),
        );
        let upstream_ended = Arc::new(AtomicBool::new(false));
        let handler = MockSubscribeHandler {
            on_allocate_track_alias: Some(Arc::new({
                let table = table.clone();
                let upstream_ended = upstream_ended.clone();
                move || {
                    if !upstream_ended.swap(true, Ordering::SeqCst) {
                        table.remove_upstream_track(&track_key());
                    }
                }
            })),
            ..MockSubscribeHandler::default()
        };

        // Act
        Subscribe::default()
            .handle(
                SUBSCRIBER_SESSION,
                &table,
                &ControlMessageForwarder { repository },
                &Arc::new(resolver),
                &Arc::new(TrackCacheStore::new()),
                &NamespaceRoutes::unregistered(),
                Box::new(handler.clone()),
            )
            .await;

        // Assert
        assert!(handler.subscribe_errors.lock().unwrap().is_empty());
        assert_eq!(handler.subscribe_oks.lock().unwrap().len(), 1);
        assert!(table.track_state(&track_key()).is_some());
    }
}

#[cfg(test)]
mod cross_draft_tests {
    use std::sync::Arc;

    use moqt::{
        RequestErrorCode, RequestFailure, TrackProperties, publish::PublishOption,
        subscribe::SubscribeOption,
    };

    use crate::modules::{
        auth::test_support::{
            app_token, connect_draft14_client, connect_draft18_client, spawn_relay_offering,
        },
        cascading::route_registry::NoopRelayRouteRegistry,
        test_support::{
            relay_clients::{NAMESPACE, TRACK, publish_namespace},
            within,
        },
    };

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_track_property_draft14_cannot_carry_refuses_the_draft14_subscribe() {
        // Arrange: a draft-18 publisher's track with a MAX_CACHE_DURATION of 2^62 ms
        let relay = spawn_relay_offering(
            app_token(Some(""), Some("")),
            Arc::new(NoopRelayRouteRegistry),
            &[moqt::Version::Draft18, moqt::Version::Draft14],
        );
        let publisher = connect_draft18_client(&relay).await;
        let subscriber = connect_draft14_client(&relay).await;
        let mut track_properties = TrackProperties::default();
        track_properties.set_max_cache_duration(Some(1 << 62));
        let option = PublishOption {
            track_properties,
            ..PublishOption::default()
        };
        within(
            publisher
                .publisher()
                .publish(NAMESPACE.to_string(), TRACK.to_string(), option),
        )
        .await
        .unwrap();

        // Act
        let subscribed = within(subscriber.subscriber().subscribe(
            NAMESPACE.to_string(),
            TRACK.to_string(),
            SubscribeOption::default(),
        ))
        .await;

        // Assert: the relay still answers the session after the refusal
        assert!(
            matches!(
                subscribed,
                Err(RequestFailure::Rejected {
                    code: RequestErrorCode::InternalError,
                    ..
                })
            ),
            "{:?}",
            subscribed.err()
        );
        publish_namespace(&subscriber, "APP/other").await;
    }
}

#[cfg(test)]
mod rendezvous_tests {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use moqt::{
        RequestErrorCode, RequestFailure,
        publish::{Origin, PublishOption, Retention},
        subscribe::SubscribeOption,
    };

    use crate::modules::{
        auth::test_support::{
            RunningRelay, app_token, connect_draft14_client, connect_draft18_client,
            spawn_relay_offering_with_rendezvous,
        },
        cascading::route_registry::NoopRelayRouteRegistry,
        domain::track_key::TrackKey,
        test_support::{
            relay_clients::{NAMESPACE, TRACK, TrackPublisher},
            running_session_workers::RunningSessionWorkers,
            scripted_session::{ScriptedPeer, Sent},
            within,
        },
    };

    /// A draft-18 relay that holds a SUBSCRIBE for a publisher at most
    /// `rendezvous_timeout` (draft-18 §10.2.6).
    fn relay_capping(rendezvous_timeout: Duration) -> RunningRelay {
        spawn_relay_offering_with_rendezvous(
            app_token(Some(""), Some("")),
            Arc::new(NoopRelayRouteRegistry),
            &[moqt::Version::Draft18],
            rendezvous_timeout,
        )
    }

    fn awaiting_publisher(timeout: Duration) -> SubscribeOption {
        SubscribeOption {
            rendezvous_timeout: Some(timeout.as_millis() as u64),
            ..SubscribeOption::default()
        }
    }

    fn rejected_as(error: &Option<RequestFailure>, code: RequestErrorCode) -> bool {
        matches!(
            error,
            Some(RequestFailure::Rejected {
                code: rejected,
                ..
            }) if *rejected == code
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_publisher_arriving_within_the_rendezvous_timeout_accepts_the_subscribe() {
        // Arrange
        let relay = relay_capping(Duration::from_secs(5));
        let subscriber = connect_draft18_client(&relay).await;

        // Act: a publisher announces the namespace while the SUBSCRIBE waits
        let subscribed = async {
            subscriber
                .subscriber()
                .subscribe(
                    NAMESPACE.to_string(),
                    TRACK.to_string(),
                    awaiting_publisher(Duration::from_secs(5)),
                )
                .await
        };
        let published = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            TrackPublisher::run(&relay).await
        };
        let (subscribed, publisher) = tokio::join!(subscribed, published);

        // Assert
        assert!(subscribed.is_ok(), "{:?}", subscribed.err());
        drop(publisher);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_publish_of_the_track_ends_the_hold() {
        // Arrange
        let relay = relay_capping(Duration::from_secs(5));
        let subscriber = connect_draft18_client(&relay).await;
        let publisher = connect_draft18_client(&relay).await;

        // Act: the publisher starts the track with PUBLISH while the SUBSCRIBE
        // waits, without announcing the namespace
        let subscribed = async {
            subscriber
                .subscriber()
                .subscribe(
                    NAMESPACE.to_string(),
                    TRACK.to_string(),
                    awaiting_publisher(Duration::from_secs(5)),
                )
                .await
        };
        let published = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            publisher
                .publisher()
                .publish(
                    NAMESPACE.to_string(),
                    TRACK.to_string(),
                    PublishOption::default(),
                )
                .await
        };
        let (subscribed, published) = tokio::join!(subscribed, published);

        // Assert
        assert!(published.is_ok(), "{:?}", published.err());
        assert!(subscribed.is_ok(), "{:?}", subscribed.err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_relay_cap_ends_the_hold_with_timeout() {
        // Arrange: the relay holds 200 ms whatever the subscriber asks for
        let relay = relay_capping(Duration::from_millis(200));
        let subscriber = connect_draft18_client(&relay).await;
        let started = Instant::now();

        // Act
        let subscribed = subscriber
            .subscriber()
            .subscribe(
                NAMESPACE.to_string(),
                TRACK.to_string(),
                awaiting_publisher(Duration::from_secs(5)),
            )
            .await;

        // Assert: §10.2.6 TIMEOUT once the capped wait expires
        assert!(rejected_as(&subscribed.err(), RequestErrorCode::Timeout));
        assert!(started.elapsed() >= Duration::from_millis(150));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_zero_rendezvous_timeout_is_refused_immediately() {
        // Arrange: the relay would hold 5 s
        let relay = relay_capping(Duration::from_secs(5));
        let subscriber = connect_draft18_client(&relay).await;
        let started = Instant::now();

        // Act
        let subscribed = subscriber
            .subscriber()
            .subscribe(
                NAMESPACE.to_string(),
                TRACK.to_string(),
                awaiting_publisher(Duration::ZERO),
            )
            .await;

        // Assert: §10.2.6 a value of 0 MUST answer DOES_NOT_EXIST at once
        assert!(rejected_as(
            &subscribed.err(),
            RequestErrorCode::TrackDoesNotExist
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_draft14_subscriber_is_refused_immediately() {
        // Arrange: draft-14 sends no RENDEZVOUS_TIMEOUT, so it asks for none
        let relay = spawn_relay_offering_with_rendezvous(
            app_token(Some(""), Some("")),
            Arc::new(NoopRelayRouteRegistry),
            &[moqt::Version::Draft18, moqt::Version::Draft14],
            Duration::from_secs(5),
        );
        let subscriber = connect_draft14_client(&relay).await;
        let started = Instant::now();

        // Act
        let subscribed = subscriber
            .subscriber()
            .subscribe(
                NAMESPACE.to_string(),
                TRACK.to_string(),
                awaiting_publisher(Duration::from_secs(5)),
            )
            .await;

        // Assert
        assert!(rejected_as(
            &subscribed.err(),
            RequestErrorCode::TrackDoesNotExist
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closing_the_session_ends_the_hold() {
        // Arrange
        let relay = relay_capping(Duration::from_secs(5));
        let subscriber = Arc::new(connect_draft18_client(&relay).await);
        let requesting = subscriber.clone();
        let waiting = tokio::spawn(async move {
            requesting
                .subscriber()
                .subscribe(
                    NAMESPACE.to_string(),
                    TRACK.to_string(),
                    awaiting_publisher(Duration::from_secs(5)),
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Act
        subscriber.close().await;

        // Assert: the SUBSCRIBE failed with the session, not after the timeout
        let started = Instant::now();
        let subscribed = tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .expect("the closed session should end the held SUBSCRIBE")
            .unwrap();
        assert!(subscribed.is_err());
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_joining_fetch_sent_during_the_hold_reads_the_current_group() {
        // Arrange: the publisher wrote its only object before it appears
        let relay = relay_capping(Duration::from_secs(5));
        let subscriber = connect_draft18_client(&relay).await;
        let origin = Origin::default();
        origin
            .ensure_track(NAMESPACE, TRACK, 0, Retention::NewestOnly)
            .await;
        origin
            .write_group(NAMESPACE, TRACK, bytes::Bytes::from_static(b"catalog"))
            .await
            .unwrap();

        // Act: the Joining FETCH is written right behind the held SUBSCRIBE
        let subscribed = async {
            subscriber
                .subscriber()
                .subscribe_current_group(
                    NAMESPACE.to_string(),
                    TRACK.to_string(),
                    awaiting_publisher(Duration::from_secs(5)),
                )
                .await
        };
        let published = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            TrackPublisher::serve(&relay, origin).await
        };
        let (subscribed, _publisher) = tokio::join!(subscribed, published);
        let (_subscription, mut reader) = subscribed.unwrap();

        // Assert: only the FETCH reads the object, as no live one follows
        let object = within(reader.next_object()).await.unwrap().unwrap();
        assert_eq!(&object.payload[..], b"catalog");
    }

    /// A client session of `workers` holding a SUBSCRIBE of a track nobody
    /// publishes for `rendezvous_timeout`, and the Request IDs of it and of a
    /// Joining FETCH of it sent before its answer.
    async fn joining_fetch_of_held_subscribe(
        workers: &RunningSessionWorkers,
        rendezvous_timeout: Duration,
    ) -> (ScriptedPeer, u64, u64) {
        let (new_session, peer) = ScriptedPeer::new_session(1);
        workers.repo.lock().await.add(new_session);
        let subscribe_id =
            peer.subscribe_awaiting(&TrackKey::new(NAMESPACE, TRACK), rendezvous_timeout);
        let fetch_id = peer.joining_fetch(subscribe_id);
        (peer, subscribe_id, fetch_id)
    }

    #[tokio::test(start_paused = true)]
    async fn a_joining_fetch_of_a_hold_that_times_out_is_refused_after_the_subscribe() {
        // Arrange
        let workers = RunningSessionWorkers::start();
        let (peer, subscribe_id, fetch_id) =
            joining_fetch_of_held_subscribe(&workers, Duration::from_millis(200)).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(peer.sent(), vec![]);

        // Act
        tokio::time::sleep(Duration::from_millis(500)).await;

        // Assert: draft-18 §10.12.2, the FETCH waited for the subscription,
        // which never became established
        assert_eq!(
            peer.sent(),
            vec![
                Sent::SubscribeError {
                    request_id: subscribe_id,
                    code: RequestErrorCode::Timeout,
                },
                Sent::FetchError {
                    request_id: fetch_id,
                    code: RequestErrorCode::InvalidJoiningRequestId,
                },
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_joining_fetch_of_an_unsubscribed_hold_is_refused() {
        // Arrange
        let workers = RunningSessionWorkers::start();
        let (peer, subscribe_id, fetch_id) =
            joining_fetch_of_held_subscribe(&workers, Duration::from_secs(10)).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(peer.sent(), vec![]);

        // Act
        peer.unsubscribe(subscribe_id);
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Assert
        assert_eq!(
            peer.sent(),
            vec![Sent::FetchError {
                request_id: fetch_id,
                code: RequestErrorCode::InvalidJoiningRequestId,
            }]
        );
    }
}

#[cfg(test)]
mod prefix_matching_tests {
    use moqt::{
        publish::{Origin, Retention},
        subscribe::SubscribeOption,
    };

    use crate::modules::{
        auth::test_support::{app_token, connect_client, spawn_relay_and_connect_client},
        test_support::{
            relay_clients::{NAMESPACE, TRACK, publish_namespace},
            within,
        },
    };

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_subscribe_reaches_the_publisher_of_a_namespace_prefix() {
        // Arrange: the publisher announces `NAMESPACE` and serves a track below it
        let track_namespace = format!("{NAMESPACE}/member");
        let (relay, subscriber) =
            spawn_relay_and_connect_client(app_token(Some(""), Some(""))).await;
        let publisher = connect_client(&relay).await;
        let origin = Origin::default();
        origin
            .ensure_track(&track_namespace, TRACK, 0, Retention::NewestOnly)
            .await;
        publish_namespace(&publisher, NAMESPACE).await;
        let serving = origin.clone();
        let _events = tokio::spawn(async move {
            while let Ok(event) = publisher.receive_event().await {
                serving.handle(event).await;
            }
        });

        // Act
        let mut subscribing = subscriber.subscriber();
        let subscribed = within(subscribing.subscribe(
            track_namespace,
            TRACK.to_string(),
            SubscribeOption::default(),
        ))
        .await;

        // Assert: draft-18 §9.5 Namespace Prefix Matching
        assert!(subscribed.is_ok(), "{:?}", subscribed.err());
    }
}

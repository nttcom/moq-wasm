use moqt::RequestErrorCode;
use std::{sync::Arc, time::Duration};

use tokio::sync::{Notify, watch};

use crate::modules::directory::track::{DownstreamSubscription, ResumeWait};
#[cfg(test)]
use crate::modules::test_support::track_steps::TrackStep;
use crate::modules::{
    control_plane::{relay_context::RelayContext, sequences::new_group_request::NewGroupRequest},
    data_plane::cache::{store::TrackCacheStore, track_cache::TrackCache},
    directory::{
        RendezvousWaiter, ResumeDemand, TrackEntry, TrackLookup, TrackReservation,
        publisher_search::{CreationFailure, CreationState},
        track::TrackState,
    },
    domain::{
        delivery_control::DeliveryControl, session_id::SessionId, session_peer::SessionPeer,
        track_key::TrackKey,
    },
    session::{handler::subscribe::SubscribeHandler, session_event::SessionEvent},
};

use moqt::object::{ContentExists, Location};

#[cfg(test)]
mod own_publisher_tests;
pub(crate) mod pending_producer_task;
mod rendezvous;
pub(crate) mod track_creation_task;

use self::{rendezvous::wait_for_publisher, track_creation_task::TrackCreationTask};

pub(crate) struct Subscribe;

pub(crate) const UPSTREAM_ATTEMPTS: usize = 3;

enum Acceptance {
    Answered,
    UpstreamGone,
}

/// The Largest Location of the track: what every publisher reported or the
/// relay received, whether the cache still holds it or not.
pub(super) fn largest_known(
    cache_store: &TrackCacheStore,
    track_key: &TrackKey,
) -> Option<Location> {
    cache_store
        .get(track_key)
        .and_then(|cache| cache.largest_known())
}

/// draft-18 §2.4.2: once latched, the whole track is malformed.
pub(super) fn is_latched_malformed(cache_store: &TrackCacheStore, track_key: &TrackKey) -> bool {
    cache_store
        .get(track_key)
        .is_some_and(|cache| cache.is_malformed())
}

/// Whether a SUBSCRIBE can be served now rather than held for a publisher:
/// the track is latched malformed or already has a producer serving the
/// requester (draft-18 §10.2.6 holds only a track with no current publisher).
fn is_served_now(ctx: &RelayContext, track_key: &TrackKey, requester: SessionPeer) -> bool {
    is_latched_malformed(&ctx.cache_store, track_key)
        || ctx.directory.has_producer_serving(track_key, requester)
}

struct UpstreamTrackAccess {
    upstream_track: TrackState,
    reservation: TrackReservation,
}

/// When the relay took a SUBSCRIBE: what arrives afterwards is not before the
/// subscription, whatever it waits for.
pub(super) struct TakenAt {
    /// Held so that the cache is not removed, and numbered anew, meanwhile.
    cache: Option<Arc<TrackCache>>,
    arrival: u64,
}

impl TakenAt {
    pub(super) fn now(cache_store: &TrackCacheStore, track_key: &TrackKey) -> Self {
        let cache = cache_store.get(track_key);
        let arrival = cache.as_ref().map_or(0, |cache| cache.arrivals());
        Self { cache, arrival }
    }

    /// The Largest Object to tell, from the track as it is now.
    pub(super) fn largest(
        &self,
        cache_store: &TrackCacheStore,
        track_key: &TrackKey,
    ) -> Option<Location> {
        self.cache
            .clone()
            .or_else(|| cache_store.get(track_key))
            .and_then(|cache| cache.largest_before(self.arrival))
    }
}

struct SubscribeRequest {
    handler: Box<dyn SubscribeHandler>,
    requester: SessionPeer,
    acceptances_left: usize,
    taken_at: TakenAt,
}

impl SubscribeRequest {
    fn track_key(&self) -> TrackKey {
        TrackKey::new(
            self.handler.track_namespace().clone(),
            self.handler.track_name().clone(),
        )
    }
}

pub(crate) struct PendingSubscribe {
    request: SubscribeRequest,
    awaiting: Awaiting,
}

enum Awaiting {
    Publisher(RendezvousWaiter),
    Creation(TrackReservation),
    Resume(Box<(ResumeDemand, TrackReservation)>),
}

impl PendingSubscribe {
    pub(crate) fn request_id(&self) -> u64 {
        self.request.handler.subscribe_id()
    }

    pub(crate) async fn cancel(self, ctx: &RelayContext) {
        self.request.handler.cancelled();
        self.awaiting.release(ctx).await;
    }
}

impl Awaiting {
    async fn release(self, ctx: &RelayContext) {
        match self {
            Self::Publisher(_) => {}
            Self::Creation(reservation) => super::release_reservation(ctx, reservation).await,
            Self::Resume(held) => {
                let (demand, reservation) = *held;
                drop(demand);
                super::release_reservation(ctx, reservation).await;
            }
        }
    }
}

pub(crate) enum SubscribeWait {
    Publisher {
        ctx: RelayContext,
        track_key: TrackKey,
        requester: SessionPeer,
        timeout: Duration,
        wake: Arc<Notify>,
    },
    Creation(watch::Receiver<CreationState>),
    /// Each closes once the relay knows a resumed publisher's Largest Object,
    /// or the publisher left.
    Resume(Vec<ResumeWait>),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WaitEnd {
    PublisherAppeared,
    TimedOut,
    Creation,
    Resumed,
    Failed(CreationFailure),
}

impl SubscribeWait {
    pub(crate) async fn run(self) -> WaitEnd {
        match self {
            Self::Publisher {
                ctx,
                track_key,
                requester,
                timeout,
                wake,
            } => wait_for_publisher(&ctx, &track_key, requester, timeout, &wake).await,
            Self::Creation(mut creation) => {
                let state = creation
                    .wait_for(|state| *state != CreationState::Creating)
                    .await;
                match state.as_deref() {
                    Ok(CreationState::Failed(failure)) => WaitEnd::Failed(failure.clone()),
                    _ => WaitEnd::Creation,
                }
            }
            Self::Resume(waits) => {
                for (deadline, mut resume) in waits {
                    // Nothing is sent: the sender is dropped.
                    let _ = tokio::time::timeout_at(deadline, resume.changed()).await;
                }
                WaitEnd::Resumed
            }
        }
    }
}

pub(crate) enum SubscribeStep {
    Answered,
    Waiting(PendingSubscribe, Box<SubscribeWait>),
}

/// Whether a SUBSCRIBE may still be held for a paused publisher.
#[derive(Clone, Copy)]
enum Resume {
    Wanted,
    Done,
}

enum Lookup {
    Malformed,
    Found(UpstreamTrackAccess),
    Creating(TrackReservation, watch::Receiver<CreationState>),
}

/// Finds the track or starts its creation: the first SUBSCRIBE for a track
/// starts its upstream SUBSCRIBEs (`TrackCreationTask`), with its
/// `new_group_request` (draft-18 §10.2.13), and every SUBSCRIBE for it waits
/// for the first producer, or for the creation to fail (draft-14 §8.4).
fn look_up_track(
    ctx: &RelayContext,
    session_id: SessionId,
    requester: SessionPeer,
    track_key: &TrackKey,
    new_group_request: Option<u64>,
) -> Lookup {
    if is_latched_malformed(&ctx.cache_store, track_key) {
        return Lookup::Malformed;
    }
    match ctx
        .directory
        .track_or_begin_creation(track_key, session_id, requester)
    {
        TrackLookup::Ready(upstream_track, reservation) => Lookup::Found(UpstreamTrackAccess {
            upstream_track,
            reservation,
        }),
        TrackLookup::Creating(creation, reservation) => {
            tracing::debug!("another SUBSCRIBE is creating the track; waiting");
            Lookup::Creating(reservation, creation)
        }
        TrackLookup::Started(creation, reservation, lookup) => {
            let _task = TrackCreationTask::run(
                ctx.clone(),
                session_id,
                requester,
                reservation.entry().clone(),
                lookup,
                new_group_request,
            );
            Lookup::Creating(reservation, creation)
        }
    }
}

fn created_track(
    ctx: &RelayContext,
    reservation: TrackReservation,
) -> Result<UpstreamTrackAccess, TrackReservation> {
    let Some(upstream_track) = ctx.directory.entry_state(reservation.entry()) else {
        return Err(reservation);
    };
    Ok(UpstreamTrackAccess {
        upstream_track,
        reservation,
    })
}

impl Subscribe {
    pub(crate) async fn begin(
        &self,
        ctx: &RelayContext,
        session_id: SessionId,
        handler: Box<dyn SubscribeHandler>,
    ) -> SubscribeStep {
        tracing::debug!(
            session_id = %session_id,
            track_namespace = %handler.track_namespace(),
            track_name = %handler.track_name(),
            "SUBSCRIBE received"
        );
        let track_key = TrackKey::new(
            handler.track_namespace().clone(),
            handler.track_name().clone(),
        );
        let request = SubscribeRequest {
            taken_at: TakenAt::now(&ctx.cache_store, &track_key),
            requester: super::session_peer(session_id, &ctx.forwarder).await,
            handler,
            acceptances_left: UPSTREAM_ATTEMPTS,
        };
        let Some(timeout) = self.hold(ctx, &*request.handler) else {
            return self
                .serve(ctx, session_id, request, None, Resume::Wanted)
                .await;
        };
        if is_served_now(ctx, &track_key, request.requester) {
            return self
                .serve(ctx, session_id, request, None, Resume::Wanted)
                .await;
        }
        let waiter = ctx.directory.register_rendezvous_waiter(
            session_id,
            request.handler.subscribe_id(),
            track_key.clone(),
            request.requester,
        );
        tracing::debug!(
            session_id = %session_id,
            request_id = request.handler.subscribe_id(),
            track_namespace = %track_key.track_namespace,
            track_name = %track_key.track_name,
            timeout_ms = timeout.as_millis(),
            "holding SUBSCRIBE for a publisher"
        );
        let wait = SubscribeWait::Publisher {
            ctx: ctx.clone(),
            track_key,
            requester: request.requester,
            timeout,
            wake: waiter.wake(),
        };
        SubscribeStep::Waiting(
            PendingSubscribe {
                request,
                awaiting: Awaiting::Publisher(waiter),
            },
            Box::new(wait),
        )
    }

    pub(crate) async fn resume(
        &self,
        ctx: &RelayContext,
        session_id: SessionId,
        pending: PendingSubscribe,
        end: WaitEnd,
    ) -> SubscribeStep {
        let PendingSubscribe { request, awaiting } = pending;
        match (awaiting, end) {
            (Awaiting::Publisher(waiter), WaitEnd::PublisherAppeared) => {
                drop(waiter);
                self.serve(ctx, session_id, request, None, Resume::Wanted)
                    .await
            }
            (Awaiting::Publisher(_), WaitEnd::TimedOut) => {
                self.timeout(session_id, &*request.handler).await;
                SubscribeStep::Answered
            }
            (Awaiting::Creation(track), WaitEnd::Creation) => {
                self.creation_ended(ctx, session_id, request, track).await
            }
            (Awaiting::Resume(held), WaitEnd::Resumed) => {
                let (demand, reservation) = *held;
                self.serve_resumed(ctx, session_id, request, reservation, demand)
                    .await
            }
            (awaiting, WaitEnd::Failed(failure)) => {
                awaiting.release(ctx).await;
                self.refuse(session_id, &*request.handler, failure).await;
                SubscribeStep::Answered
            }
            // The worker resumes each SUBSCRIBE with the end of the wait
            // `SubscribeStep::Waiting` gave with it.
            _ => unreachable!("a SUBSCRIBE resumed with the end of another wait"),
        }
    }

    /// How long to hold the SUBSCRIBE for a publisher, capped at the relay's
    /// limit. `None` when RENDEZVOUS_TIMEOUT is 0 or absent (always absent on
    /// draft-14), which asks for an immediate answer (draft-18 §10.2.6).
    fn hold(&self, ctx: &RelayContext, handler: &dyn SubscribeHandler) -> Option<Duration> {
        let requested = handler.rendezvous_timeout()?;
        (!requested.is_zero()).then(|| requested.min(ctx.rendezvous_timeout))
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

    /// `demand` keeps the publishers sending until the subscription is
    /// registered as their consumer.
    async fn serve_resumed(
        &self,
        ctx: &RelayContext,
        session_id: SessionId,
        request: SubscribeRequest,
        reservation: TrackReservation,
        demand: ResumeDemand,
    ) -> SubscribeStep {
        let step = self
            .serve(ctx, session_id, request, Some(reservation), Resume::Done)
            .await;
        drop(demand);
        step
    }

    /// A `previous_reservation` is released after the lookup, so the lookup
    /// still sees a track kept up only by it for an in-flight exact-match
    /// upstream SUBSCRIBE.
    async fn serve(
        &self,
        ctx: &RelayContext,
        session_id: SessionId,
        mut request: SubscribeRequest,
        mut previous_reservation: Option<TrackReservation>,
        resume: Resume,
    ) -> SubscribeStep {
        let track_key = request.track_key();
        loop {
            let new_group_request = request.handler.new_group_request();
            let lookup = look_up_track(
                ctx,
                session_id,
                request.requester,
                &track_key,
                new_group_request,
            );
            if let Some(reservation) = previous_reservation.take() {
                super::release_reservation(ctx, reservation).await;
            }
            let access = match lookup {
                Lookup::Malformed => {
                    self.response_malformed(session_id, &*request.handler).await;
                    return SubscribeStep::Answered;
                }
                Lookup::Found(access) => access,
                Lookup::Creating(track, creation) => {
                    return SubscribeStep::Waiting(
                        PendingSubscribe {
                            request,
                            awaiting: Awaiting::Creation(track),
                        },
                        Box::new(SubscribeWait::Creation(creation)),
                    );
                }
            };
            // A SUBSCRIBE_OK sent before the paused publisher answers would
            // tell a Largest Object older than what it published meanwhile,
            // which is never sent live.
            if matches!(resume, Resume::Wanted)
                && request.handler.forward()
                && let Some((demand, resumes)) =
                    ctx.directory.demand_resume(&track_key, request.requester)
            {
                return SubscribeStep::Waiting(
                    PendingSubscribe {
                        request,
                        awaiting: Awaiting::Resume(Box::new((demand, access.reservation))),
                    },
                    Box::new(SubscribeWait::Resume(resumes)),
                );
            }
            if let Some(step) = self.accept(ctx, session_id, &mut request, access).await {
                return step;
            }
        }
    }

    async fn creation_ended(
        &self,
        ctx: &RelayContext,
        session_id: SessionId,
        mut request: SubscribeRequest,
        track: TrackReservation,
    ) -> SubscribeStep {
        let access = match created_track(ctx, track) {
            // A relay SUBSCRIBE is accepted only on a track a client feeds.
            Ok(access)
                if request.requester == SessionPeer::Client
                    || access.upstream_track.has_client_producer() =>
            {
                access
            }
            Ok(UpstreamTrackAccess { reservation, .. }) | Err(reservation) => {
                return self
                    .serve(ctx, session_id, request, Some(reservation), Resume::Wanted)
                    .await;
            }
        };
        match self.accept(ctx, session_id, &mut request, access).await {
            Some(step) => step,
            None => {
                self.serve(ctx, session_id, request, None, Resume::Wanted)
                    .await
            }
        }
    }

    async fn accept(
        &self,
        ctx: &RelayContext,
        session_id: SessionId,
        request: &mut SubscribeRequest,
        access: UpstreamTrackAccess,
    ) -> Option<SubscribeStep> {
        #[cfg(test)]
        ctx.directory.steps.before(TrackStep::Register).await;
        if let Some((publisher_session_id, upstream)) = access
            .upstream_track
            .producers
            .iter()
            .rev()
            .find(|(_, producer)| producer.peer == SessionPeer::Relay)
        {
            super::record_upstream_relay(
                &ctx.forwarder,
                *publisher_session_id,
                upstream.subscription.request_id(),
            )
            .await;
        }
        let largest = request
            .taken_at
            .largest(&ctx.cache_store, &access.reservation.entry().track_key);
        let acceptance = self
            .accept_downstream_subscription(
                ctx,
                session_id,
                request.requester,
                access.reservation.entry(),
                access.upstream_track,
                largest,
                &*request.handler,
            )
            .await;
        super::release_reservation(ctx, access.reservation).await;
        match acceptance {
            Acceptance::Answered => return Some(SubscribeStep::Answered),
            Acceptance::UpstreamGone => {}
        }
        request.acceptances_left -= 1;
        let handler = &*request.handler;
        if request.acceptances_left == 0 {
            self.response_track_gone(session_id, handler).await;
            return Some(SubscribeStep::Answered);
        }
        tracing::info!(
            request_id = handler.subscribe_id(),
            track_namespace = %handler.track_namespace(),
            track_name = %handler.track_name(),
            "upstream subscription ended before the downstream subscription was accepted; retrying"
        );
        None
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
        ctx: &RelayContext,
        session_id: SessionId,
        subscriber_peer: SessionPeer,
        entry: &TrackEntry,
        upstream_track: TrackState,
        largest_location: Option<moqt::object::Location>,
        handler: &dyn SubscribeHandler,
    ) -> Acceptance {
        let track_key = entry.track_key.clone();
        if is_latched_malformed(&ctx.cache_store, &track_key) {
            self.response_malformed(session_id, handler).await;
            return Acceptance::Answered;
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
            return Acceptance::Answered;
        }

        let subscriber_track_alias = handler.allocate_track_alias();

        let content_exists = largest_location.map_or(ContentExists::False, |location| {
            ContentExists::True { location }
        });

        let downstream_subscription = handler.to_downstream_subscription(subscriber_track_alias);
        let filter_type = downstream_subscription.filter_type();
        let Some(runner_signals) = ctx.directory.register_downstream_subscription(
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
            .with_delivery_timeout(handler.delivery_timeout_ms())
            .with_range_filters(handler.range_filters()),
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
        #[cfg(test)]
        ctx.directory.steps.before(TrackStep::Accept).await;
        if !super::start_egress(
            ctx,
            super::EgressRequest {
                subscriber_session_id: session_id,
                request_id: handler.subscribe_id(),
                track_key: track_key.clone(),
                downstream_subscription,
                ready_sender,
                runner_signals,
                subscribe_ok_receiver,
            },
        )
        .await
        {
            return Acceptance::Answered;
        }
        if ready_receiver.await.is_err() {
            tracing::debug!(
                request_id = handler.subscribe_id(),
                "downstream subscription removed before its egress runner became ready"
            );
            return Acceptance::UpstreamGone;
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
            super::remove_downstream_subscription(ctx, session_id, handler.subscribe_id()).await;
            return Acceptance::Answered;
        }
        tracing::info!(
            session_id = %session_id,
            request_id = handler.subscribe_id(),
            track_namespace = %track_key.track_namespace,
            track_name = %track_key.track_name,
            track_alias = subscriber_track_alias,
            "SUBSCRIBE accepted"
        );
        if let Some(fill) = handler.fill(largest_location) {
            let event = SessionEvent::FillRequested {
                track_key: track_key.clone(),
                fill,
            };
            ctx.forwarder
                .repository
                .lock()
                .await
                .send_event(session_id, event);
        }
        // Releases PUBLISH_DONE, after which the egress reports that it ended the
        // subscription: the worker must have the fill before that to cancel it.
        let _ = subscribe_ok_sender.send(());
        if let Some(new_group_request) = handler.new_group_request() {
            NewGroupRequest
                .handle(ctx, session_id, &track_key, new_group_request)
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

    async fn refuse(
        &self,
        session_id: SessionId,
        handler: &dyn SubscribeHandler,
        failure: CreationFailure,
    ) {
        if let Err(send_error) = self
            .response_error(session_id, handler, failure.code, failure.reason)
            .await
        {
            tracing::error!(
                request_id = handler.subscribe_id(),
                track_namespace = %handler.track_namespace(),
                track_name = %handler.track_name(),
                error = ?send_error,
                "failed to send SUBSCRIBE_ERROR"
            );
        }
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
            error_reason = %reason_phrase,
            "Sending `SUBSCRIBE_ERROR`"
        );
        handler.error(code, reason_phrase).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    };

    use moqt::subscribe::SubscribeOption;

    use super::*;
    use crate::modules::auth::test_support::{app_token, spawn_relay_and_connect_client};
    use crate::modules::auth::verified_token::VerifiedToken;
    use crate::modules::data_plane::cache::store::TrackCacheStore;
    use crate::modules::data_plane::cache::track_cache::{TrackCache, location};
    use crate::modules::domain::track_key::{TrackName, TrackNamespace};
    use crate::modules::session::session_repository::SessionRepository;
    use crate::modules::test_support::directory_fixtures::delivery_control;
    use crate::modules::test_support::directory_fixtures::downstream_subscription;
    use crate::modules::test_support::directory_fixtures::{
        PUBLISHER_SESSION, UPSTREAM_REQUEST_ID, producer, producer_with, register_downstream,
        table_with_upstream, track_key, upstream_carrying, upstream_track,
    };
    use crate::modules::test_support::mock_session::{
        MockSubscribeHandler, MockUpstreamSession, RecordedControlMessages,
        detached_session_repository, mock_session_answering_subscribe,
        mock_session_never_answering_subscribe, mock_session_refusing_subscribe,
        recorded_session_answering_subscribe, recorded_session_answering_subscribe_after,
        session_repository_with_session, session_repository_with_sessions,
        session_repository_with_upstream_session_and_mailbox, wait_until,
    };
    use crate::modules::test_support::ns;
    use crate::modules::test_support::relay_clients::{
        NAMESPACE, TRACK, TrackPublisher, subscribe_track,
    };
    use crate::modules::test_support::relay_harness::fixtures::cached_object::insert_closed_group;
    use crate::modules::test_support::relay_harness::fixtures::subscription::unknown_track_properties;
    use crate::modules::test_support::within;
    use crate::modules::{
        directory::{InMemoryLocalPubSubDirectory, track::SubscriptionInitiator},
        domain::session_peer::SessionPeer,
        namespace_registry::NamespaceRegistry,
    };

    fn relay_context(
        table: &Arc<InMemoryLocalPubSubDirectory>,
        repository: Arc<tokio::sync::Mutex<SessionRepository>>,
        cache_store: &Arc<TrackCacheStore>,
    ) -> RelayContext {
        RelayContext {
            directory: table.clone(),
            cache_store: cache_store.clone(),
            ..RelayContext::for_test(repository)
        }
    }

    async fn upstream_track_access(
        ctx: &RelayContext,
        session_id: SessionId,
        track_key: &TrackKey,
    ) -> Result<UpstreamTrackAccess, CreationFailure> {
        loop {
            match look_up_track(ctx, session_id, SessionPeer::Client, track_key, None) {
                Lookup::Malformed => {
                    return Err(CreationFailure {
                        code: RequestErrorCode::MalformedTrack,
                        reason: "malformed track".to_string(),
                    });
                }
                Lookup::Found(access) => return Ok(access),
                Lookup::Creating(track, creation) => {
                    if let WaitEnd::Failed(failure) = SubscribeWait::Creation(creation).run().await
                    {
                        return Err(failure);
                    }
                    if let Ok(access) = created_track(ctx, track) {
                        return Ok(access);
                    }
                }
            }
        }
    }

    async fn serve_to_answer(
        ctx: &RelayContext,
        session_id: SessionId,
        handler: Box<dyn SubscribeHandler>,
    ) {
        let mut step = Subscribe.begin(ctx, session_id, handler).await;
        while let SubscribeStep::Waiting(pending, wait) = step {
            let end = wait.run().await;
            step = Subscribe.resume(ctx, session_id, pending, end).await;
        }
    }

    fn namespaces_published_by(
        session_ids: impl IntoIterator<Item = SessionId>,
        track_namespace: &TrackNamespace,
    ) -> Arc<NamespaceRegistry> {
        let namespaces = Arc::new(NamespaceRegistry::default());
        for session_id in session_ids {
            namespaces
                .state()
                .publish(session_id, SessionPeer::Client, 0, track_namespace);
        }
        namespaces
    }

    fn append_one_object(cache: &TrackCache, group_id: u64) {
        insert_closed_group(cache, group_id, &[0]);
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
        let namespaces = namespaces_published_by([PUBLISHER_SESSION], &track_key.track_namespace);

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
        let ctx = RelayContext {
            namespaces,
            ..relay_context(&table, repository, &cache_store)
        };

        let mut largest_locations = Vec::new();
        for _ in 0..subscribe_count {
            let taken_at = TakenAt::now(&cache_store, &track_key);
            let Ok(_) = within(upstream_track_access(&ctx, SUBSCRIBER_SESSION, &track_key)).await
            else {
                panic!("upstream subscription should be created");
            };
            largest_locations.push(taken_at.largest(&cache_store, &track_key));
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
        let namespaces = namespaces_published_by(publisher_session_ids, &ns("ns"));
        let ctx = RelayContext {
            namespaces,
            ..relay_context(&table, repository, cache_store)
        };
        let created = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            upstream_track_access(&ctx, SUBSCRIBER_SESSION, &TrackKey::new(ns("ns"), "track")),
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
        let track_key = TrackKey::new(ns("ns"), "track");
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
            &TrackKey::new(ns("ns"), "track")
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
                    producer(SubscriptionInitiator::Publisher),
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
        let namespaces = namespaces_published_by([PUBLISHER_SESSION], &ns("ns"));
        let _ = table_cell.set(table.clone());
        let ctx = RelayContext {
            namespaces,
            ..relay_context(&table, repository, &Arc::new(TrackCacheStore::new()))
        };

        // Act
        let created = within(upstream_track_access(
            &ctx,
            2,
            &TrackKey::new(ns("ns"), "track"),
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
        assert!(
            table
                .track_state(&TrackKey::new(ns("ns"), "track"))
                .is_none()
        );
    }

    #[tokio::test]
    async fn burst_during_upstream_subscribe_does_not_shift_the_largest() {
        let cache_store = Arc::new(TrackCacheStore::new());
        let track_key = TrackKey::new(ns("ns"), "video");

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
        let track_key = TrackKey::new(ns("ns"), "catalog");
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
        let track_key = TrackKey::new(ns("ns"), "catalog");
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
            TrackKey::new(ns("ns"), "catalog"),
            moqt::object::ContentExists::True { location },
            false,
            2,
        )
        .await;

        // Assert: both the creating and the joining SUBSCRIBE take it
        assert_eq!(largest_locations, vec![Some(location), Some(location)]);
    }

    async fn subscribe_ok_content_exists(written: bool) -> ContentExists {
        let (relay, subscriber) =
            spawn_relay_and_connect_client(app_token(Some(""), Some(""))).await;
        let publisher = TrackPublisher::run(&relay).await;
        if written {
            let payload = bytes::Bytes::from_static(b"catalog");
            publisher
                .origin
                .write_group(&ns(NAMESPACE), &TrackName::from(TRACK), payload)
                .await
                .unwrap();
        }
        subscribe_track(&subscriber, SubscribeOption::default())
            .await
            .content_exists()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn subscribe_ok_reports_the_largest_location_of_the_track() {
        // Arrange / Act
        let empty_track = subscribe_ok_content_exists(false).await;
        let written_track = subscribe_ok_content_exists(true).await;

        // Assert
        assert_eq!(empty_track, ContentExists::False);
        assert_eq!(
            written_track,
            ContentExists::True {
                location: Location {
                    group_id: 0,
                    object_id: 0,
                },
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_subscribe_fill_is_queued_before_the_egress_may_end_the_subscription() {
        // Arrange: the publisher ends the track as SUBSCRIBE_OK is sent, and the repository
        // stays locked, so the worker's event cannot be queued yet
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer(SubscriptionInitiator::Subscriber),
        );
        let (repository, subscriber, mut mailbox_receiver) =
            session_repository_with_upstream_session_and_mailbox(2);
        let locked = Arc::new(std::sync::Mutex::new(None));
        let handler = MockSubscribeHandler {
            fill: Some(moqt::fetch::Fill {
                request_id: 100,
                start_location: location(0, 0),
                end_location: location(1, 0),
                subscriber_priority: 128,
                group_order: moqt::object::GroupOrder::Ascending,
                fill_timeout: None,
                range_filters: Default::default(),
            }),
            on_subscribe_ok: Some(Arc::new({
                let table = table.clone();
                let repository = repository.clone();
                let locked = locked.clone();
                move || {
                    *locked.lock().unwrap() = repository.clone().try_lock_owned().ok();
                    table.remove_upstream_track(&track_key());
                }
            })),
            ..MockSubscribeHandler::default()
        };
        let ctx = relay_context(&table, repository, &Arc::new(TrackCacheStore::new()));
        let entry = table.track_entry(&track_key()).unwrap();

        // Act: every other task runs as far as it can while the lock is held
        let accept = tokio::spawn(async move {
            Subscribe
                .accept_downstream_subscription(
                    &ctx,
                    2,
                    SessionPeer::Client,
                    &entry,
                    upstream_track(SubscriptionInitiator::Subscriber),
                    None,
                    &handler,
                )
                .await
        });
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let publish_dones_before_the_fill = subscriber.publish_dones().len();
        drop(
            locked
                .lock()
                .unwrap()
                .take()
                .expect("the repository was locked"),
        );
        within(accept).await.unwrap();

        // Assert: PUBLISH_DONE, and the end it reports to the worker, come after the fill
        assert_eq!(publish_dones_before_the_fill, 0);
        assert!(matches!(
            mailbox_receiver.try_recv(),
            Ok(SessionEvent::FillRequested { .. })
        ));
    }

    async fn accept_downstream(
        table: &Arc<InMemoryLocalPubSubDirectory>,
        handler: &MockSubscribeHandler,
    ) -> Acceptance {
        accept_downstream_with_cache(table, handler, &Arc::new(TrackCacheStore::new())).await
    }

    async fn accept_downstream_with_cache(
        table: &Arc<InMemoryLocalPubSubDirectory>,
        handler: &MockSubscribeHandler,
        cache_store: &Arc<TrackCacheStore>,
    ) -> Acceptance {
        let entry = table.track_entry(&track_key()).unwrap();
        accept_downstream_on(&entry, table, handler, cache_store).await
    }

    async fn accept_downstream_on(
        entry: &TrackEntry,
        table: &Arc<InMemoryLocalPubSubDirectory>,
        handler: &MockSubscribeHandler,
        cache_store: &Arc<TrackCacheStore>,
    ) -> Acceptance {
        let (repository, _subscriber, _mailbox_receiver) =
            session_repository_with_upstream_session_and_mailbox(2);
        Subscribe
            .accept_downstream_subscription(
                &relay_context(table, repository, cache_store),
                2,
                SessionPeer::Client,
                entry,
                upstream_track(SubscriptionInitiator::Subscriber),
                None,
                handler,
            )
            .await
    }

    #[tokio::test]
    async fn a_subscribe_to_a_latched_track_is_answered_malformed_track() {
        // Arrange
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer(SubscriptionInitiator::Subscriber),
        );
        let cache_store = Arc::new(TrackCacheStore::new());
        cache_store.get_or_create(&track_key()).mark_malformed();
        let handler = MockSubscribeHandler::default();

        // Act
        let acceptance = accept_downstream_with_cache(&table, &handler, &cache_store).await;

        // Assert: draft-18 §2.4.2, the track is malformed, not missing
        assert!(matches!(acceptance, Acceptance::Answered));
        assert_eq!(
            *handler.subscribe_errors.lock().unwrap(),
            vec![RequestErrorCode::MalformedTrack]
        );
        assert!(table.get_downstream_subscription(2, 0).is_none());
    }

    #[tokio::test]
    async fn a_subscribe_ok_that_cannot_be_encoded_leaves_no_downstream_subscription() {
        // Arrange
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer(SubscriptionInitiator::Subscriber),
        );
        let handler = MockSubscribeHandler {
            subscribe_ok_unencodable: true,
            ..MockSubscribeHandler::default()
        };

        // Act
        let acceptance = accept_downstream(&table, &handler).await;

        // Assert
        assert!(matches!(acceptance, Acceptance::Answered));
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
        let namespaces = namespaces_published_by([PUBLISHER_SESSION], &ns("ns"));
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
        serve_to_answer(
            &RelayContext {
                namespaces,
                ..relay_context(&table, repository, &cache_store)
            },
            2,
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

    #[tokio::test]
    async fn a_held_subscribe_whose_publisher_appeared_subscribes_upstream() {
        // Arrange: a SUBSCRIBE of client session 2 held for a publisher
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        let namespaces = namespaces_published_by([PUBLISHER_SESSION], &ns("ns"));
        let (publisher, recorded) = recorded_session_answering_subscribe(|| ContentExists::False);
        let repository = session_repository_with_sessions(
            vec![
                (PUBLISHER_SESSION, publisher),
                (
                    2,
                    Box::new(MockUpstreamSession::new(RecordedControlMessages::default())),
                ),
            ],
            VerifiedToken::full_access(),
        )
        .await;
        let ctx = RelayContext {
            namespaces,
            ..relay_context(&table, repository, &Arc::new(TrackCacheStore::new()))
        };
        let handler = MockSubscribeHandler {
            rendezvous_timeout: Some(std::time::Duration::from_secs(10)),
            ..MockSubscribeHandler::default()
        };
        let SubscribeStep::Waiting(pending, _wait) =
            Subscribe.begin(&ctx, 2, Box::new(handler.clone())).await
        else {
            panic!("the SUBSCRIBE should be held for a publisher");
        };
        assert_eq!(table.watched_namespaces(), [ns("ns")].into());

        // Act
        let step = Subscribe
            .resume(&ctx, 2, pending, WaitEnd::PublisherAppeared)
            .await;

        // Assert: the hold ended, and the SUBSCRIBE waits for its upstream
        assert!(matches!(step, SubscribeStep::Waiting(..)));
        assert!(table.watched_namespaces().is_empty());
        wait_until(|| recorded.subscribed_track_names() == ["track".to_string()])
            .await
            .expect("the track's publisher should be subscribed");
        assert_unanswered(&handler);
    }

    #[tokio::test]
    async fn a_cancelled_subscribe_lets_go_of_the_track_it_waited_for() {
        // Arrange: the SUBSCRIBE created the track and waits for its publisher's answer
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        let namespaces = namespaces_published_by([PUBLISHER_SESSION], &ns("ns"));
        let gate = Arc::new(tokio::sync::Notify::new());
        let (publisher, recorded) = recorded_session_answering_subscribe_after(gate.clone());
        let repository = session_repository_with_sessions(
            vec![(PUBLISHER_SESSION, publisher)],
            VerifiedToken::full_access(),
        )
        .await;
        let ctx = RelayContext {
            namespaces,
            ..relay_context(&table, repository, &Arc::new(TrackCacheStore::new()))
        };
        let handler = MockSubscribeHandler::default();
        let SubscribeStep::Waiting(pending, _wait) =
            Subscribe.begin(&ctx, 2, Box::new(handler.clone())).await
        else {
            panic!("the SUBSCRIBE should wait for the track's creation");
        };
        wait_until(|| !recorded.subscribed_track_names().is_empty())
            .await
            .unwrap();

        // Act
        pending.cancel(&ctx).await;
        gate.notify_one();

        // Assert: the track is gone, and its late upstream subscription is unsubscribed
        assert!(handler.cancelled.load(Ordering::SeqCst));
        assert_unanswered(&handler);
        assert!(!table.has_track(&track_key()));
        wait_until(|| !recorded.unsubscribed_request_ids().is_empty())
            .await
            .expect("the upstream subscription nobody wants should be unsubscribed");
    }

    fn assert_unanswered(handler: &MockSubscribeHandler) {
        assert!(handler.subscribe_errors.lock().unwrap().is_empty());
        assert_eq!(handler.subscribe_oks.lock().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn upstream_removed_before_registration_leaves_the_subscribe_unanswered() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let table = Arc::new(table);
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
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer_with(upstream_carrying(track_properties.clone())),
        );
        let handler = MockSubscribeHandler::default();

        // Act
        Subscribe
            .accept_downstream_subscription(
                &relay_context(
                    &table,
                    session_repository_with_session(
                        2,
                        Box::new(MockUpstreamSession::new(RecordedControlMessages::default())),
                        VerifiedToken::full_access(),
                    )
                    .await,
                    &Arc::new(TrackCacheStore::new()),
                ),
                2,
                SessionPeer::Client,
                &table.track_entry(&track_key()).unwrap(),
                table.track_state(&track_key()).unwrap(),
                None,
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
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer(SubscriptionInitiator::Subscriber),
        );
        let handler = MockSubscribeHandler {
            understands_track_properties: false,
            ..Default::default()
        };

        // Act
        let acceptance = accept_downstream(&table, &handler).await;

        // Assert: draft-18 §2.5.1; nothing is registered for it
        assert!(matches!(acceptance, Acceptance::Answered));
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
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer(SubscriptionInitiator::Subscriber),
        );

        // Act
        let acceptance = Subscribe
            .accept_downstream_subscription(
                &relay_context(
                    &table,
                    Arc::new(tokio::sync::Mutex::new(detached_session_repository())),
                    &Arc::new(TrackCacheStore::new()),
                ),
                2,
                SessionPeer::Client,
                &table.track_entry(&track_key()).unwrap(),
                upstream_track(SubscriptionInitiator::Subscriber),
                None,
                &MockSubscribeHandler::default(),
            )
            .await;

        // Assert
        assert!(matches!(acceptance, Acceptance::Answered));
        assert!(table.downstream_subscription_states().is_empty());
    }

    #[tokio::test]
    async fn a_subscribe_with_forward_off_registers_its_downstream_subscription_with_forward_off() {
        // Arrange
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer(SubscriptionInitiator::Subscriber),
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
        let namespaces = namespaces_published_by([PUBLISHER_SESSION], &ns("ns"));
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer(SubscriptionInitiator::Subscriber),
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
        serve_to_answer(
            &RelayContext {
                namespaces,
                ..relay_context(&table, repository, &Arc::new(TrackCacheStore::new()))
            },
            SUBSCRIBER_SESSION,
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
    use crate::modules::domain::track_key::TrackName;
    use crate::modules::test_support::ns;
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
                .publish(ns(NAMESPACE), TrackName::from(TRACK), option),
        )
        .await
        .unwrap();

        // Act
        let subscribed = within(subscriber.subscriber().subscribe(
            ns(NAMESPACE),
            TrackName::from(TRACK),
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
    use crate::modules::domain::track_key::TrackName;
    use crate::modules::test_support::ns;
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use moqt::{
        RequestErrorCode, RequestFailure,
        publish::{OriginalPublisher, PublishOption, Retention},
        subscribe::SubscribeOption,
    };

    use crate::modules::{
        auth::test_support::{
            RunningRelay, app_token, connect_draft14_client, connect_draft18_client,
            spawn_relay_offering_with_rendezvous,
        },
        cascading::route_registry::NoopRelayRouteRegistry,
        domain::{session_peer::SessionPeer, track_key::TrackKey},
        test_support::{
            relay_clients::{NAMESPACE, TRACK, TrackPublisher},
            running_session_workers::RunningSessionWorkers,
            scripted_session::{ScriptedPeer, Sent, SubscribeAnswer},
            settle,
            track_steps::TrackStep,
            within,
        },
    };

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
                    ns(NAMESPACE),
                    TrackName::from(TRACK),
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
                    ns(NAMESPACE),
                    TrackName::from(TRACK),
                    awaiting_publisher(Duration::from_secs(5)),
                )
                .await
        };
        let published = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            publisher
                .publisher()
                .publish(
                    ns(NAMESPACE),
                    TrackName::from(TRACK),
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
                ns(NAMESPACE),
                TrackName::from(TRACK),
                awaiting_publisher(Duration::from_secs(5)),
            )
            .await;

        // Assert: §10.2.6 TIMEOUT once the capped wait expires
        assert!(rejected_as(&subscribed.err(), RequestErrorCode::Timeout));
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(150));
        assert!(waited < Duration::from_secs(5));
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
                ns(NAMESPACE),
                TrackName::from(TRACK),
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
                ns(NAMESPACE),
                TrackName::from(TRACK),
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
                    ns(NAMESPACE),
                    TrackName::from(TRACK),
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
        origin
            .write_group(
                &ns(NAMESPACE),
                &TrackName::from(TRACK),
                bytes::Bytes::from_static(b"catalog"),
            )
            .await
            .unwrap();

        // Act: the Joining FETCH is written right behind the held SUBSCRIBE
        let subscribed = async {
            subscriber
                .subscriber()
                .subscribe_current_group(
                    ns(NAMESPACE),
                    TrackName::from(TRACK),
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

    async fn joining_fetch_of_held_subscribe(
        workers: &RunningSessionWorkers,
        rendezvous_timeout: Duration,
    ) -> (ScriptedPeer, u64, u64) {
        let peer = workers.connect(1).await;
        let subscribe_id =
            peer.subscribe_awaiting(&TrackKey::new(ns(NAMESPACE), TRACK), rendezvous_timeout);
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

    #[tokio::test(start_paused = true)]
    async fn a_rendezvous_subscribe_of_a_track_the_relay_serves_is_accepted() {
        // Arrange: the relay serves room/video through its upstream SUBSCRIBE,
        // and the publisher withdraws only its PUBLISH_NAMESPACE
        let workers = RunningSessionWorkers::start();
        let publisher = workers.connect(1).await;
        let first_subscriber = workers.connect(2).await;
        let rendezvous_subscriber = workers.connect(3).await;
        let track_key = TrackKey::new(ns("room"), "video");
        publisher.publish_namespace("room");
        settle().await;
        first_subscriber.subscribe(&track_key);
        settle().await;
        let upstream = publisher.pending_subscribes()[0];
        publisher.answer_subscribe(upstream, SubscribeAnswer::Accept);
        settle().await;
        publisher.publish_namespace_done("room", None);
        settle().await;

        // Act
        let request_id =
            rendezvous_subscriber.subscribe_awaiting(&track_key, Duration::from_secs(5));
        settle().await;

        // Assert: draft-18 §10.2.6 holds only a track with no current publisher
        assert_eq!(
            rendezvous_subscriber.sent(),
            vec![Sent::SubscribeOk { request_id }]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_rendezvous_subscribe_of_a_latched_malformed_track_is_answered_malformed_track() {
        // Arrange
        let workers = RunningSessionWorkers::start();
        let track_key = TrackKey::new(ns("room"), "video");
        workers
            .cache_store
            .get_or_create(&track_key)
            .mark_malformed();
        let subscriber = workers.connect(1).await;

        // Act
        let request_id = subscriber.subscribe_awaiting(&track_key, Duration::from_secs(5));
        settle().await;

        // Assert: draft-18 §2.4.2, the latch answers without a hold
        assert_eq!(
            subscriber.sent(),
            vec![Sent::SubscribeError {
                request_id,
                code: RequestErrorCode::MalformedTrack,
            }]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_rendezvous_subscribe_of_a_track_whose_publisher_ended_waits_for_the_next_one() {
        // Arrange: PUBLISH_DONE counts a stream that never arrives, so the relay
        // still keeps the producer for a while
        let workers = RunningSessionWorkers::start();
        let publisher = workers.connect(1).await;
        let first = workers.connect(2).await;
        let second = workers.connect(3).await;
        let track = TrackKey::new(ns("ns"), "track");
        publisher.publish_namespace("ns");
        settle().await;
        first.subscribe(&track);
        settle().await;
        let [upstream] = publisher.pending_subscribes()[..] else {
            panic!("expected one SUBSCRIBE");
        };
        publisher.answer_subscribe(upstream, SubscribeAnswer::Accept);
        settle().await;

        publisher.publish_done_counting(upstream, 1);
        publisher.publish_namespace_done("ns", None);
        tokio::time::sleep(Duration::from_secs(5)).await;

        // Act
        let waiting = second.subscribe_awaiting(&track, Duration::from_secs(30));
        settle().await;
        tokio::time::sleep(Duration::from_secs(7)).await;
        let returned = workers.connect(4).await;
        returned.publish(&track);
        settle().await;

        // Assert: draft-18 §10.2.6
        assert_eq!(
            second.sent(),
            vec![Sent::SubscribeOk {
                request_id: waiting
            }]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_producer_whose_publish_done_waits_for_its_subscribers_ends_no_rendezvous_hold() {
        // Arrange: PUBLISH_DONE overtakes the producer's registration, and the
        // track keeps it until the first subscriber is registered
        let workers = RunningSessionWorkers::start();
        let publisher = workers.connect(1).await;
        let first = workers.connect(2).await;
        let track = TrackKey::new(ns("ns"), "track");
        publisher.publish_namespace("ns");
        settle().await;
        first.subscribe(&track);
        settle().await;
        let [upstream] = publisher.pending_subscribes()[..] else {
            panic!("expected one SUBSCRIBE");
        };

        workers.local_pub_sub_directory.steps.hold();
        publisher.answer_subscribe(upstream, SubscribeAnswer::Accept);
        settle().await;
        let ingest_task = workers
            .local_pub_sub_directory
            .steps
            .held()
            .into_iter()
            .find_map(|(id, step)| matches!(step, TrackStep::TaskIngest).then_some(id))
            .expect("PendingProducerTask should pause at TaskIngest");

        publisher.publish_done(upstream);
        publisher.publish_namespace_done("ns", None);
        settle().await;

        workers.local_pub_sub_directory.steps.release(ingest_task);
        settle().await;

        // Act
        let served = workers
            .local_pub_sub_directory
            .has_producer_serving(&track, SessionPeer::Client);

        // Assert: draft-18 §10.2.6 asks for a current publisher
        assert!(workers.local_pub_sub_directory.has_track(&track));
        assert!(!served);
    }

    #[tokio::test(start_paused = true)]
    async fn a_producer_joining_the_track_ends_a_rendezvous_hold() {
        // Arrange: the track's creation is in flight and its namespace withdrawn
        let workers = RunningSessionWorkers::start();
        let publisher = workers.connect(1).await;
        let first_subscriber = workers.connect(2).await;
        let rendezvous_subscriber = workers.connect(3).await;
        let track_key = TrackKey::new(ns("room"), "video");
        publisher.publish_namespace("room");
        settle().await;
        first_subscriber.subscribe(&track_key);
        settle().await;
        let upstream = publisher.pending_subscribes()[0];
        publisher.publish_namespace_done("room", None);
        settle().await;
        let request_id =
            rendezvous_subscriber.subscribe_awaiting(&track_key, Duration::from_secs(5));
        settle().await;
        assert_eq!(rendezvous_subscriber.sent(), vec![]);

        // Act: the publisher answers the relay's upstream SUBSCRIBE
        publisher.answer_subscribe(upstream, SubscribeAnswer::Accept);
        settle().await;

        // Assert: the new producer serves the held SUBSCRIBE
        assert_eq!(
            rendezvous_subscriber.sent(),
            vec![Sent::SubscribeOk { request_id }]
        );
    }
}

#[cfg(test)]
mod prefix_matching_tests {
    use crate::modules::domain::track_key::TrackName;
    use crate::modules::test_support::ns;
    use moqt::{
        publish::{OriginalPublisher, Retention},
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
        let origin = OriginalPublisher::default();
        origin
            .ensure_track(
                &ns(&track_namespace),
                &TrackName::from(TRACK),
                0,
                Retention::NewestOnly,
            )
            .await
            .unwrap();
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
            ns(&track_namespace),
            TrackName::from(TRACK),
            SubscribeOption::default(),
        ))
        .await;

        // Assert: draft-18 §9.5 Namespace Prefix Matching
        assert!(subscribed.is_ok(), "{:?}", subscribed.err());
    }
}

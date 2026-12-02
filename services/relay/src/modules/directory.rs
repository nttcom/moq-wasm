pub(crate) mod track;

use std::{
    collections::{BTreeSet, HashSet, btree_map},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use dashmap::{DashMap, Entry, OccupiedEntry, mapref::one::RefMut};
use moqt::{namespace::NamespaceInterest, object::Location};

use crate::modules::{
    data_plane::ingress::ingest_task::UpstreamEnd,
    directory::track::{
        Consumer, CreationFailure, CreationState, DownstreamSubscription, PendingProducersOutcome,
        Producer, ProducerState, ReleasedUpstreamSubscription, RemovedDownstreamSubscription,
        RemovedSessionSubscriptions, SubscriptionInitiator, Track, TrackState,
    },
    domain::{
        delivery_control::DeliveryControl,
        delivery_stats::DeliveryCounters,
        publish_done_reason::PublishDoneReason,
        runner_signals::DownstreamRunnerSignals,
        session_id::SessionId,
        session_peer::SessionPeer,
        track_key::{TrackKey, TrackNamespace, namespace_has_prefix},
    },
    namespace_registry::namespace_state::NamespaceSubscription,
    session::subscription::UpstreamSubscription,
};
use tokio::sync::{Notify, oneshot, watch};

/// One entry of `upstream_tracks`. A track removed and created again under
/// the same key is another entry, so whoever found the first one acts on
/// none of the second.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrackEntry {
    pub(crate) track_key: TrackKey,
    generation: u64,
}

/// What a SUBSCRIBE finds for its track. Each holds a `TrackReservation`,
/// so the track wants its producers for the caller already.
pub(crate) enum TrackLookup {
    /// Producers feed the track.
    Ready(TrackState, TrackReservation),
    /// Another SUBSCRIBE is creating the track; wait on its creation.
    Creating(watch::Receiver<CreationState>, TrackReservation),
    /// The caller is to create the track: resolve its publishers and send
    /// them SUBSCRIBE, or abandon the creation when there is none.
    Started(watch::Receiver<CreationState>, TrackReservation),
}

/// What `add_upstream_subscription_to_track` did with a producer.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ProducerJoin {
    Added,
    /// The entry is gone, the publisher already feeds it, or the track does
    /// not want it.
    NotTaken,
    /// The publisher ended the subscription with PUBLISH_DONE before it
    /// joined.
    Ended,
}

/// A forwarded PUBLISH between its send and its answer; dropping it lets the
/// track forward another PUBLISH to the session.
pub(crate) struct ForwardedPublish {
    directory: Arc<InMemoryLocalPubSubDirectory>,
    entry: TrackEntry,
    session_id: SessionId,
}

impl ForwardedPublish {
    pub(crate) fn entry(&self) -> &TrackEntry {
        &self.entry
    }
}

impl Drop for ForwardedPublish {
    fn drop(&mut self) {
        if let Some(mut track) = self.directory.track_mut(&self.entry) {
            track.end_forwarded_publish(self.session_id);
        }
    }
}

/// Keeps a track wanting its producers for a subscriber that found it and is
/// about to register its consumer. Released on drop, or by `release` for a
/// subscriber that registered no consumer.
pub(crate) struct TrackReservation {
    directory: Arc<InMemoryLocalPubSubDirectory>,
    entry: TrackEntry,
    peer: SessionPeer,
    released: bool,
}

impl TrackReservation {
    pub(crate) fn entry(&self) -> &TrackEntry {
        &self.entry
    }

    /// For a subscriber that keeps no consumer of the track: releases its
    /// reservation and the upstream subscriptions the track no longer wants,
    /// like `end_downstream_subscription`. The caller sends their
    /// UNSUBSCRIBEs. `None` when the entry is gone.
    pub(crate) fn release(mut self) -> Option<RemovedDownstreamSubscription> {
        self.released = true;
        let mut track = self.directory.occupied_track(&self.entry)?;
        track.get_mut().release_reservation(self.peer);
        Some(RemovedDownstreamSubscription {
            track_key: self.entry.track_key.clone(),
            released_upstream_subscriptions: self.directory.release_unwanted_producers(track),
        })
    }
}

impl Drop for TrackReservation {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        if let Some(mut track) = self.directory.track_mut(&self.entry) {
            track.release_reservation(self.peer);
        }
    }
}

/// A SUBSCRIBE held awaiting a publisher (draft-18 §10.2.6). Dropping it
/// unregisters it.
pub(crate) struct RendezvousWaiter {
    directory: Arc<InMemoryLocalPubSubDirectory>,
    key: (SessionId, u64),
    publisher_appeared: Arc<Notify>,
    /// Ends once the entry, holding its sender, is removed.
    cancelled: oneshot::Receiver<()>,
}

impl RendezvousWaiter {
    /// Waits for the next change of the hold: a publisher of the track's
    /// namespace or a PUBLISH of the track appeared since the last call, or
    /// the subscriber cancelled the SUBSCRIBE. The publisher may have left
    /// again, so the holder resolves the publishers before serving.
    pub(crate) async fn next_event(&mut self) -> RendezvousEvent {
        tokio::select! {
            biased;
            _ = &mut self.cancelled => RendezvousEvent::Cancelled,
            _ = self.publisher_appeared.notified() => RendezvousEvent::PublisherAppeared,
        }
    }

    pub(crate) fn is_cancelled(&mut self) -> bool {
        !matches!(
            self.cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        )
    }
}

pub(crate) enum RendezvousEvent {
    PublisherAppeared,
    /// The subscriber unsubscribed or its session left.
    Cancelled,
}

/// One entry of `rendezvous_waiters`.
struct RendezvousWaiterEntry {
    track_key: TrackKey,
    /// Whether the subscriber is a client, whose wait the route registry
    /// learns of (`watched_namespaces`).
    requester: SessionPeer,
    publisher_appeared: Arc<Notify>,
    /// Dropped with the entry, which cancels the waiter.
    _cancel: oneshot::Sender<()>,
}

impl Drop for RendezvousWaiter {
    fn drop(&mut self) {
        self.directory.rendezvous_waiters.remove(&self.key);
    }
}

pub(crate) struct DownstreamSubscriptionState {
    pub(crate) subscriber_session_id: SessionId,
    pub(crate) request_id: u64,
    pub(crate) track_key: TrackKey,
    pub(crate) delivery: DeliveryCounters,
}

pub(crate) struct InMemoryLocalPubSubDirectory {
    pub(crate) upstream_tracks: DashMap<TrackKey, Track>,
    next_track_generation: AtomicU64,
    /// The track of each consumer, keyed like `Track::consumers`. A track
    /// entry is locked before this index.
    consumer_tracks: DashMap<(SessionId, u64), TrackKey>,
    /// The SUBSCRIBEs held awaiting a publisher (draft-18 §10.2.6), by
    /// subscriber session and request.
    rendezvous_waiters: DashMap<(SessionId, u64), RendezvousWaiterEntry>,
    /// Unix milliseconds of the start of the drain.
    draining_since_ms: OnceLock<u64>,
}

impl InMemoryLocalPubSubDirectory {
    pub(crate) fn new() -> Self {
        Self {
            upstream_tracks: DashMap::new(),
            next_track_generation: AtomicU64::new(0),
            consumer_tracks: DashMap::new(),
            rendezvous_waiters: DashMap::new(),
            draining_since_ms: OnceLock::new(),
        }
    }

    fn new_track(&self, state: CreationState) -> Track {
        Track::new(
            state,
            self.next_track_generation.fetch_add(1, Ordering::Relaxed),
        )
    }

    fn entry_of(track_key: &TrackKey, track: &Track) -> TrackEntry {
        TrackEntry {
            track_key: track_key.clone(),
            generation: track.generation,
        }
    }

    /// `None` once the entry is gone, even when another one replaced it.
    fn track_mut(&self, entry: &TrackEntry) -> Option<RefMut<'_, TrackKey, Track>> {
        self.upstream_tracks
            .get_mut(&entry.track_key)
            .filter(|track| track.generation == entry.generation)
    }

    /// `track_mut` for a caller that may remove the entry.
    fn occupied_track(&self, entry: &TrackEntry) -> Option<OccupiedEntry<'_, TrackKey, Track>> {
        match self.upstream_tracks.entry(entry.track_key.clone()) {
            Entry::Occupied(track) if track.get().generation == entry.generation => Some(track),
            _ => None,
        }
    }

    /// draft-22 §6.6.1: a draining relay unsubscribes from its publishers once
    /// the downstream subscribers it sent GOAWAY to have left, which tells a
    /// publisher publishing on both relays that it can stop on this one
    /// (draft-22 §7.6.1).
    pub(crate) fn begin_draining(&self, now_ms: u64) {
        let _ = self.draining_since_ms.set(now_ms);
    }

    pub(crate) fn draining_since_ms(&self) -> Option<u64> {
        self.draining_since_ms.get().copied()
    }

    /// Wakes the SUBSCRIBEs held for a track in `track_namespace` or below it
    /// (a PUBLISH_NAMESPACE, draft-18 §9.5), or, when `track_name` is given,
    /// only for that exact track (a PUBLISH).
    pub(crate) fn note_publisher_appeared(&self, track_namespace: &str, track_name: Option<&str>) {
        for entry in self.rendezvous_waiters.iter() {
            let held = &entry.value().track_key;
            let matches = match track_name {
                None => namespace_has_prefix(&held.track_namespace, track_namespace),
                Some(track_name) => {
                    held.track_namespace == track_namespace && held.track_name == track_name
                }
            };
            if matches {
                // A stored permit wakes a holder that is resolving right now.
                entry.value().publisher_appeared.notify_one();
            }
        }
    }

    /// Registers a SUBSCRIBE of `track_key` held awaiting a publisher
    /// (draft-18 §10.2.6). Register before resolving the publishers, so that
    /// one appearing meanwhile wakes the waiter.
    pub(crate) fn register_rendezvous_waiter(
        self: &Arc<Self>,
        session_id: SessionId,
        request_id: u64,
        track_key: TrackKey,
        requester: SessionPeer,
    ) -> RendezvousWaiter {
        let (cancel, cancelled) = oneshot::channel();
        let publisher_appeared = Arc::new(Notify::new());
        self.rendezvous_waiters.insert(
            (session_id, request_id),
            RendezvousWaiterEntry {
                track_key,
                requester,
                publisher_appeared: publisher_appeared.clone(),
                _cancel: cancel,
            },
        );
        RendezvousWaiter {
            directory: self.clone(),
            key: (session_id, request_id),
            publisher_appeared,
            cancelled,
        }
    }

    pub(crate) fn is_rendezvous_held(&self, session_id: SessionId, request_id: u64) -> bool {
        self.rendezvous_waiters
            .contains_key(&(session_id, request_id))
    }

    /// Cancels the SUBSCRIBE's rendezvous hold, if it has one, so that its
    /// holder stops waiting. Returns whether it did.
    pub(crate) fn cancel_rendezvous_waiter(&self, session_id: SessionId, request_id: u64) -> bool {
        self.rendezvous_waiters
            .remove(&(session_id, request_id))
            .is_some()
    }

    pub(crate) fn release_unwatched_published_subscriptions(
        &self,
        publisher_session_id: SessionId,
    ) -> Vec<(TrackKey, ReleasedUpstreamSubscription)> {
        let mut released = Vec::new();
        for TrackEntry { track_key, .. } in self.tracks_fed_by(publisher_session_id) {
            let Entry::Occupied(mut entry) = self.upstream_tracks.entry(track_key.clone()) else {
                continue;
            };
            let track = entry.get_mut();
            if track.downstream_remains() {
                continue;
            }
            let btree_map::Entry::Occupied(producer) = track.producers.entry(publisher_session_id)
            else {
                continue;
            };
            if producer.get().state.initiator != SubscriptionInitiator::Publisher {
                continue;
            }
            let producer = producer.remove();
            if track.producers.is_empty() {
                entry.remove();
            }
            released.push((
                track_key,
                ReleasedUpstreamSubscription {
                    publisher_session_id,
                    subscription: producer.state.subscription,
                    initiator: SubscriptionInitiator::Publisher,
                },
            ));
        }
        released
    }

    #[tracing::instrument(
        level = "debug",
        name = "relay.local_pub_sub_directory.remove_session",
        skip_all,
        fields(session_id = %session_id)
    )]
    pub(crate) fn remove_session(&self, session_id: SessionId) -> RemovedSessionSubscriptions {
        self.rendezvous_waiters
            .retain(|(waiting_session_id, _), _| *waiting_session_id != session_id);
        let mut removed = RemovedSessionSubscriptions::default();

        let downstream_keys: Vec<_> = self
            .consumer_tracks
            .iter()
            .filter_map(|entry| (entry.key().0 == session_id).then_some(*entry.key()))
            .collect();
        for key in downstream_keys {
            if let Some(subscription) = self.remove_downstream_subscription(key.0, key.1) {
                removed.downstream_subscriptions.push(subscription);
            }
        }

        for TrackEntry { track_key, .. } in self.tracks_fed_by(session_id) {
            let Some(downstream_subscriptions) = self.end_publisher_subscription(
                &track_key,
                session_id,
                PublishDoneReason::publisher_session_closed(),
            ) else {
                continue;
            };
            removed.upstream_track_keys.push(track_key);
            removed
                .downstream_subscriptions
                .extend(downstream_subscriptions);
        }

        // The PUBLISHes that took the place of the relay's SUBSCRIBEs to the
        // session go unhandled now.
        let awaited: Vec<_> = self
            .upstream_tracks
            .iter()
            .filter(|track| track.awaits_publish_of(session_id))
            .map(|track| Self::entry_of(track.key(), &track))
            .collect();
        for entry in awaited {
            let Some(mut track) = self.occupied_track(&entry) else {
                continue;
            };
            if track.get_mut().end_publish_wait(session_id)
                && self.end_pending_producer(track, None)
            {
                removed.upstream_track_keys.push(entry.track_key);
            }
        }

        removed
    }

    /// The tracks under the prefix that a publisher feeds.
    pub(crate) fn published_tracks_under(&self, track_namespace_prefix: &str) -> Vec<TrackKey> {
        self.upstream_tracks
            .iter()
            .filter(|entry| {
                namespace_has_prefix(&entry.key().track_namespace, track_namespace_prefix)
                    && entry.value().publishers().next().is_some()
            })
            .map(|entry| entry.key().clone())
            .collect()
    }

    /// Whether the PUBLISH of the track goes to `session_id`'s namespace
    /// `subscription`: a client's subscription that asks for tracks, leaving
    /// out its session's own tracks (draft-18 §6.1) unless it echoes them
    /// (draft-14 §6.1). A relay gets namespaces only, whatever its draft-14
    /// SUBSCRIBE_NAMESPACE asks for; tracks reach it by their routes (split
    /// horizon).
    pub(crate) fn offers_track(
        &self,
        session_id: SessionId,
        subscription: &NamespaceSubscription,
        track_key: &TrackKey,
    ) -> bool {
        // draft-14 §6.1 echoes PUBLISH; only draft-14 asks for both.
        subscription.peer == SessionPeer::Client
            && subscription.interest.includes_tracks()
            && (subscription.interest == NamespaceInterest::NamespacesAndTracks
                || !self.publishes_track(session_id, track_key))
    }

    fn publishes_track(&self, session_id: SessionId, track_key: &TrackKey) -> bool {
        self.upstream_tracks.get(track_key).is_some_and(|track| {
            track
                .publishers()
                .any(|(publisher, _)| publisher == session_id)
        })
    }

    /// The client sessions that PUBLISH the track here.
    pub(crate) fn client_track_publishers(&self, track_key: &TrackKey) -> BTreeSet<SessionId> {
        self.upstream_tracks
            .get(track_key)
            .map(|track| {
                track
                    .publishers()
                    .filter(|(_, peer)| *peer == SessionPeer::Client)
                    .map(|(session_id, _)| session_id)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn tracks_wanting_publisher(
        &self,
        track_namespace: &str,
        publisher_peer: SessionPeer,
        publisher_session_id: Option<SessionId>,
    ) -> Vec<TrackEntry> {
        self.upstream_tracks
            .iter()
            .filter(|entry| {
                let track = entry.value();
                namespace_has_prefix(&entry.key().track_namespace, track_namespace)
                    && track.wants(publisher_peer)
                    && publisher_session_id
                        .is_none_or(|publisher| !track.producers.contains_key(&publisher))
            })
            .map(|entry| Self::entry_of(entry.key(), entry.value()))
            .collect()
    }

    /// The namespaces clients want tracks of: those of tracks with a client
    /// consumer and of client SUBSCRIBEs held awaiting a publisher.
    pub(crate) fn watched_namespaces(&self) -> HashSet<TrackNamespace> {
        self.upstream_tracks
            .iter()
            .filter(|entry| entry.value().has_client_consumer())
            .map(|entry| entry.key().track_namespace.clone())
            .chain(
                self.rendezvous_waiters
                    .iter()
                    .filter(|entry| entry.value().requester == SessionPeer::Client)
                    .map(|entry| entry.value().track_key.track_namespace.clone()),
            )
            .collect()
    }

    /// The tracks the session holds a producer of, whatever its initiator
    /// (PUBLISH or SUBSCRIBE).
    pub(crate) fn tracks_fed_by(&self, publisher_session_id: SessionId) -> Vec<TrackEntry> {
        self.upstream_tracks
            .iter()
            .filter(|entry| entry.value().producers.contains_key(&publisher_session_id))
            .map(|entry| Self::entry_of(entry.key(), entry.value()))
            .collect()
    }

    /// One entry per publisher feeding each track.
    pub(crate) fn active_upstream_tracks(&self) -> Vec<(SessionId, TrackKey)> {
        self.upstream_tracks
            .iter()
            .flat_map(|entry| {
                let track_key = entry.key().clone();
                entry
                    .value()
                    .producers
                    .keys()
                    .map(|publisher_session_id| (*publisher_session_id, track_key.clone()))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    pub(crate) fn downstream_subscription_states(&self) -> Vec<DownstreamSubscriptionState> {
        self.upstream_tracks
            .iter()
            .flat_map(|entry| {
                entry
                    .value()
                    .consumers
                    .iter()
                    .map(|((subscriber_session_id, request_id), consumer)| {
                        DownstreamSubscriptionState {
                            subscriber_session_id: *subscriber_session_id,
                            request_id: *request_id,
                            track_key: entry.key().clone(),
                            delivery: consumer.delivery_counters(),
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// While true, this relay owns the track's route.
    pub(crate) fn has_client_published_track(&self, track_key: &TrackKey) -> bool {
        self.upstream_tracks.get(track_key).is_some_and(|track| {
            track
                .publishers()
                .any(|(_, peer)| peer == SessionPeer::Client)
        })
    }

    pub(crate) fn has_track(&self, track_key: &TrackKey) -> bool {
        self.upstream_tracks.contains_key(track_key)
    }

    /// `None` for a track no producer feeds yet (see `TrackLookup`).
    pub(crate) fn track_state(&self, track_key: &TrackKey) -> Option<TrackState> {
        self.upstream_tracks
            .get(track_key)
            .filter(|entry| !entry.producers.is_empty())
            .map(|entry| entry.value().state())
    }

    #[cfg(test)]
    pub(crate) fn track_entry(&self, track_key: &TrackKey) -> Option<TrackEntry> {
        self.upstream_tracks
            .get(track_key)
            .map(|track| Self::entry_of(track_key, &track))
    }

    /// `track_state` of `entry`; `None` once it is gone.
    pub(crate) fn entry_state(&self, entry: &TrackEntry) -> Option<TrackState> {
        self.track_mut(entry)
            .filter(|track| !track.producers.is_empty())
            .map(|track| track.state())
    }

    /// Finds the track for a SUBSCRIBE from a `requester` peer, or starts its
    /// creation: the entry is inserted `Creating` so that the SUBSCRIBEs
    /// that follow wait for this one instead of subscribing upstream again.
    /// A `Started` creator counts as one pending producer and must call
    /// `pending_producer_ended` after sending its upstream SUBSCRIBEs.
    pub(crate) fn track_or_begin_creation(
        self: &Arc<Self>,
        track_key: &TrackKey,
        requester: SessionPeer,
    ) -> TrackLookup {
        let reservation = |track: &Track| TrackReservation {
            directory: self.clone(),
            entry: Self::entry_of(track_key, track),
            peer: requester,
            released: false,
        };
        match self.upstream_tracks.entry(track_key.clone()) {
            Entry::Occupied(mut entry) => {
                let track = entry.get_mut();
                track.reserve(requester);
                if track.producers.is_empty() {
                    TrackLookup::Creating(track.creation(), reservation(track))
                } else {
                    TrackLookup::Ready(track.state(), reservation(track))
                }
            }
            Entry::Vacant(entry) => {
                let mut track = self.new_track(CreationState::Creating);
                track.reserve(requester);
                track.add_pending_producers(1);
                let creation = track.creation();
                let reservation = reservation(&track);
                entry.insert(track);
                TrackLookup::Started(creation, reservation)
            }
        }
    }

    pub(crate) fn add_pending_producers(&self, entry: &TrackEntry, count: usize) {
        if let Some(mut track) = self.track_mut(entry) {
            track.add_pending_producers(count);
        }
    }

    /// See `Track::begin_upstream_subscribe`; false when the entry is gone.
    pub(crate) fn begin_upstream_subscribe(
        &self,
        entry: &TrackEntry,
        publisher_session_id: SessionId,
    ) -> bool {
        self.track_mut(entry)
            .is_some_and(|mut track| track.begin_upstream_subscribe(publisher_session_id))
    }

    pub(crate) fn end_upstream_subscribe(
        &self,
        entry: &TrackEntry,
        publisher_session_id: SessionId,
    ) {
        if let Some(mut track) = self.track_mut(entry) {
            track.end_upstream_subscribe(publisher_session_id);
        }
    }

    /// An upstream SUBSCRIBE for the track ended without a producer. Returns
    /// true when it ended a track its last producer left (see
    /// `Track::outlive_last_producer`); the caller then tells the cache its
    /// publisher left.
    pub(crate) fn pending_producer_ended(
        &self,
        entry: &TrackEntry,
        failure: Option<CreationFailure>,
    ) -> bool {
        let Some(track) = self.occupied_track(entry) else {
            return false;
        };
        self.end_pending_producer(track, failure)
    }

    fn end_pending_producer(
        &self,
        mut track: OccupiedEntry<'_, TrackKey, Track>,
        failure: Option<CreationFailure>,
    ) -> bool {
        match track.get_mut().pending_producer_ended(failure) {
            PendingProducersOutcome::Kept => false,
            PendingProducersOutcome::CreationFailed => {
                track.remove();
                false
            }
            PendingProducersOutcome::Ended(end) => {
                let track_key = track.key().clone();
                self.end_downstream_subscriptions(track.get_mut(), &track_key, end);
                track.remove();
                true
            }
        }
    }

    /// See `Track::take_by_publish`; false when the entry is gone.
    pub(crate) fn take_by_publish(
        &self,
        entry: &TrackEntry,
        publisher_session_id: SessionId,
    ) -> bool {
        self.track_mut(entry)
            .is_some_and(|mut track| track.take_by_publish(publisher_session_id))
    }

    /// See `Track::end_publish_wait`; false when the entry is gone.
    pub(crate) fn end_publish_wait(
        &self,
        entry: &TrackEntry,
        publisher_session_id: SessionId,
    ) -> bool {
        self.track_mut(entry)
            .is_some_and(|mut track| track.end_publish_wait(publisher_session_id))
    }

    /// The relay handled a PUBLISH of the track from `publisher_session_id`,
    /// whatever its outcome, which ends the pending producer of an upstream
    /// SUBSCRIBE whose place it took (`Track::publish_handled`). Returns
    /// true like `pending_producer_ended`.
    pub(crate) fn publish_handled(
        &self,
        publisher_session_id: SessionId,
        track_key: &TrackKey,
    ) -> bool {
        let Entry::Occupied(mut track) = self.upstream_tracks.entry(track_key.clone()) else {
            return false;
        };
        if !track.get_mut().publish_handled(publisher_session_id) {
            return false;
        }
        self.end_pending_producer(track, None)
    }

    /// The upstream subscriptions to send `new_group_request` on, for a
    /// track whose Largest Group is `largest_group`: those of its publishers
    /// with dynamic groups when its `NewGroupRequestGate` admits the request,
    /// which is then recorded as sent; none otherwise.
    pub(crate) fn admit_new_group_request(
        &self,
        track_key: &TrackKey,
        new_group_request: u64,
        largest_group: Option<u64>,
    ) -> Vec<(SessionId, UpstreamSubscription)> {
        let Some(mut track) = self.upstream_tracks.get_mut(track_key) else {
            return Vec::new();
        };
        let subscriptions = track.state().dynamic_group_subscriptions();
        if subscriptions.is_empty()
            || !track
                .new_group_requests
                .admit(new_group_request, largest_group)
        {
            return Vec::new();
        }
        subscriptions
    }

    /// Records the NEW_GROUP_REQUEST the upstream SUBSCRIBEs creating the
    /// track carry.
    pub(crate) fn record_new_group_request(&self, entry: &TrackEntry, new_group_request: u64) {
        if let Some(mut track) = self.track_mut(entry) {
            track
                .new_group_requests
                .record_in_subscribe(new_group_request);
        }
    }

    /// Records the Largest Group in the SUBSCRIBE_OK of an upstream SUBSCRIBE
    /// that carried a NEW_GROUP_REQUEST. Call it before the SUBSCRIBE_OK's
    /// producer is added, which lets the subscribers' requests through.
    pub(crate) fn new_group_request_subscribe_answered(
        &self,
        entry: &TrackEntry,
        largest_group: Option<u64>,
    ) {
        if let Some(mut track) = self.track_mut(entry) {
            track.new_group_requests.subscribe_answered(largest_group);
        }
    }

    fn with_consumer<T>(
        &self,
        downstream_session_id: SessionId,
        downstream_subscribe_id: u64,
        read: impl FnOnce(&Consumer) -> T,
    ) -> Option<T> {
        let key = (downstream_session_id, downstream_subscribe_id);
        let track_key = self.consumer_tracks.get(&key)?.clone();
        self.upstream_tracks
            .get(&track_key)?
            .consumers
            .get(&key)
            .map(read)
    }

    pub(crate) fn get_downstream_subscription(
        &self,
        downstream_session_id: SessionId,
        downstream_subscribe_id: u64,
    ) -> Option<DownstreamSubscription> {
        self.with_consumer(downstream_session_id, downstream_subscribe_id, |consumer| {
            consumer.subscription.clone()
        })
    }

    pub(crate) fn downstream_delivery_control(
        &self,
        downstream_session_id: SessionId,
        downstream_subscribe_id: u64,
    ) -> Option<DeliveryControl> {
        self.with_consumer(
            downstream_session_id,
            downstream_subscribe_id,
            Consumer::delivery_control,
        )
    }

    /// Marks a PUBLISH for the track as on its way to `session_id`, so no
    /// second one is sent meanwhile. `None` when the track is gone, the
    /// session already receives it, or a PUBLISH to it is already on its way.
    pub(crate) fn begin_forwarded_publish(
        self: &Arc<Self>,
        track_key: &TrackKey,
        session_id: SessionId,
    ) -> Option<ForwardedPublish> {
        let mut track = self.upstream_tracks.get_mut(track_key)?;
        let entry = Self::entry_of(track_key, &track);
        track
            .begin_forwarded_publish(session_id)
            .then(|| ForwardedPublish {
                directory: self.clone(),
                entry,
                session_id,
            })
    }

    /// Registers the producer of a PUBLISH and returns the Forward State it
    /// starts in, with the publisher's earlier PUBLISH producer it replaces.
    /// `None` when this relay's SUBSCRIBE to the same publisher already feeds
    /// the track: that producer stays and becomes initiator `Publisher`, and the
    /// PUBLISH's producer is dropped, stopping its ingest. Switching would cut
    /// the open group, since the publisher starts a PUBLISH at the next group.
    pub(crate) fn register_published_subscription(
        &self,
        track_key: TrackKey,
        publisher_session_id: SessionId,
        producer: Producer,
    ) -> Option<(bool, Option<Producer>)> {
        let mut track = self
            .upstream_tracks
            .entry(track_key.clone())
            .or_insert_with(|| self.new_track(CreationState::Created));
        let Some(subscribed) = track
            .producers
            .get_mut(&publisher_session_id)
            .filter(|kept| kept.state.initiator == SubscriptionInitiator::Subscriber)
        else {
            let joined = track.insert_producer(publisher_session_id, producer);
            drop(track);
            self.note_publisher_appeared(&track_key.track_namespace, Some(&track_key.track_name));
            return Some(joined);
        };
        subscribed.state.initiator = SubscriptionInitiator::Publisher;
        subscribed.state.on_demand = producer.state.on_demand;
        track.report_upstream_forward(&track_key);
        None
    }

    /// Inserts a producer of either initiator.
    #[cfg(test)]
    pub(crate) fn register_upstream_subscription(
        &self,
        track_key: TrackKey,
        publisher_session_id: SessionId,
        producer: Producer,
    ) -> (bool, Option<Producer>) {
        self.upstream_tracks
            .entry(track_key)
            .or_insert_with(|| self.new_track(CreationState::Created))
            .insert_producer(publisher_session_id, producer)
    }

    pub(crate) fn take_upstream_forward_update(
        &self,
        track_key: &TrackKey,
        publisher_session_id: SessionId,
    ) -> Option<(UpstreamSubscription, bool)> {
        self.upstream_tracks
            .get_mut(track_key)?
            .take_upstream_forward_update(publisher_session_id)
    }

    pub(crate) fn published_upstream_subscription(
        &self,
        track_key: &TrackKey,
        publisher_session_id: SessionId,
    ) -> Option<ProducerState> {
        self.upstream_tracks
            .get(track_key)?
            .producers
            .get(&publisher_session_id)
            .filter(|producer| producer.state.initiator == SubscriptionInitiator::Publisher)
            .map(|producer| producer.state.clone())
    }

    /// Whether `add_upstream_subscription_to_track` would take a producer
    /// from this publisher now.
    pub(crate) fn track_takes_publisher(
        &self,
        entry: &TrackEntry,
        publisher_session_id: SessionId,
        publisher_peer: SessionPeer,
    ) -> bool {
        self.track_mut(entry)
            .is_some_and(|track| track.takes(publisher_session_id, publisher_peer))
    }

    /// The first producer of a track being created completes the creation.
    /// A producer not added is dropped, which stops its ingest.
    pub(crate) fn add_upstream_subscription_to_track(
        &self,
        entry: &TrackEntry,
        publisher_session_id: SessionId,
        producer: Producer,
    ) -> ProducerJoin {
        let Some(mut track) = self.track_mut(entry) else {
            return ProducerJoin::NotTaken;
        };
        if track.upstream_subscription_has_ended(
            publisher_session_id,
            producer.state.subscription.request_id(),
        ) {
            return ProducerJoin::Ended;
        }
        if !track.takes(publisher_session_id, producer.state.peer) {
            return ProducerJoin::NotTaken;
        }
        track.producers.insert(publisher_session_id, producer);
        track.mark_created();
        ProducerJoin::Added
    }

    #[cfg(test)]
    pub(crate) fn has_upstream_subscription(
        &self,
        track_key: &TrackKey,
        publisher_session_id: SessionId,
        upstream_request_id: u64,
    ) -> bool {
        self.upstream_tracks.get(track_key).is_some_and(|track| {
            track
                .producers
                .get(&publisher_session_id)
                .is_some_and(|producer| {
                    producer.state.subscription.request_id() == upstream_request_id
                })
        })
    }

    /// Leaves the track's downstream registrations to their subscribers: a
    /// malformed track ends their runners on its own.
    pub(crate) fn remove_upstream_track(&self, track_key: &TrackKey) -> Vec<(SessionId, Producer)> {
        self.upstream_tracks
            .remove(track_key)
            .map(|(_, track)| track.producers.into_iter().collect())
            .unwrap_or_default()
    }

    /// Hands the PUBLISH_DONE `end` of the upstream subscription to its
    /// producer's ingest, which reads the streams still inbound before the
    /// subscription ends (see `IngestTask::end_upstream`). Returns `end` when
    /// no producer has the subscription or its ingest has finished: then
    /// `end_upstream_subscription` ends it at once.
    pub(crate) fn drain_upstream_subscription(
        &self,
        publisher_session_id: SessionId,
        upstream_request_id: u64,
        end: UpstreamEnd,
    ) -> Result<(), UpstreamEnd> {
        for mut track in self.upstream_tracks.iter_mut() {
            if let Some(producer) = track.producers.get_mut(&publisher_session_id)
                && producer.state.subscription.request_id() == upstream_request_id
            {
                return producer.ingest.end_upstream(end);
            }
        }
        Err(end)
    }

    pub(crate) fn end_upstream_subscription(
        &self,
        publisher_session_id: SessionId,
        upstream_request_id: u64,
        end: PublishDoneReason,
    ) -> Option<TrackKey> {
        let track_key = self
            .upstream_tracks
            .iter()
            .find(|entry| {
                entry
                    .value()
                    .producers
                    .get(&publisher_session_id)
                    .is_some_and(|producer| {
                        producer.state.subscription.request_id() == upstream_request_id
                    })
            })
            .map(|entry| entry.key().clone());
        let Some(track_key) = track_key else {
            // No producer has it yet: its SUBSCRIBE_OK may still be on its way
            // to `add_upstream_subscription_to_track`, so every track
            // subscribing to the publisher records the end.
            for mut track in self.upstream_tracks.iter_mut() {
                track.upstream_subscription_ended(publisher_session_id, upstream_request_id);
            }
            return None;
        };
        self.end_publisher_subscription(&track_key, publisher_session_id, end)?;
        Some(track_key)
    }

    /// The downstream subscriptions are swept while the track entry is still
    /// held, so a track recreated under the same key keeps its own.
    fn end_publisher_subscription(
        &self,
        track_key: &TrackKey,
        publisher_session_id: SessionId,
        end: PublishDoneReason,
    ) -> Option<Vec<RemovedDownstreamSubscription>> {
        let Entry::Occupied(mut track) = self.upstream_tracks.entry(track_key.clone()) else {
            return None;
        };
        track.get_mut().producers.remove(&publisher_session_id)?;
        if !track.get().producers.is_empty() || track.get_mut().outlive_last_producer(end.clone()) {
            return Some(Vec::new());
        }
        let removed = self.end_downstream_subscriptions(track.get_mut(), track_key, end);
        track.remove();
        Some(removed)
    }

    /// `entry` is the track entry the subscriber found; returns `None` when
    /// it is gone. The returned
    /// stop receiver resolves once the registration is removed, however that happens; the
    /// subscription's egress runner lives exactly until then.
    pub(crate) fn register_downstream_subscription(
        &self,
        entry: &TrackEntry,
        downstream_session_id: SessionId,
        downstream_subscribe_id: u64,
        subscriber_peer: SessionPeer,
        subscription: DownstreamSubscription,
        delivery_control: DeliveryControl,
    ) -> Option<DownstreamRunnerSignals> {
        // The track entry stays locked until the consumer is inserted: a
        // concurrent removal of the track either finds it or makes this
        // registration fail.
        let track_key = subscription.track_key.clone();
        let mut track = self.track_mut(entry)?;
        let (consumer, signals) = Consumer::new(subscription, subscriber_peer, delivery_control);
        let key = (downstream_session_id, downstream_subscribe_id);
        track.consumers.insert(key, consumer);
        track.report_upstream_forward(&track_key);
        self.consumer_tracks.insert(key, track_key);
        Some(signals)
    }

    /// Applies an update to the registration's delivery control (see
    /// `DeliveryControl::apply_update`). `told_largest` is the Largest
    /// Location the update's answer gave the subscriber, if it gave one; an
    /// update that turns Forward on makes it the Joining Location. Returns
    /// `false` when no such downstream subscription is registered.
    pub(crate) fn update_downstream_delivery(
        &self,
        downstream_session_id: SessionId,
        downstream_subscribe_id: u64,
        requested: DeliveryControl,
        told_largest: Option<Option<Location>>,
    ) -> bool {
        let key = (downstream_session_id, downstream_subscribe_id);
        let Some(track_key) = self.consumer_tracks.get(&key).map(|entry| entry.clone()) else {
            return false;
        };
        let Some(mut track) = self.upstream_tracks.get_mut(&track_key) else {
            return false;
        };
        let Some(consumer) = track.consumers.get_mut(&key) else {
            return false;
        };
        consumer.update_delivery(requested, told_largest);
        track.report_upstream_forward(&track_key);
        true
    }

    /// The last downstream subscriber leaving releases the track's
    /// SUBSCRIBE-initiated upstream subscriptions, and the last client
    /// subscriber leaving releases those from relays: a relay's upstream
    /// subscription only serves this relay's clients, so two relays feeding
    /// each other never keep a track alive between them. PUBLISH-initiated
    /// subscriptions stay until their publisher ends them, except while the
    /// relay drains, when the last downstream subscriber releases them too.
    /// Relay subscribers left on a track whose every upstream subscription
    /// was released end with TRACK_ENDED.
    pub(crate) fn remove_downstream_subscription(
        &self,
        downstream_session_id: SessionId,
        downstream_subscribe_id: u64,
    ) -> Option<RemovedDownstreamSubscription> {
        self.end_downstream_subscription(downstream_session_id, downstream_subscribe_id, None)
    }

    /// Removes the registration like `remove_downstream_subscription`; `end`,
    /// when given, goes to its egress runner, which answers it with
    /// PUBLISH_DONE once its streams are done. Without it the subscriber
    /// ended the subscription and no PUBLISH_DONE is sent.
    pub(crate) fn end_downstream_subscription(
        &self,
        downstream_session_id: SessionId,
        downstream_subscribe_id: u64,
        end: Option<PublishDoneReason>,
    ) -> Option<RemovedDownstreamSubscription> {
        let key = (downstream_session_id, downstream_subscribe_id);
        let track_key = self.consumer_tracks.get(&key)?.clone();
        let Entry::Occupied(mut entry) = self.upstream_tracks.entry(track_key.clone()) else {
            self.consumer_tracks.remove(&key);
            return None;
        };
        let track = entry.get_mut();
        // Dropping the consumer stops its runner without PUBLISH_DONE: the
        // subscriber ended the subscription (draft-14 §5.1).
        let removed_consumer = track.consumers.remove(&key);
        self.consumer_tracks.remove(&key);
        let removed_consumer = removed_consumer?;
        if let Some(end) = end {
            removed_consumer.end(end);
        }
        let released_upstream_subscriptions = self.release_unwanted_producers(entry);
        Some(RemovedDownstreamSubscription {
            track_key,
            released_upstream_subscriptions,
        })
    }

    /// Removes the producers the track no longer wants after a subscriber
    /// left and returns their upstream subscriptions to UNSUBSCRIBE. Ends and
    /// removes the track when no producer is left, unless its remaining
    /// subscribers wait for an upstream SUBSCRIBE in flight.
    fn release_unwanted_producers(
        &self,
        mut entry: OccupiedEntry<'_, TrackKey, Track>,
    ) -> Vec<ReleasedUpstreamSubscription> {
        let track_key = entry.key().clone();
        let track = entry.get_mut();
        let downstream_remains = track.downstream_remains();
        let client_remains = track.client_remains();
        let draining = self.draining_since_ms.get().is_some();
        let had_producers = !track.producers.is_empty();
        let mut released_upstream_subscriptions = Vec::new();
        if !client_remains {
            track.producers.retain(|publisher_session_id, producer| {
                let state = &producer.state;
                let released = match state.initiator {
                    SubscriptionInitiator::Subscriber => {
                        !downstream_remains || state.peer == SessionPeer::Relay
                    }
                    SubscriptionInitiator::Publisher => draining && !downstream_remains,
                };
                if released {
                    released_upstream_subscriptions.push(ReleasedUpstreamSubscription {
                        publisher_session_id: *publisher_session_id,
                        subscription: state.subscription.clone(),
                        initiator: state.initiator,
                    });
                }
                !released
            });
        }
        // With subscribers left, a track that had no producer already waits
        // (kept by `outlive_last_producer`); one that just lost its last
        // producer waits only while an upstream SUBSCRIBE is in flight.
        if !track.producers.is_empty() {
            track.report_upstream_forward(&track_key);
        } else if !(downstream_remains
            && (!had_producers
                || track.outlive_last_producer(PublishDoneReason::publisher_session_closed())))
        {
            self.end_downstream_subscriptions(
                track,
                &track_key,
                PublishDoneReason::publisher_session_closed(),
            );
            entry.remove();
        }
        released_upstream_subscriptions
    }

    /// Ends every consumer of `track`, whose last producer ended, with the
    /// PUBLISH_DONE reason `end`. The caller holds the track's entry.
    fn end_downstream_subscriptions(
        &self,
        track: &mut Track,
        track_key: &TrackKey,
        end: PublishDoneReason,
    ) -> Vec<RemovedDownstreamSubscription> {
        track
            .consumers
            .drain()
            .map(|(key, consumer)| {
                self.consumer_tracks.remove(&key);
                consumer.end(end.clone());
                RemovedDownstreamSubscription {
                    track_key: track_key.clone(),
                    released_upstream_subscriptions: Vec::new(),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    mod operation_sequences;
    mod rendezvous;

    use super::*;
    use crate::modules::data_plane::ingress::ingest_task::IngestTask;
    use crate::modules::session::session_event::SessionEvent;
    use crate::modules::test_support::directory_fixtures::{
        PUBLISHER_SESSION, UPSTREAM_REQUEST_ID, active_upstream, producer, producer_with,
        register_downstream, table_with_upstream, track_key, upstream_carrying,
    };
    use crate::modules::test_support::directory_fixtures::{
        delivery_control, downstream_subscription, namespaces_and_tracks,
    };
    use crate::modules::test_support::mock_session::runner_stopped;
    use crate::modules::test_support::relay_harness::fixtures::subscription::upstream_subscription;
    use tokio::sync::{mpsc, oneshot::error::TryRecvError};

    #[tokio::test]
    async fn an_on_demand_relay_publisher_is_forwarded_only_for_a_client_subscriber() {
        // Arrange: a relay takes the track in Forward State 1
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let published_by = |peer| {
            producer_with(ProducerState {
                peer,
                on_demand: true,
                ..active_upstream(SubscriptionInitiator::Publisher)
            })
        };
        register_downstream(
            &table,
            6,
            10,
            SessionPeer::Relay,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        );

        // Act
        let (relay_forward, _) = table.register_upstream_subscription(
            track_key.clone(),
            2,
            published_by(SessionPeer::Relay),
        );
        let (client_forward, _) = table.register_upstream_subscription(
            track_key.clone(),
            3,
            published_by(SessionPeer::Client),
        );

        // Assert: two relays feeding each other keep no track flowing between them
        assert!(!relay_forward);
        assert!(client_forward);
    }

    #[tokio::test]
    async fn a_forward_state_the_track_no_longer_belongs_in_is_reported_to_its_publisher() {
        // Arrange: a track published on demand that nobody takes
        let table = InMemoryLocalPubSubDirectory::new();
        let (mailbox_sender, mut mailbox_receiver) = mpsc::unbounded_channel();
        let published = Producer::new(
            ProducerState {
                on_demand: true,
                ..active_upstream(SubscriptionInitiator::Publisher)
            },
            IngestTask::idle_notifying(mailbox_sender),
        );
        table.register_upstream_subscription(track_key(), PUBLISHER_SESSION, published);

        // Act
        register_downstream(
            &table,
            100,
            10,
            SessionPeer::Client,
            downstream_subscription(track_key(), None),
            delivery_control(true),
        );
        let reported = mailbox_receiver.try_recv();
        let update = table.take_upstream_forward_update(&track_key(), PUBLISHER_SESSION);
        let repeated = table.take_upstream_forward_update(&track_key(), PUBLISHER_SESSION);

        // Assert: the update is taken once
        assert!(
            matches!(reported, Ok(SessionEvent::UpstreamForwardChanged(reported)) if reported == track_key())
        );
        assert!(matches!(update, Some((_, true))));
        assert!(repeated.is_none());
    }

    #[test]
    fn a_relay_namespace_subscription_is_offered_no_track() {
        // Arrange: a draft-14 SUBSCRIBE_NAMESPACE asks for namespaces and tracks
        let table = InMemoryLocalPubSubDirectory::new();

        // Act / Assert
        assert!(!table.offers_track(3, &namespaces_and_tracks(SessionPeer::Relay), &track_key()));
    }

    #[tokio::test]
    async fn a_track_is_gone_once_its_only_publisher_left() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);

        // Act
        table.remove_session(PUBLISHER_SESSION);

        // Assert
        assert!(!table.has_track(&track_key));
    }

    #[tokio::test]
    async fn published_tracks_match_the_prefix_field_by_field() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        for track_namespace in ["APP/site1/cam1", "APP/site10", "APP/site10/cam1"] {
            register_client_publish(&table, 1, &TrackKey::new(track_namespace, "video"));
        }

        // Act
        let matching = table.published_tracks_under("APP/site1");

        // Assert
        assert_eq!(matching, [TrackKey::new("APP/site1/cam1", "video")]);
    }

    #[tokio::test]
    async fn a_track_stays_client_published_while_another_client_publishes_it() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        let track_key = TrackKey::new("room/member", "video");
        register_client_publish(&table, 1, &track_key);
        register_client_publish(&table, 2, &track_key);
        register_relay_publish(&table, 3, &track_key);

        // Act
        table.remove_session(1);
        let after_one_client_left = table.has_client_published_track(&track_key);
        table.remove_session(2);
        let after_both_clients_left = table.has_client_published_track(&track_key);

        // Assert: the relay's PUBLISH does not count
        assert!(after_one_client_left);
        assert!(!after_both_clients_left);
    }

    #[tokio::test]
    async fn register_downstream_subscription_stores_the_subscription() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let largest = moqt::object::Location {
            group_id: 5,
            object_id: 3,
        };

        // Act
        let runner_signals = register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), Some(largest)),
            delivery_control(true),
        );

        // Assert
        assert!(runner_signals.is_some());
        assert_eq!(
            table.get_downstream_subscription(2, 100),
            Some(downstream_subscription(track_key, Some(largest)))
        );
    }

    #[tokio::test]
    async fn registered_subscription_starts_forwarding() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);

        // Act
        let signals = register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key, None),
            delivery_control(true),
        )
        .unwrap();

        // Assert
        assert!(signals.delivery_control_receiver.borrow().forward);
    }

    #[tokio::test]
    async fn forward_update_reaches_the_registered_runner() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let signals = register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key, None),
            delivery_control(true),
        )
        .unwrap();

        // Act
        let registered = table.update_downstream_delivery(2, 100, delivery_control(false), None);

        // Assert
        assert!(registered);
        assert!(!signals.delivery_control_receiver.borrow().forward);
    }

    #[tokio::test]
    async fn a_new_group_request_goes_only_to_publishers_with_dynamic_groups() {
        // Arrange: session 1 publishes without dynamic groups, session 2 with
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let without_dynamic_groups = table.admit_new_group_request(&track_key, 0, None);
        let mut properties = moqt::TrackProperties::default();
        properties.set_dynamic_groups(true);
        table.register_upstream_subscription(
            track_key.clone(),
            2,
            producer_with(upstream_carrying(properties)),
        );

        // Act
        let admitted = table.admit_new_group_request(&track_key, 0, None);

        // Assert: draft-18 §10.2.13
        assert!(without_dynamic_groups.is_empty());
        let publishers: Vec<SessionId> = admitted.iter().map(|(session, _)| *session).collect();
        assert_eq!(publishers, [2]);
    }

    #[tokio::test]
    async fn downstream_subscription_states_report_delivery() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let signals = register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap();
        signals.delivery_stats.record_stream_reset();

        // Act
        let states = table.downstream_subscription_states();

        // Assert
        let [state] = &states[..] else {
            panic!("expected one registration, got {}", states.len());
        };
        assert_eq!((state.subscriber_session_id, state.request_id), (2, 100));
        assert_eq!(state.track_key, track_key);
        assert_eq!(state.delivery.streams_reset, 1);
    }

    #[tokio::test]
    async fn active_upstream_tracks_lists_each_publisher_with_its_track() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);

        // Act
        let tracks = table.active_upstream_tracks();

        // Assert
        assert_eq!(tracks, vec![(PUBLISHER_SESSION, track_key)]);
    }

    #[tokio::test]
    async fn tracks_fed_by_lists_only_the_session_s_tracks() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);

        // Act / Assert
        assert_eq!(
            table
                .tracks_fed_by(PUBLISHER_SESSION)
                .into_iter()
                .map(|entry| entry.track_key)
                .collect::<Vec<_>>(),
            vec![track_key]
        );
        assert!(table.tracks_fed_by(PUBLISHER_SESSION + 1).is_empty());
    }

    #[tokio::test]
    async fn forward_update_for_an_unknown_subscription_is_reported() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let _signals = register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key, None),
            delivery_control(true),
        );

        // Act
        let registered = table.update_downstream_delivery(2, 101, delivery_control(false), None);

        // Assert
        assert!(!registered);
    }

    #[tokio::test]
    async fn publisher_disconnect_tells_the_runners_of_its_downstream_subscriptions_why() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let mut runner_stop_receiver = register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key, None),
            delivery_control(true),
        )
        .unwrap()
        .stop_receiver;

        // Act
        table.remove_session(1);

        // Assert
        assert_eq!(
            runner_stop_receiver.try_recv(),
            Ok(PublishDoneReason::publisher_session_closed())
        );
    }

    #[tokio::test]
    async fn subscriber_disconnect_after_malformed_cleanup_stops_its_runner() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let mut runner_stop_receiver = register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap()
        .stop_receiver;
        assert!(!table.remove_upstream_track(&track_key).is_empty());

        // Act
        table.remove_session(2);

        // Assert
        assert!(runner_stopped(&mut runner_stop_receiver));
        assert!(table.downstream_subscription_states().is_empty());
    }

    #[tokio::test]
    async fn registration_for_a_removed_upstream_yields_no_runner() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        table.remove_session(1);

        // Act
        let runner_signals = register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key, None),
            delivery_control(true),
        );

        // Assert
        assert!(runner_signals.is_none());
        assert!(table.downstream_subscription_states().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn registration_racing_publisher_removal_leaves_no_orphan() {
        for _ in 0..2000 {
            // Arrange
            let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
            let table = Arc::new(table);
            let barrier = Arc::new(tokio::sync::Barrier::new(2));

            // Act
            let register = tokio::spawn({
                let table = table.clone();
                let barrier = barrier.clone();
                async move {
                    barrier.wait().await;
                    register_downstream(
                        &table,
                        2,
                        100,
                        SessionPeer::Client,
                        downstream_subscription(track_key, None),
                        delivery_control(true),
                    )
                    .is_some()
                }
            });
            let remove = tokio::spawn({
                let table = table.clone();
                async move {
                    barrier.wait().await;
                    table.remove_session(1)
                }
            });
            let registered = register.await.unwrap();
            let removed = remove.await.unwrap();

            // Assert
            let reported = !removed.downstream_subscriptions.is_empty();
            assert_eq!(registered, reported);
            assert!(table.downstream_subscription_states().is_empty());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn registration_racing_last_subscriber_removal_leaves_no_orphan() {
        for _ in 0..20000 {
            // Arrange
            let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
            register_downstream(
                &table,
                2,
                100,
                SessionPeer::Client,
                downstream_subscription(track_key.clone(), None),
                delivery_control(true),
            )
            .unwrap();
            let table = Arc::new(table);
            let barrier = Arc::new(tokio::sync::Barrier::new(2));

            // Act
            let register = tokio::spawn({
                let table = table.clone();
                let barrier = barrier.clone();
                let track_key = track_key.clone();
                async move {
                    barrier.wait().await;
                    register_downstream(
                        &table,
                        3,
                        200,
                        SessionPeer::Client,
                        downstream_subscription(track_key, None),
                        delivery_control(true),
                    )
                    .is_some()
                }
            });
            let remove = tokio::spawn({
                let table = table.clone();
                async move {
                    barrier.wait().await;
                    table.remove_downstream_subscription(2, 100)
                }
            });
            let registered = register.await.unwrap();
            let removed = remove.await.unwrap().unwrap();

            // Assert
            let upstream_exists = table.upstream_tracks.contains_key(&track_key);
            assert_eq!(registered, upstream_exists);
            assert_eq!(
                removed.released_upstream_subscriptions.is_empty(),
                registered
            );
            assert_eq!(
                table.downstream_subscription_states().len(),
                usize::from(registered)
            );
        }
    }

    fn released_request_ids(removed: &RemovedDownstreamSubscription) -> Vec<(SessionId, u64)> {
        removed
            .released_upstream_subscriptions
            .iter()
            .map(|released| {
                (
                    released.publisher_session_id,
                    released.subscription.request_id(),
                )
            })
            .collect()
    }

    const SECOND_PUBLISHER_SESSION: SessionId = 3;
    const SECOND_UPSTREAM_REQUEST_ID: u64 = 44;

    fn add_second_publisher(
        table: &InMemoryLocalPubSubDirectory,
        track_key: &TrackKey,
        initiator: SubscriptionInitiator,
    ) {
        table.register_upstream_subscription(
            track_key.clone(),
            SECOND_PUBLISHER_SESSION,
            producer_with(ProducerState {
                subscription: upstream_subscription(SECOND_UPSTREAM_REQUEST_ID),
                ..active_upstream(initiator)
            }),
        );
    }

    #[tokio::test]
    async fn the_last_publisher_leaving_keeps_the_track_for_a_subscribe_in_flight() {
        // Arrange: an upstream SUBSCRIBE to another publisher is unanswered
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let entry = table.track_entry(&track_key).unwrap();
        let mut runner_stop_receiver = register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap()
        .stop_receiver;
        table.add_pending_producers(&entry, 1);

        // Act
        table.remove_session(PUBLISHER_SESSION);
        let taken = table.add_upstream_subscription_to_track(
            &entry,
            SECOND_PUBLISHER_SESSION,
            producer(SubscriptionInitiator::Subscriber),
        );
        let ended = table.pending_producer_ended(&entry, None);

        // Assert: the subscriber goes on with the publisher that answered
        assert_eq!(taken, ProducerJoin::Added);
        assert!(!ended);
        assert_eq!(runner_stop_receiver.try_recv(), Err(TryRecvError::Empty));
    }

    #[tokio::test]
    async fn a_subscribe_finding_a_track_kept_for_a_subscribe_in_flight_waits_for_its_answer() {
        // Arrange: the last producer left while an upstream SUBSCRIBE is unanswered
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let table = Arc::new(table);
        let entry = table.track_entry(&track_key).unwrap();
        register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap();
        table.add_pending_producers(&entry, 1);
        table.remove_session(PUBLISHER_SESSION);

        // Act
        let TrackLookup::Creating(creation, _reservation) =
            table.track_or_begin_creation(&track_key, SessionPeer::Client)
        else {
            panic!("a track without a producer is being created");
        };
        let while_unanswered = creation.borrow().clone();
        table.add_upstream_subscription_to_track(
            &entry,
            SECOND_PUBLISHER_SESSION,
            producer(SubscriptionInitiator::Subscriber),
        );

        // Assert
        assert_eq!(while_unanswered, CreationState::Creating);
        assert_eq!(*creation.borrow(), CreationState::Created);
    }

    #[tokio::test]
    async fn a_track_kept_for_a_subscribe_in_flight_ends_when_no_publisher_answers() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let table = Arc::new(table);
        let entry = table.track_entry(&track_key).unwrap();
        let mut runner_stop_receiver = register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap()
        .stop_receiver;
        table.add_pending_producers(&entry, 1);
        table.remove_session(PUBLISHER_SESSION);
        let kept = runner_stop_receiver.try_recv() == Err(TryRecvError::Empty);
        let TrackLookup::Creating(creation, _reservation) =
            table.track_or_begin_creation(&track_key, SessionPeer::Client)
        else {
            panic!("a track without a producer is being created");
        };

        // Act
        let ended = table.pending_producer_ended(&entry, Some(creation_failure("refused")));

        // Assert: its subscriber hears the publisher's end and the waiting SUBSCRIBE is refused
        assert!(kept);
        assert!(ended);
        assert_eq!(
            runner_stop_receiver.try_recv(),
            Ok(PublishDoneReason::publisher_session_closed())
        );
        assert_eq!(
            *creation.borrow(),
            CreationState::Failed(creation_failure("refused"))
        );
        assert!(!table.upstream_tracks.contains_key(&track_key));
    }

    #[tokio::test]
    async fn a_publisher_leaving_keeps_the_track_another_publisher_still_feeds() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        add_second_publisher(&table, &track_key, SubscriptionInitiator::Subscriber);
        let mut runner_stop_receiver = register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap()
        .stop_receiver;

        // Act
        let removed = table.remove_session(PUBLISHER_SESSION);

        // Assert
        assert!(!runner_stopped(&mut runner_stop_receiver));
        assert_eq!(removed.upstream_track_keys, vec![track_key.clone()]);
        assert!(removed.downstream_subscriptions.is_empty());
        assert_eq!(
            table
                .track_state(&track_key)
                .map(|track| track.producers.into_keys().collect::<Vec<_>>()),
            Some(vec![SECOND_PUBLISHER_SESSION])
        );
    }

    #[tokio::test]
    async fn publish_done_from_one_publisher_keeps_the_track_another_publisher_still_feeds() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        add_second_publisher(&table, &track_key, SubscriptionInitiator::Subscriber);
        let mut runner_stop_receiver = register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap()
        .stop_receiver;

        // Act
        let ended = table.end_upstream_subscription(
            SECOND_PUBLISHER_SESSION,
            SECOND_UPSTREAM_REQUEST_ID,
            PublishDoneReason::publisher_session_closed(),
        );

        // Assert
        assert_eq!(ended, Some(track_key));
        assert!(!runner_stopped(&mut runner_stop_receiver));
    }

    #[tokio::test]
    async fn the_last_subscriber_releases_every_subscribe_initiated_upstream_subscription() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        add_second_publisher(&table, &track_key, SubscriptionInitiator::Subscriber);
        table.register_upstream_subscription(
            track_key.clone(),
            4,
            producer_with(ProducerState {
                subscription: upstream_subscription(45),
                ..active_upstream(SubscriptionInitiator::Publisher)
            }),
        );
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
        let removed = table.remove_downstream_subscription(2, 100).unwrap();

        // Assert
        assert_eq!(
            released_request_ids(&removed),
            vec![
                (PUBLISHER_SESSION, UPSTREAM_REQUEST_ID),
                (SECOND_PUBLISHER_SESSION, SECOND_UPSTREAM_REQUEST_ID),
            ]
        );
        assert_eq!(
            table
                .track_state(&track_key)
                .map(|track| track.producers.into_keys().collect::<Vec<_>>()),
            Some(vec![4])
        );
    }

    const RELAY_PUBLISHER_SESSION: SessionId = 5;
    const RELAY_SUBSCRIBER_SESSION: SessionId = 6;

    fn add_relay_publisher(table: &InMemoryLocalPubSubDirectory, track_key: &TrackKey) {
        table.register_upstream_subscription(
            track_key.clone(),
            RELAY_PUBLISHER_SESSION,
            producer_with(ProducerState {
                subscription: upstream_subscription(46),
                peer: SessionPeer::Relay,
                ..active_upstream(SubscriptionInitiator::Subscriber)
            }),
        );
    }

    #[tokio::test]
    async fn the_last_client_subscriber_releases_the_upstream_subscriptions_from_relays() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        add_relay_publisher(&table, &track_key);
        register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap();
        let mut relay_runner_stop_receiver = register_downstream(
            &table,
            RELAY_SUBSCRIBER_SESSION,
            200,
            SessionPeer::Relay,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap()
        .stop_receiver;

        // Act
        let removed = table.remove_downstream_subscription(2, 100).unwrap();

        // Assert: the client publisher keeps serving the relay subscriber
        assert_eq!(
            released_request_ids(&removed),
            vec![(RELAY_PUBLISHER_SESSION, 46)]
        );
        assert!(!runner_stopped(&mut relay_runner_stop_receiver));
        assert_eq!(
            table
                .track_state(&track_key)
                .map(|track| track.producers.into_keys().collect::<Vec<_>>()),
            Some(vec![PUBLISHER_SESSION])
        );
    }

    #[tokio::test]
    async fn a_relay_subscriber_left_on_a_track_fed_only_by_relays_ends_with_it() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        let track_key = TrackKey::new("ns", "track");
        add_relay_publisher(&table, &track_key);
        register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap();
        let mut relay_runner_stop_receiver = register_downstream(
            &table,
            RELAY_SUBSCRIBER_SESSION,
            200,
            SessionPeer::Relay,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap()
        .stop_receiver;

        // Act
        table.remove_downstream_subscription(2, 100);

        // Assert
        assert_eq!(
            relay_runner_stop_receiver.try_recv(),
            Ok(PublishDoneReason::publisher_session_closed())
        );
        assert!(table.upstream_tracks.is_empty());
        assert!(table.downstream_subscription_states().is_empty());
    }

    #[tokio::test]
    async fn a_relay_publisher_is_wanted_only_on_tracks_a_client_watches() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        for (track_name, subscriber_peer) in [
            ("client_watched", SessionPeer::Client),
            ("relay_watched", SessionPeer::Relay),
        ] {
            let track_key = TrackKey::new("ns", track_name);
            table.register_upstream_subscription(
                track_key.clone(),
                PUBLISHER_SESSION,
                producer(SubscriptionInitiator::Subscriber),
            );
            register_downstream(
                &table,
                2,
                100 + track_name.len() as u64,
                subscriber_peer,
                downstream_subscription(track_key, None),
                delivery_control(true),
            )
            .unwrap();
        }

        // Act
        let keys = |entries: Vec<TrackEntry>| -> Vec<TrackKey> {
            entries.into_iter().map(|entry| entry.track_key).collect()
        };
        let relay_tracks = keys(table.tracks_wanting_publisher(
            "ns",
            SessionPeer::Relay,
            Some(RELAY_PUBLISHER_SESSION),
        ));
        let mut client_tracks = keys(table.tracks_wanting_publisher(
            "ns",
            SessionPeer::Client,
            Some(RELAY_PUBLISHER_SESSION),
        ));
        client_tracks.sort_by(|a, b| a.track_name.cmp(&b.track_name));

        // Assert
        assert_eq!(relay_tracks, vec![TrackKey::new("ns", "client_watched")]);
        assert_eq!(
            client_tracks,
            vec![
                TrackKey::new("ns", "client_watched"),
                TrackKey::new("ns", "relay_watched")
            ]
        );
        assert_eq!(
            table.watched_namespaces(),
            HashSet::from(["ns".to_string()])
        );
    }

    #[tokio::test]
    async fn a_namespace_announced_wants_the_tracks_under_it() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        for track_namespace in ["room/member", "roomX/member"] {
            let track_key = TrackKey::new(track_namespace, "video");
            table.register_upstream_subscription(
                track_key.clone(),
                PUBLISHER_SESSION,
                producer(SubscriptionInitiator::Subscriber),
            );
            register_downstream(
                &table,
                2,
                100 + track_namespace.len() as u64,
                SessionPeer::Client,
                downstream_subscription(track_key, None),
                delivery_control(true),
            )
            .unwrap();
        }

        // Act
        let wanting: Vec<TrackKey> = table
            .tracks_wanting_publisher("room", SessionPeer::Client, None)
            .into_iter()
            .map(|entry| entry.track_key)
            .collect();

        // Assert
        assert_eq!(wanting, vec![TrackKey::new("room/member", "video")]);
    }

    #[tokio::test]
    async fn finds_the_upstream_track_separately_from_publishers() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        let track_key = TrackKey::new("room/member", "video");
        table.register_upstream_subscription(
            track_key.clone(),
            1,
            producer_with(ProducerState {
                subscription: upstream_subscription(10),
                ..active_upstream(SubscriptionInitiator::Subscriber)
            }),
        );

        // Act
        let upstream_track = table.track_state(&track_key);
        let publishers = table.client_track_publishers(&track_key);

        // Assert: a SUBSCRIBE-initiated producer is no publisher
        assert_eq!(
            upstream_track.map(|track| track.producers.into_keys().collect::<Vec<_>>()),
            Some(vec![1])
        );
        assert!(publishers.is_empty());
    }

    fn creation_failure(reason: &str) -> CreationFailure {
        CreationFailure {
            code: moqt::RequestErrorCode::InternalError,
            reason: reason.to_string(),
        }
    }

    #[tokio::test]
    async fn the_first_subscribe_starts_the_creation_and_the_next_waits_for_it() {
        // Arrange
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        let TrackLookup::Started(creation, reservation) =
            table.track_or_begin_creation(&track_key(), SessionPeer::Client)
        else {
            panic!("the first SUBSCRIBE starts the creation");
        };
        assert!(matches!(
            table.track_or_begin_creation(&track_key(), SessionPeer::Client),
            TrackLookup::Creating(..)
        ));
        assert!(table.track_state(&track_key()).is_none());
        table.add_pending_producers(reservation.entry(), 1);

        // Act: the first producer completes the creation without a consumer
        let taken = table.add_upstream_subscription_to_track(
            reservation.entry(),
            PUBLISHER_SESSION,
            producer(SubscriptionInitiator::Subscriber),
        );

        // Assert
        assert_eq!(taken, ProducerJoin::Added);
        assert_eq!(*creation.borrow(), CreationState::Created);
        assert!(matches!(
            table.track_or_begin_creation(&track_key(), SessionPeer::Client),
            TrackLookup::Ready(..)
        ));
    }

    #[tokio::test]
    async fn a_reservation_released_without_a_consumer_releases_the_upstream_subscriptions_nobody_wants()
     {
        // Arrange: the track's only subscriber holds a reservation and no consumer
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer(SubscriptionInitiator::Subscriber),
        );
        let TrackLookup::Ready(_, reservation) =
            table.track_or_begin_creation(&track_key(), SessionPeer::Client)
        else {
            panic!("a fed track is ready");
        };

        // Act
        let removed = reservation.release().unwrap();

        // Assert
        assert_eq!(
            removed
                .released_upstream_subscriptions
                .iter()
                .map(|released| released.publisher_session_id)
                .collect::<Vec<_>>(),
            vec![PUBLISHER_SESSION]
        );
        assert!(table.upstream_tracks.is_empty());
    }

    #[tokio::test]
    async fn a_creator_finding_no_publisher_waits_for_a_subscribe_sent_meanwhile() {
        // Arrange: a PUBLISH_NAMESPACE subscribes its publisher while the creator resolves
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        let TrackLookup::Started(creation, reservation) =
            table.track_or_begin_creation(&track_key(), SessionPeer::Client)
        else {
            panic!("the first SUBSCRIBE starts the creation");
        };
        table.add_pending_producers(reservation.entry(), 1);

        // Act
        table.pending_producer_ended(reservation.entry(), Some(creation_failure("none")));

        // Assert
        assert_eq!(*creation.borrow(), CreationState::Creating);
        assert!(table.upstream_tracks.contains_key(&track_key()));
    }

    #[tokio::test]
    async fn a_creation_whose_subscribes_all_fail_ends_with_the_last_failure() {
        // Arrange
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        let TrackLookup::Started(creation, reservation) =
            table.track_or_begin_creation(&track_key(), SessionPeer::Client)
        else {
            panic!("the first SUBSCRIBE starts the creation");
        };
        table.add_pending_producers(reservation.entry(), 2);
        table.pending_producer_ended(reservation.entry(), None);

        // Act
        table.pending_producer_ended(reservation.entry(), Some(creation_failure("first")));
        let kept_after_first = table.upstream_tracks.contains_key(&track_key());
        table.pending_producer_ended(reservation.entry(), Some(creation_failure("last")));

        // Assert
        assert!(kept_after_first);
        assert_eq!(
            *creation.borrow(),
            CreationState::Failed(creation_failure("last"))
        );
        assert!(table.upstream_tracks.is_empty());
    }

    #[tokio::test]
    async fn a_publish_during_the_creation_completes_it() {
        // Arrange
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        let TrackLookup::Started(creation, reservation) =
            table.track_or_begin_creation(&track_key(), SessionPeer::Client)
        else {
            panic!("the first SUBSCRIBE starts the creation");
        };
        table.add_pending_producers(reservation.entry(), 1);

        // Act
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer(SubscriptionInitiator::Publisher),
        );
        table.pending_producer_ended(reservation.entry(), Some(creation_failure("refused")));

        // Assert
        assert_eq!(*creation.borrow(), CreationState::Created);
        assert!(table.track_state(&track_key()).is_some());
    }

    #[tokio::test]
    async fn a_reserved_track_wants_producers_before_its_consumer_registers() {
        // Arrange
        let (table, _) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let table = Arc::new(table);
        let TrackLookup::Ready(_, reservation) =
            table.track_or_begin_creation(&track_key(), SessionPeer::Client)
        else {
            panic!("a fed track is ready");
        };

        let entry = reservation.entry().clone();

        // Act / Assert
        assert!(table.track_takes_publisher(&entry, 3, SessionPeer::Client));
        drop(reservation);
        assert!(!table.track_takes_publisher(&entry, 3, SessionPeer::Client));
    }

    /// A track that a client SUBSCRIBE found ready, then removed when its
    /// only publisher left, and created again by a relay's SUBSCRIBE.
    fn recreated_after_a_client_found_it() -> (
        Arc<InMemoryLocalPubSubDirectory>,
        TrackReservation,
        TrackReservation,
    ) {
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Publisher);
        let table = Arc::new(table);
        let TrackLookup::Ready(_, found) =
            table.track_or_begin_creation(&track_key, SessionPeer::Client)
        else {
            panic!("a fed track is ready");
        };
        table.remove_session(PUBLISHER_SESSION);
        let TrackLookup::Started(_, recreating) =
            table.track_or_begin_creation(&track_key, SessionPeer::Relay)
        else {
            panic!("the track was removed, so the relay starts it again");
        };
        (table, found, recreating)
    }

    #[tokio::test]
    async fn a_subscriber_is_not_registered_on_the_track_created_again_after_it_found_it() {
        // Arrange
        let (table, found, _recreating) = recreated_after_a_client_found_it();

        // Act
        let registered = table.register_downstream_subscription(
            found.entry(),
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key(), None),
            delivery_control(true),
        );

        // Assert
        assert!(registered.is_none());
        assert!(
            table
                .upstream_tracks
                .get(&track_key())
                .unwrap()
                .consumers
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_reservation_released_late_leaves_the_track_created_again_reserved() {
        // Arrange
        let (table, found, recreating) = recreated_after_a_client_found_it();
        table.add_upstream_subscription_to_track(
            recreating.entry(),
            3,
            producer(SubscriptionInitiator::Subscriber),
        );
        let TrackLookup::Ready(_, found_again) =
            table.track_or_begin_creation(&track_key(), SessionPeer::Client)
        else {
            panic!("the track created again is ready");
        };

        // Act
        drop(found);

        // Assert: the client that found it again still wants relay publishers
        assert!(table.track_takes_publisher(found_again.entry(), 4, SessionPeer::Relay));
    }

    #[tokio::test]
    async fn an_answer_to_the_removed_track_does_not_feed_the_one_created_again() {
        // Arrange
        let (table, found, recreating) = recreated_after_a_client_found_it();

        // Act
        let taken = table.add_upstream_subscription_to_track(
            found.entry(),
            3,
            producer(SubscriptionInitiator::Subscriber),
        );

        // Assert
        assert_eq!(taken, ProducerJoin::NotTaken);
        assert!(table.entry_state(recreating.entry()).is_none());
    }

    #[tokio::test]
    async fn a_forwarded_publish_in_flight_blocks_a_second_one_to_the_session() {
        // Arrange
        let (table, _) = table_with_upstream(SubscriptionInitiator::Publisher);
        let table = Arc::new(table);

        // Act
        let forwarding = table.begin_forwarded_publish(&track_key(), 2);
        let second = table.begin_forwarded_publish(&track_key(), 2);

        // Assert
        assert!(forwarding.is_some());
        assert!(second.is_none());
        drop(forwarding);
        assert!(table.begin_forwarded_publish(&track_key(), 2).is_some());
    }

    fn register_client_publish(
        table: &InMemoryLocalPubSubDirectory,
        session_id: SessionId,
        track_key: &TrackKey,
    ) {
        table.register_published_subscription(
            track_key.clone(),
            session_id,
            producer(SubscriptionInitiator::Publisher),
        );
    }

    fn register_relay_publish(
        table: &InMemoryLocalPubSubDirectory,
        session_id: SessionId,
        track_key: &TrackKey,
    ) {
        table.register_published_subscription(
            track_key.clone(),
            session_id,
            producer_with(ProducerState {
                peer: SessionPeer::Relay,
                ..active_upstream(SubscriptionInitiator::Publisher)
            }),
        );
    }

    #[tokio::test]
    async fn track_publishers_are_the_clients_publishing_exactly_the_track() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        register_client_publish(&table, 1, &TrackKey::new("room/member", "video"));
        register_relay_publish(&table, 2, &TrackKey::new("room/member", "video"));
        register_client_publish(&table, 3, &TrackKey::new("room/other", "video"));
        register_client_publish(&table, 4, &TrackKey::new("room/member", "audio"));

        // Act
        let publishers = table.client_track_publishers(&TrackKey::new("room/member", "video"));

        // Assert: a relay's PUBLISH is found through the route registry instead
        assert_eq!(publishers, BTreeSet::from([1]));
    }

    #[tokio::test]
    async fn a_second_upstream_subscribe_to_a_publisher_waits_for_the_one_in_flight() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let entry = table.track_entry(&track_key).unwrap();
        table.begin_upstream_subscribe(&entry, SECOND_PUBLISHER_SESSION);

        // Act
        let second = table.begin_upstream_subscribe(&entry, SECOND_PUBLISHER_SESSION);

        // Assert
        assert!(!second);
    }

    #[tokio::test]
    async fn an_upstream_subscribe_to_a_publisher_can_start_again_once_the_last_one_ended() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let entry = table.track_entry(&track_key).unwrap();
        table.begin_upstream_subscribe(&entry, SECOND_PUBLISHER_SESSION);
        table.end_upstream_subscribe(&entry, SECOND_PUBLISHER_SESSION);

        // Act
        let after_end = table.begin_upstream_subscribe(&entry, SECOND_PUBLISHER_SESSION);

        // Assert
        assert!(after_end);
    }

    #[tokio::test]
    async fn published_upstream_subscription_ignores_a_subscribe_initiated_producer() {
        // Arrange
        let (table, published_track_key) = table_with_upstream(SubscriptionInitiator::Publisher);
        let subscribed_track_key = TrackKey::new("ns", "subscribed");
        table.register_upstream_subscription(
            subscribed_track_key.clone(),
            PUBLISHER_SESSION,
            producer(SubscriptionInitiator::Subscriber),
        );

        // Act
        let published =
            table.published_upstream_subscription(&published_track_key, PUBLISHER_SESSION);
        let subscribed =
            table.published_upstream_subscription(&subscribed_track_key, PUBLISHER_SESSION);

        // Assert
        assert!(published.is_some_and(|state| state.initiator == SubscriptionInitiator::Publisher));
        assert!(subscribed.is_none());
    }

    #[tokio::test]
    async fn the_last_subscriber_leaving_keeps_a_published_track() {
        // Arrange
        let (table, track_key) = published_track_with_one_subscriber(false);

        // Act
        let removed = table.remove_downstream_subscription(2, 100).unwrap();

        // Assert
        assert!(released_request_ids(&removed).is_empty());
        assert!(table.has_client_published_track(&track_key));
    }

    #[tokio::test]
    async fn the_last_subscriber_leaving_a_draining_relay_releases_the_publish() {
        // Arrange
        let (table, track_key) = published_track_with_one_subscriber(true);

        // Act
        let removed = table.remove_downstream_subscription(2, 100).unwrap();

        // Assert
        assert_eq!(
            released_request_ids(&removed),
            vec![(PUBLISHER_SESSION, UPSTREAM_REQUEST_ID)]
        );
        assert!(!table.has_client_published_track(&track_key));
    }

    /// A track a client PUBLISHed and the one downstream subscription 100 of
    /// session 2.
    fn published_track_with_one_subscriber(
        draining: bool,
    ) -> (InMemoryLocalPubSubDirectory, TrackKey) {
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Publisher);
        if draining {
            table.begin_draining(0);
        }
        register_downstream(
            &table,
            2,
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap();
        (table, track_key)
    }
}

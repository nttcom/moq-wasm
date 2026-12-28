pub(crate) mod publisher_search;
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

#[cfg(test)]
use crate::modules::test_support::{steps::Steps, track_steps::TrackStep};
use crate::modules::{
    data_plane::{cache::store::TrackCacheStore, ingress::ingest_task::UpstreamEnd},
    directory::{
        publisher_search::{Attempt, AttemptId, CreationFailure, CreationState, Decision},
        track::{
            Consumer, DownstreamSubscription, Producer, PublishWaitId,
            ReleasedUpstreamSubscription, RemovedDownstreamSubscription,
            RemovedSessionSubscriptions, ResumeWait, SubscriptionInitiator, Track, TrackState,
            apply_delivery,
        },
    },
    domain::{
        delivery_control::{DeliveryControl, ResumingDelivery},
        delivery_stats::DeliveryCounters,
        ending_subscription::{EndingSubscription, EndingSubscriptionGuard, JoinableSubscription},
        publish_done_reason::PublishDoneReason,
        publisher_id::PublisherId,
        runner_signals::DownstreamRunnerSignals,
        session_id::SessionId,
        session_peer::SessionPeer,
        track_key::{TrackKey, TrackName, TrackNamespace},
    },
    namespace_registry::namespace_state::NamespaceSubscription,
    session::subscription::UpstreamSubscription,
};
use tokio::sync::{Notify, mpsc, watch};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrackEntry {
    pub(crate) track_key: TrackKey,
    generation: u64,
}

/// A track kept for a publisher lookup, before whoever waits for it is refused
/// or ended.
pub(crate) struct LostTrack {
    pub(crate) entry: TrackEntry,
    /// A subscriber waiting for the lookup.
    pub(crate) waiting_session_id: SessionId,
    /// Whom the lookup asks as: a relay's asks local publishers only.
    pub(crate) requester: SessionPeer,
    /// The lookup's attempt.
    pub(crate) attempt: AttemptId,
}

pub(crate) enum TrackLookup {
    Ready(TrackState, TrackReservation),
    Creating(watch::Receiver<CreationState>, TrackReservation),
    /// The caller must start the publisher lookup of the attempt.
    Started(watch::Receiver<CreationState>, TrackReservation, AttemptId),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ProducerJoin {
    Added,
    NotTaken,
}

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

/// A subscriber that stops holding it calls `release`
/// (`sequences::release_reservation`), which lets go of the producers the
/// track no longer wants too. Dropping it is only the fallback for a
/// reservation lost to a panic or an aborted task: it gives the reservation
/// back without releasing those producers.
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

pub(crate) struct RendezvousWaiter {
    directory: Arc<InMemoryLocalPubSubDirectory>,
    key: (SessionId, u64),
    publisher_appeared: Arc<Notify>,
}

impl RendezvousWaiter {
    pub(crate) fn wake(&self) -> Arc<Notify> {
        self.publisher_appeared.clone()
    }
}

struct RendezvousWaiterEntry {
    track_key: TrackKey,
    requester: SessionPeer,
    publisher_appeared: Arc<Notify>,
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

/// A held SUBSCRIBE's demand for a paused track.
pub(crate) struct ResumeDemand {
    directory: Arc<InMemoryLocalPubSubDirectory>,
    entry: TrackEntry,
    subscriber: SessionPeer,
}

impl Drop for ResumeDemand {
    fn drop(&mut self) {
        if let Some(mut track) = self.directory.track_mut(&self.entry) {
            track.end_resume_demand(&self.entry.track_key, self.subscriber);
        }
    }
}

pub(crate) struct InMemoryLocalPubSubDirectory {
    pub(crate) upstream_tracks: DashMap<TrackKey, Track>,
    next_track_generation: AtomicU64,
    consumer_tracks: DashMap<(SessionId, u64), TrackKey>,
    ending_subscriptions: Arc<DashMap<(SessionId, u64), Arc<EndingSubscription>>>,
    rendezvous_waiters: DashMap<(SessionId, u64), RendezvousWaiterEntry>,
    draining_since_ms: OnceLock<u64>,
    lost_tracks: OnceLock<mpsc::UnboundedSender<LostTrack>>,
    #[cfg(test)]
    pub(crate) steps: Steps<TrackStep>,
}

impl InMemoryLocalPubSubDirectory {
    pub(crate) fn new() -> Self {
        Self {
            upstream_tracks: DashMap::new(),
            next_track_generation: AtomicU64::new(0),
            consumer_tracks: DashMap::new(),
            ending_subscriptions: Arc::new(DashMap::new()),
            rendezvous_waiters: DashMap::new(),
            draining_since_ms: OnceLock::new(),
            lost_tracks: OnceLock::new(),
            #[cfg(test)]
            steps: Steps::default(),
        }
    }

    /// The tracks to look publishers up for again. Without a receiver a track
    /// ends with its last producer, and a failed creation is not retried.
    pub(crate) fn lost_tracks(&self) -> mpsc::UnboundedReceiver<LostTrack> {
        let (sender, receiver) = mpsc::unbounded_channel();
        let _ = self.lost_tracks.set(sender);
        receiver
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

    fn track_mut(&self, entry: &TrackEntry) -> Option<RefMut<'_, TrackKey, Track>> {
        self.upstream_tracks
            .get_mut(&entry.track_key)
            .filter(|track| track.generation == entry.generation)
    }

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
    /// only for that exact track (a PUBLISH, a producer joining it, or it
    /// becoming malformed).
    pub(crate) fn note_publisher_appeared(
        &self,
        track_namespace: &TrackNamespace,
        track_name: Option<&TrackName>,
    ) {
        for entry in self.rendezvous_waiters.iter() {
            let held = &entry.value().track_key;
            let matches = match track_name {
                None => held.track_namespace.starts_with(track_namespace),
                Some(track_name) => {
                    held.track_namespace == *track_namespace && held.track_name == *track_name
                }
            };
            if matches {
                // A stored permit wakes a holder that is resolving right now.
                entry.value().publisher_appeared.notify_one();
            }
        }
    }

    pub(crate) fn register_rendezvous_waiter(
        self: &Arc<Self>,
        session_id: SessionId,
        request_id: u64,
        track_key: TrackKey,
        requester: SessionPeer,
    ) -> RendezvousWaiter {
        let publisher_appeared = Arc::new(Notify::new());
        self.rendezvous_waiters.insert(
            (session_id, request_id),
            RendezvousWaiterEntry {
                track_key,
                requester,
                publisher_appeared: publisher_appeared.clone(),
            },
        );
        RendezvousWaiter {
            directory: self.clone(),
            key: (session_id, request_id),
            publisher_appeared,
        }
    }

    /// A held SUBSCRIBE (draft-18 §10.2.6) and an unanswered forwarded PUBLISH
    /// want the track, though neither consumes it yet.
    pub(crate) fn release_unwatched_published_subscriptions(
        &self,
        publisher_session_id: SessionId,
    ) -> Vec<(TrackKey, ReleasedUpstreamSubscription)> {
        let mut released = Vec::new();
        for TrackEntry { track_key, .. } in self.tracks_fed_by(publisher_session_id) {
            let held_for_publisher = self
                .rendezvous_waiters
                .iter()
                .any(|waiter| waiter.value().track_key == track_key);
            if held_for_publisher {
                continue;
            }
            let Entry::Occupied(mut entry) = self.upstream_tracks.entry(track_key.clone()) else {
                continue;
            };
            let track = entry.get_mut();
            if track.downstream_remains() || track.has_pending_consumers() {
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

        self.ending_subscriptions
            .retain(|key, _| key.0 != session_id);

        for TrackEntry { track_key, .. } in self.tracks_fed_by(session_id) {
            if self.end_publisher_subscription(
                &track_key,
                session_id,
                PublishDoneReason::publisher_session_closed(),
            ) {
                removed.upstream_track_keys.push(track_key);
            }
        }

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
            if let Some(attempt) = track.get_mut().end_publish_wait(session_id)
                && self.end_pending_producer(track, None, attempt)
            {
                removed.upstream_track_keys.push(entry.track_key);
            }
        }

        removed
    }

    pub(crate) fn published_tracks_under(
        &self,
        track_namespace_prefix: &TrackNamespace,
    ) -> Vec<TrackKey> {
        self.upstream_tracks
            .iter()
            .filter(|entry| {
                entry
                    .key()
                    .track_namespace
                    .starts_with(track_namespace_prefix)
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
        track_namespace: &TrackNamespace,
        publisher_peer: SessionPeer,
        publisher_session_id: Option<SessionId>,
    ) -> Vec<TrackEntry> {
        self.upstream_tracks
            .iter()
            .filter(|entry| {
                let track = entry.value();
                entry.key().track_namespace.starts_with(track_namespace)
                    && track.wants(publisher_peer)
                    && publisher_session_id
                        .is_none_or(|publisher| !track.producers.contains_key(&publisher))
            })
            .map(|entry| Self::entry_of(entry.key(), entry.value()))
            .collect()
    }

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

    pub(crate) fn tracks_fed_by(&self, publisher_session_id: SessionId) -> Vec<TrackEntry> {
        self.upstream_tracks
            .iter()
            .filter(|entry| entry.value().producers.contains_key(&publisher_session_id))
            .map(|entry| Self::entry_of(entry.key(), entry.value()))
            .collect()
    }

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

    pub(crate) fn has_client_published_track(&self, track_key: &TrackKey) -> bool {
        !self.client_track_publishers(track_key).is_empty()
    }

    /// Whether a current producer of the track serves a SUBSCRIBE by
    /// `requester` (split horizon: a relay is served by a client's only). One
    /// whose PUBLISH_DONE arrived is finishing and does not count.
    pub(crate) fn has_producer_serving(
        &self,
        track_key: &TrackKey,
        requester: SessionPeer,
    ) -> bool {
        self.upstream_tracks.get(track_key).is_some_and(|track| {
            track
                .producers
                .values()
                .any(|producer| producer.state.peer.serves(requester) && !producer.upstream_ended())
        })
    }

    pub(crate) fn has_track(&self, track_key: &TrackKey) -> bool {
        self.upstream_tracks.contains_key(track_key)
    }

    pub(crate) fn track_state(&self, track_key: &TrackKey) -> Option<TrackState> {
        self.upstream_tracks
            .get(track_key)
            .filter(|entry| !entry.producers.is_empty())
            .map(|entry| entry.value().state())
    }

    #[cfg(test)]
    pub(crate) fn client_remains(&self, track_key: &TrackKey) -> bool {
        self.upstream_tracks
            .get(track_key)
            .is_some_and(|track| track.client_remains())
    }

    #[cfg(test)]
    pub(crate) fn track_entry(&self, track_key: &TrackKey) -> Option<TrackEntry> {
        self.upstream_tracks
            .get(track_key)
            .map(|track| Self::entry_of(track_key, &track))
    }

    pub(crate) fn entry_state(&self, entry: &TrackEntry) -> Option<TrackState> {
        self.track_mut(entry)
            .filter(|track| !track.producers.is_empty())
            .map(|track| track.state())
    }

    pub(crate) fn track_or_begin_creation(
        self: &Arc<Self>,
        track_key: &TrackKey,
        session_id: SessionId,
        requester: SessionPeer,
    ) -> TrackLookup {
        let reservation = |track: &Track| TrackReservation {
            directory: self.clone(),
            entry: Self::entry_of(track_key, track),
            peer: requester,
            released: false,
        };
        let mut track = self
            .upstream_tracks
            .entry(track_key.clone())
            .or_insert_with(|| self.new_track(CreationState::Creating));
        let joins = track.awaits(requester);
        track.reserve(session_id, requester);
        let reservation = reservation(&track);
        let served = match requester {
            SessionPeer::Client => !track.producers.is_empty(),
            SessionPeer::Relay => track.has_client_producer(),
        };
        if served {
            return TrackLookup::Ready(track.state(), reservation);
        }
        match track.search.arrive(requester, joins) {
            (creation, Some(lookup)) => TrackLookup::Started(creation, reservation, lookup),
            (creation, None) => TrackLookup::Creating(creation, reservation),
        }
    }

    /// Starts an attempt for each publisher about to be sent a SUBSCRIBE; none
    /// for an entry that is gone.
    pub(crate) fn start_attempts(
        &self,
        entry: &TrackEntry,
        publishers: impl IntoIterator<Item = (PublisherId, Attempt)>,
    ) -> Vec<AttemptId> {
        let Some(mut track) = self.track_mut(entry) else {
            return Vec::new();
        };
        publishers
            .into_iter()
            .map(|(publisher, attempt)| track.search.start_for(publisher, attempt))
            .collect()
    }

    pub(crate) fn ask(
        &self,
        entry: &TrackEntry,
        publisher: &PublisherId,
        requester: SessionPeer,
    ) -> bool {
        self.track_mut(entry)
            .is_none_or(|mut track| track.search.ask(publisher, requester))
    }

    pub(crate) fn begin_upstream_subscribe(
        &self,
        entry: &TrackEntry,
        publisher_session_id: SessionId,
        attempt: AttemptId,
    ) -> bool {
        self.track_mut(entry)
            .is_some_and(|mut track| track.begin_upstream_subscribe(publisher_session_id, attempt))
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

    pub(crate) fn pending_producer_ended(
        &self,
        entry: &TrackEntry,
        failure: Option<CreationFailure>,
        attempt: AttemptId,
    ) -> bool {
        let Some(track) = self.occupied_track(entry) else {
            return false;
        };
        self.end_pending_producer(track, failure, attempt)
    }

    /// The attempt's SUBSCRIBE is unanswered for `PATIENCE`. Returns whether
    /// that ended the track.
    pub(crate) fn attempt_overdue(&self, entry: &TrackEntry, attempt: AttemptId) -> bool {
        let Some(mut track) = self.occupied_track(entry) else {
            return false;
        };
        let decision = track.get_mut().attempt_overdue(attempt, self.can_look_up());
        self.apply(track, decision)
    }

    fn end_pending_producer(
        &self,
        mut track: OccupiedEntry<'_, TrackKey, Track>,
        failure: Option<CreationFailure>,
        attempt: AttemptId,
    ) -> bool {
        let decision = track
            .get_mut()
            .attempt_ended(attempt, failure, self.can_look_up());
        self.apply(track, decision)
    }

    fn can_look_up(&self) -> bool {
        self.lost_tracks
            .get()
            .is_some_and(|sender| !sender.is_closed())
    }

    /// Returns whether it ended a track that had lost its producers.
    fn apply(&self, mut track: OccupiedEntry<'_, TrackKey, Track>, decision: Decision) -> bool {
        let track_key = track.key().clone();
        match decision {
            Decision::Keep => {
                self.end_relay_consumers(track.get_mut(), &track_key);
                false
            }
            Decision::LookUp(requester, attempt, waiting_session_id) => {
                self.end_relay_consumers(track.get_mut(), &track_key);
                if let Some(sender) = self.lost_tracks.get() {
                    let _ = sender.send(LostTrack {
                        entry: Self::entry_of(&track_key, track.get()),
                        waiting_session_id,
                        requester,
                        attempt,
                    });
                }
                false
            }
            Decision::CreationFailed => {
                track.get_mut().search.fail_creation();
                track.remove();
                false
            }
            Decision::Ended(end) => {
                track.get_mut().search.fail_creation();
                self.end_downstream_subscriptions(track.get_mut(), end);
                track.remove();
                true
            }
        }
    }

    pub(crate) fn take_by_publish(
        &self,
        entry: &TrackEntry,
        publisher_session_id: SessionId,
    ) -> Option<PublishWaitId> {
        self.track_mut(entry)?.take_by_publish(publisher_session_id)
    }

    pub(crate) fn give_up_publish_wait(
        &self,
        entry: &TrackEntry,
        publisher_session_id: SessionId,
        wait: PublishWaitId,
    ) -> bool {
        self.track_mut(entry)
            .is_some_and(|mut track| track.give_up_publish_wait(publisher_session_id, wait))
    }

    pub(crate) fn publish_handled(
        &self,
        publisher_session_id: SessionId,
        track_key: &TrackKey,
    ) -> bool {
        let Entry::Occupied(mut track) = self.upstream_tracks.entry(track_key.clone()) else {
            return false;
        };
        let Some(attempt) = track.get_mut().publish_handled(publisher_session_id) else {
            return false;
        };
        self.end_pending_producer(track, None, attempt)
    }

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

    /// The last NEW_GROUP_REQUEST admitted for the track, and the upstream
    /// subscription of `publisher_session_id` to send it on.
    pub(crate) fn admitted_new_group_request(
        &self,
        track_key: &TrackKey,
        publisher_session_id: SessionId,
    ) -> Option<(UpstreamSubscription, u64)> {
        let track = self.upstream_tracks.get(track_key)?;
        let new_group_request = track.new_group_requests.last_sent()?;
        let (_, subscription) = track
            .state()
            .dynamic_group_subscriptions()
            .into_iter()
            .find(|(session_id, _)| *session_id == publisher_session_id)?;
        Some((subscription, new_group_request))
    }

    pub(crate) fn record_new_group_request(
        &self,
        entry: &TrackEntry,
        new_group_request: u64,
        largest_group: Option<u64>,
    ) {
        if let Some(mut track) = self.track_mut(entry) {
            track
                .new_group_requests
                .record_subscribe_ok(new_group_request, largest_group);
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

    pub(crate) fn joinable_subscription(
        &self,
        downstream_session_id: SessionId,
        downstream_subscribe_id: u64,
    ) -> Option<JoinableSubscription> {
        match (
            self.get_downstream_subscription(downstream_session_id, downstream_subscribe_id),
            self.downstream_delivery_control(downstream_session_id, downstream_subscribe_id),
        ) {
            (Some(subscription), Some(delivery_control)) => Some(JoinableSubscription {
                subscription,
                forward: delivery_control.forward,
                ended: false,
            }),
            _ => self
                .ending_subscriptions
                .get(&(downstream_session_id, downstream_subscribe_id))
                .map(|ending| ending.joinable().clone()),
        }
    }

    #[cfg(test)]
    pub(crate) fn ending_subscription_count(&self) -> usize {
        self.ending_subscriptions.len()
    }

    fn end_consumer(&self, key: (SessionId, u64), consumer: Consumer, reason: PublishDoneReason) {
        let ending = Arc::new(EndingSubscription::new(
            JoinableSubscription {
                subscription: consumer.subscription.clone(),
                forward: consumer.delivery_control().forward,
                ended: true,
            },
            consumer.resuming_delivery(),
        ));
        // In this order a Joining FETCH finds the subscription in one of them.
        self.ending_subscriptions.insert(key, ending.clone());
        self.consumer_tracks.remove(&key);
        let guard = EndingSubscriptionGuard::new(self.ending_subscriptions.clone(), key, ending);
        consumer.end(reason, guard);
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

    pub(crate) fn has_forwarded_publish_in_flight(&self, session_id: SessionId) -> bool {
        self.upstream_tracks
            .iter()
            .any(|track| track.has_pending_consumer(session_id))
    }

    /// moqt admits the PUBLISH only once the publisher's earlier subscription
    /// of the track has ended (draft-18 §5.1), so that producer at most still
    /// reads the streams its PUBLISH_DONE counted.
    pub(crate) fn register_published_subscription(
        &self,
        track_key: TrackKey,
        publisher_session_id: SessionId,
        producer: Producer,
    ) -> (bool, Option<Producer>) {
        let joined =
            self.register_upstream_subscription(track_key.clone(), publisher_session_id, producer);
        self.note_publisher_appeared(&track_key.track_namespace, Some(&track_key.track_name));
        joined
    }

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
    ) -> Option<(UpstreamSubscription, Option<watch::Receiver<()>>)> {
        self.upstream_tracks
            .get_mut(track_key)?
            .take_upstream_forward_update(publisher_session_id)
    }

    /// Asks the paused publishers of the track to send it again for a
    /// SUBSCRIBE of `subscriber`, and returns the waits for their Largest
    /// Objects; `None` when there is nothing to wait for. The demand lasts
    /// while the returned guard does.
    pub(crate) fn demand_resume(
        self: &Arc<Self>,
        track_key: &TrackKey,
        subscriber: SessionPeer,
    ) -> Option<(ResumeDemand, Vec<ResumeWait>)> {
        let mut track = self.upstream_tracks.get_mut(track_key)?;
        let resumes = track.demand_resume(track_key, subscriber);
        if resumes.is_empty() {
            return None;
        }
        let demand = ResumeDemand {
            directory: self.clone(),
            entry: Self::entry_of(track_key, &track),
            subscriber,
        };
        Some((demand, resumes))
    }

    /// Forgets what the departed publishers of the track left in its cache,
    /// unless another one has joined meanwhile: the entry stays locked while
    /// it is forgotten.
    pub(crate) fn publisher_left(&self, cache_store: &TrackCacheStore, track_key: &TrackKey) {
        match self.upstream_tracks.entry(track_key.clone()) {
            Entry::Occupied(track) if !track.get().producers.is_empty() => {}
            _locked => cache_store.publisher_left(track_key),
        }
    }

    /// Takes a publisher's answer to a Forward State update: records the
    /// Largest Object it names, unless its subscription ended meanwhile, and
    /// ends the waits for `resume`. Both under the track's lock, so a SUBSCRIBE
    /// that was waiting is answered with that Largest Object. An update that was
    /// not sent ends its waits here too, with no Largest Object.
    pub(crate) fn forward_update_answered(
        &self,
        track_key: &TrackKey,
        publisher_session_id: SessionId,
        upstream_request_id: u64,
        largest: Option<Location>,
        resume: Option<&watch::Receiver<()>>,
    ) {
        let Some(mut track) = self.upstream_tracks.get_mut(track_key) else {
            return;
        };
        if let Some(largest) = largest
            && let Some(producer) = track.producers.get(&publisher_session_id)
            && producer.state.subscription.request_id() == upstream_request_id
        {
            producer.ingest.note_largest(largest);
        }
        if let Some(resume) = resume {
            track.resumed(publisher_session_id, resume);
        }
    }

    pub(crate) fn track_takes_publisher(
        &self,
        entry: &TrackEntry,
        publisher_session_id: SessionId,
        publisher_peer: SessionPeer,
    ) -> bool {
        self.track_mut(entry)
            .is_some_and(|track| track.takes(publisher_session_id, publisher_peer))
    }

    pub(crate) fn add_upstream_subscription_to_track(
        &self,
        entry: &TrackEntry,
        publisher_session_id: SessionId,
        producer: Producer,
    ) -> ProducerJoin {
        let Some(mut track) = self.track_mut(entry) else {
            return ProducerJoin::NotTaken;
        };
        if !track.takes(publisher_session_id, producer.state.peer) {
            return ProducerJoin::NotTaken;
        }
        track.join_subscribed_producer(publisher_session_id, producer);
        drop(track);
        self.note_publisher_appeared(
            &entry.track_key.track_namespace,
            Some(&entry.track_key.track_name),
        );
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

    pub(crate) fn remove_upstream_track(&self, track_key: &TrackKey) -> Vec<(SessionId, Producer)> {
        self.upstream_tracks
            .remove(track_key)
            .map(|(_, mut track)| {
                self.end_downstream_subscriptions(&mut track, PublishDoneReason::malformed_track());
                track.producers.into_iter().collect()
            })
            .unwrap_or_default()
    }

    /// Hands the end to the subscription's producer, or keeps it for the one yet
    /// to join; `Err` returns it when the caller must end the subscription.
    pub(crate) fn drain_upstream_subscription(
        &self,
        publisher_session_id: SessionId,
        upstream_request_id: u64,
        end: UpstreamEnd,
    ) -> Result<(), UpstreamEnd> {
        let mut kept = false;
        for mut track in self.upstream_tracks.iter_mut() {
            if let Some(producer) = track.producers.get_mut(&publisher_session_id)
                && producer.state.subscription.request_id() == upstream_request_id
            {
                return producer.ingest.end_upstream(end);
            }
            kept |=
                track.upstream_subscription_ended(publisher_session_id, upstream_request_id, &end);
        }
        if kept { Ok(()) } else { Err(end) }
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
            .map(|entry| entry.key().clone())?;
        self.end_publisher_subscription(&track_key, publisher_session_id, end)
            .then_some(track_key)
    }

    fn end_publisher_subscription(
        &self,
        track_key: &TrackKey,
        publisher_session_id: SessionId,
        end: PublishDoneReason,
    ) -> bool {
        let Entry::Occupied(mut track) = self.upstream_tracks.entry(track_key.clone()) else {
            return false;
        };
        if track
            .get_mut()
            .producers
            .remove(&publisher_session_id)
            .is_none()
        {
            return false;
        }
        if !track.get().producers.is_empty() {
            self.end_relay_consumers(track.get_mut(), track_key);
        } else {
            let decision = track.get_mut().last_producer_left(end, self.can_look_up());
            self.apply(track, decision);
        }
        true
    }

    pub(crate) fn register_downstream_subscription(
        &self,
        entry: &TrackEntry,
        downstream_session_id: SessionId,
        downstream_subscribe_id: u64,
        subscriber_peer: SessionPeer,
        subscription: DownstreamSubscription,
        delivery_control: DeliveryControl,
    ) -> Option<DownstreamRunnerSignals> {
        let track_key = subscription.track_key.clone();
        let mut track = self.track_mut(entry)?;
        if subscriber_peer == SessionPeer::Relay && !track.serves_relay_consumers() {
            return None;
        }
        let (consumer, signals) = Consumer::new(subscription, subscriber_peer, delivery_control);
        let key = (downstream_session_id, downstream_subscribe_id);
        track.consumers.insert(key, consumer);
        track.report_upstream_forward(&track_key);
        self.consumer_tracks.insert(key, track_key);
        Some(signals)
    }

    /// The subscription and delivery control an update applies to: of a
    /// registered subscription, or of an ended one whose egress still waits
    /// for its resume to be applied.
    pub(crate) fn updatable_subscription(
        &self,
        downstream_session_id: SessionId,
        downstream_subscribe_id: u64,
    ) -> Option<(DownstreamSubscription, DeliveryControl)> {
        let registered =
            self.with_consumer(downstream_session_id, downstream_subscribe_id, |consumer| {
                (consumer.subscription.clone(), consumer.delivery_control())
            });
        registered.or_else(|| {
            let ending = self
                .ending_subscriptions
                .get(&(downstream_session_id, downstream_subscribe_id))?;
            let control = *ending.resuming_delivery.as_ref()?.borrow();
            Some((ending.joinable().subscription.clone(), control))
        })
    }

    /// Applies an update to what `updatable_subscription` names; `false` when
    /// there is none.
    pub(crate) fn update_downstream_delivery(
        &self,
        downstream_session_id: SessionId,
        downstream_subscribe_id: u64,
        requested: DeliveryControl,
        told_largest: Option<Option<Location>>,
    ) -> bool {
        let key = (downstream_session_id, downstream_subscribe_id);
        if let Some(track_key) = self.consumer_tracks.get(&key).map(|entry| entry.clone())
            && let Some(mut track) = self.upstream_tracks.get_mut(&track_key)
            && let Some(consumer) = track.consumers.get_mut(&key)
        {
            consumer.update_delivery(requested, told_largest);
            track.report_upstream_forward(&track_key);
            return true;
        }
        let Some(ending) = self.ending_subscriptions.get(&key) else {
            return false;
        };
        let Some(delivery_control_sender) = &ending.resuming_delivery else {
            return false;
        };
        let mut joinable = ending.joinable();
        apply_delivery(
            delivery_control_sender,
            &mut joinable.subscription,
            requested,
            told_largest,
        );
        joinable.forward = delivery_control_sender.borrow().forward;
        true
    }

    /// `None` when there is no such downstream subscription.
    pub(crate) fn mark_resuming_delivery(
        &self,
        downstream_session_id: SessionId,
        downstream_subscribe_id: u64,
    ) -> Option<ResumingDelivery> {
        self.with_consumer(
            downstream_session_id,
            downstream_subscribe_id,
            Consumer::mark_resuming,
        )
    }

    pub(crate) fn remove_downstream_subscription(
        &self,
        downstream_session_id: SessionId,
        downstream_subscribe_id: u64,
    ) -> Option<RemovedDownstreamSubscription> {
        self.end_downstream_subscription(downstream_session_id, downstream_subscribe_id, None)
    }

    pub(crate) fn end_downstream_subscription(
        &self,
        downstream_session_id: SessionId,
        downstream_subscribe_id: u64,
        end: Option<PublishDoneReason>,
    ) -> Option<RemovedDownstreamSubscription> {
        let key = (downstream_session_id, downstream_subscribe_id);
        self.ending_subscriptions.remove(&key);
        let track_key = self.consumer_tracks.get(&key)?.clone();
        let Entry::Occupied(mut entry) = self.upstream_tracks.entry(track_key.clone()) else {
            self.consumer_tracks.remove(&key);
            return None;
        };
        let track = entry.get_mut();
        // Dropping the consumer stops its runner without PUBLISH_DONE: the
        // subscriber ended the subscription (draft-14 §5.1).
        match (track.consumers.remove(&key), end) {
            (Some(consumer), Some(end)) => self.end_consumer(key, consumer, end),
            (Some(_), None) => {
                self.consumer_tracks.remove(&key);
            }
            (None, _) => {
                self.consumer_tracks.remove(&key);
                return None;
            }
        }
        let released_upstream_subscriptions = self.release_unwanted_producers(entry);
        Some(RemovedDownstreamSubscription {
            track_key,
            released_upstream_subscriptions,
        })
    }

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
        if !track.producers.is_empty() {
            track.report_upstream_forward(&track_key);
        } else if !downstream_remains {
            self.end_downstream_subscriptions(track, PublishDoneReason::publisher_session_closed());
            entry.remove();
        } else if had_producers {
            let end = PublishDoneReason::publisher_session_closed();
            let decision = track.last_producer_left(end, self.can_look_up());
            self.apply(entry, decision);
        }
        released_upstream_subscriptions
    }

    /// Split horizon: ends the relay consumers of a track that no client
    /// producer feeds and no attempt that is not overdue can. Client consumers
    /// stay.
    fn end_relay_consumers(&self, track: &mut Track, track_key: &TrackKey) {
        if track.serves_relay_consumers() {
            return;
        }
        let end = track
            .search
            .last_producer_end()
            .filter(|_| track.producers.is_empty())
            .cloned()
            .unwrap_or_else(PublishDoneReason::publisher_session_closed);
        let relay_keys: Vec<_> = track
            .consumers
            .iter()
            .filter(|(_, consumer)| consumer.peer == SessionPeer::Relay)
            .map(|(key, _)| *key)
            .collect();
        for key in relay_keys {
            if let Some(consumer) = track.consumers.remove(&key) {
                self.end_consumer(key, consumer, end.clone());
            }
        }
        track.report_upstream_forward(track_key);
    }

    fn end_downstream_subscriptions(&self, track: &mut Track, end: PublishDoneReason) {
        for (key, consumer) in track.consumers.drain() {
            self.end_consumer(key, consumer, end.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    mod operation_sequences;
    mod rendezvous;

    use super::*;
    use crate::modules::data_plane::cache::track_cache::location;
    use crate::modules::data_plane::ingress::ingest_task::IngestTask;
    use crate::modules::directory::track::ProducerState;
    use crate::modules::session::session_event::SessionEvent;
    use crate::modules::test_support::directory_fixtures::producer_caching;
    use crate::modules::test_support::directory_fixtures::{
        PREFIX_CLIENT, PUBLISHER_SESSION, UPSTREAM_REQUEST_ID, active_upstream, producer,
        producer_with, register_downstream, table_with_upstream, track_key, upstream_carrying,
    };
    use crate::modules::test_support::directory_fixtures::{
        delivery_control, downstream_subscription, namespaces_and_tracks, start_attempt,
    };
    use crate::modules::test_support::mock_session::runner_stopped;
    use crate::modules::test_support::ns;
    use crate::modules::test_support::relay_harness::fixtures::subscription::upstream_subscription;
    use crate::modules::test_support::relay_harness::fixtures::subscription::upstream_subscription_with;
    use tokio::sync::{
        mpsc,
        oneshot::{self, error::TryRecvError},
    };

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
            SessionId::new(6),
            10,
            SessionPeer::Relay,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        );

        // Act
        let (relay_forward, _) = table.register_upstream_subscription(
            track_key.clone(),
            SessionId::new(2),
            published_by(SessionPeer::Relay),
        );
        let (client_forward, _) = table.register_upstream_subscription(
            track_key.clone(),
            SessionId::new(3),
            published_by(SessionPeer::Client),
        );

        // Assert: two relays feeding each other keep no track flowing between them
        assert!(!relay_forward);
        assert!(client_forward);
    }

    fn paused_publisher_of_peer(peer: SessionPeer) -> Arc<InMemoryLocalPubSubDirectory> {
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer_with(ProducerState {
                peer,
                on_demand: true,
                ..active_upstream(SubscriptionInitiator::Publisher)
            }),
        );
        table
    }

    #[tokio::test]
    async fn the_answer_to_an_earlier_resume_does_not_end_a_later_one() {
        // Arrange: the publisher was resumed, paused and resumed again
        let table = paused_publisher_of_peer(SessionPeer::Client);
        let take = || table.take_upstream_forward_update(&track_key(), PUBLISHER_SESSION);
        let (demand, _) = table
            .demand_resume(&track_key(), SessionPeer::Client)
            .unwrap();
        let (_, first) = take().unwrap();
        drop(demand);
        take().unwrap();
        let (_demand, _) = table
            .demand_resume(&track_key(), SessionPeer::Client)
            .unwrap();
        take().unwrap();

        // Act
        table.forward_update_answered(
            &track_key(),
            PUBLISHER_SESSION,
            UPSTREAM_REQUEST_ID,
            None,
            Some(&first.unwrap()),
        );

        // Assert
        assert!(!table.track_state(&track_key()).unwrap().receives_the_track);
    }

    #[tokio::test]
    async fn a_flowing_publisher_split_horizon_hides_does_not_spare_the_wait() {
        // Arrange: a relay sends the track, and a client publisher is paused
        let table = paused_publisher_of_peer(SessionPeer::Client);
        table.take_upstream_forward_update(&track_key(), PUBLISHER_SESSION);
        table.register_upstream_subscription(
            track_key(),
            SessionId::new(2),
            producer_with(ProducerState {
                peer: SessionPeer::Relay,
                ..active_upstream(SubscriptionInitiator::Subscriber)
            }),
        );

        // Act: another relay subscribes, which the first one does not serve
        let demand = table.demand_resume(&track_key(), SessionPeer::Relay);

        // Assert
        assert!(demand.is_some());
    }

    #[tokio::test]
    async fn a_largest_object_of_an_ended_upstream_subscription_is_not_recorded() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        let cache = TrackCacheStore::new().get_or_create(&track_key());
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer_caching(
                active_upstream(SubscriptionInitiator::Publisher),
                cache.clone(),
            ),
        );

        // Act
        table.forward_update_answered(
            &track_key(),
            PUBLISHER_SESSION,
            UPSTREAM_REQUEST_ID + 2,
            Some(location(0, 9)),
            None,
        );

        // Assert
        assert_eq!(cache.largest_known(), None);
    }

    #[tokio::test]
    async fn a_relay_subscriber_does_not_resume_a_relay_publisher() {
        // Arrange
        let table = paused_publisher_of_peer(SessionPeer::Relay);

        // Act
        let demand = table.demand_resume(&track_key(), SessionPeer::Relay);

        // Assert: split horizon
        assert!(demand.is_none());
    }

    #[tokio::test]
    async fn dropping_the_demand_of_an_ended_track_leaves_its_successor_demanded() {
        // Arrange: a demand outlives its track, and the next one is demanded too
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        let paused = || {
            producer_with(ProducerState {
                on_demand: true,
                ..active_upstream(SubscriptionInitiator::Publisher)
            })
        };
        table.register_upstream_subscription(track_key(), PUBLISHER_SESSION, paused());
        let (old_demand, _) = table
            .demand_resume(&track_key(), SessionPeer::Client)
            .unwrap();
        table.upstream_tracks.remove(&track_key());
        table.register_upstream_subscription(track_key(), PUBLISHER_SESSION, paused());
        let (_new_demand, _) = table
            .demand_resume(&track_key(), SessionPeer::Client)
            .unwrap();

        // Act
        drop(old_demand);

        // Assert
        let update = table.take_upstream_forward_update(&track_key(), PUBLISHER_SESSION);
        assert!(
            matches!(update, Some((_, Some(_)))),
            "the new demand is lost"
        );
    }

    #[tokio::test]
    async fn what_a_publisher_reported_outlives_only_the_publishers_that_left() {
        // Arrange: a publisher left, and its successor reported a lower
        // Largest Object before the departure was handled
        let table = InMemoryLocalPubSubDirectory::new();
        let cache_store = TrackCacheStore::new();
        let cache = cache_store.get_or_create(&track_key());
        cache.note_largest(location(0, 9));
        table.publisher_left(&cache_store, &track_key());
        let forgotten = cache.largest_known();
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer_caching(
                ProducerState {
                    subscription: upstream_subscription_with(0, |subscription| {
                        subscription.content_exists = moqt::object::ContentExists::True {
                            location: location(0, 3),
                        };
                    }),
                    ..active_upstream(SubscriptionInitiator::Subscriber)
                },
                cache.clone(),
            ),
        );

        // Act
        table.publisher_left(&cache_store, &track_key());

        // Assert
        assert_eq!(forgotten, None);
        assert_eq!(cache.largest_known(), Some(location(0, 3)));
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
            SessionId::new(100),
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
        assert!(matches!(update, Some((_, Some(_)))));
        assert!(repeated.is_none());
    }

    #[test]
    fn a_relay_namespace_subscription_is_offered_no_track() {
        // Arrange: a draft-14 SUBSCRIBE_NAMESPACE asks for namespaces and tracks
        let table = InMemoryLocalPubSubDirectory::new();

        // Act / Assert
        assert!(!table.offers_track(
            SessionId::new(3),
            &namespaces_and_tracks(SessionPeer::Relay),
            &track_key()
        ));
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
            register_client_publish(
                &table,
                SessionId::new(1),
                &TrackKey::new(ns(track_namespace), "video"),
            );
        }

        // Act
        let matching = table.published_tracks_under(&ns("APP/site1"));

        // Assert
        assert_eq!(matching, [TrackKey::new(ns("APP/site1/cam1"), "video")]);
    }

    #[tokio::test]
    async fn a_track_stays_client_published_while_another_client_publishes_it() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        let track_key = TrackKey::new(ns("room/member"), "video");
        register_client_publish(&table, SessionId::new(1), &track_key);
        register_client_publish(&table, SessionId::new(2), &track_key);
        register_relay_publish(&table, SessionId::new(3), &track_key);

        // Act
        table.remove_session(SessionId::new(1));
        let after_one_client_left = table.has_client_published_track(&track_key);
        table.remove_session(SessionId::new(2));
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
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), Some(largest)),
            delivery_control(true),
        );

        // Assert
        assert!(runner_signals.is_some());
        assert_eq!(
            table.get_downstream_subscription(SessionId::new(2), 100),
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
            SessionId::new(2),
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
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(track_key, None),
            delivery_control(true),
        )
        .unwrap();

        // Act
        let registered =
            table.update_downstream_delivery(SessionId::new(2), 100, delivery_control(false), None);

        // Assert
        assert!(registered);
        assert!(!signals.delivery_control_receiver.borrow().forward);
    }

    #[tokio::test]
    async fn an_update_waiting_for_a_resume_reaches_the_subscription_that_ended_meanwhile() {
        // Arrange: a paused subscription with a resume taken, then ended
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let _signals = register_downstream(
            &table,
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(track_key, None),
            delivery_control(false),
        )
        .unwrap();
        let _resuming = table
            .mark_resuming_delivery(SessionId::new(2), 100)
            .unwrap();
        table.end_downstream_subscription(
            SessionId::new(2),
            100,
            Some(PublishDoneReason::publisher_session_closed()),
        );
        let (_, control) = table
            .updatable_subscription(SessionId::new(2), 100)
            .unwrap();
        let requested = control.requested(128, true, None, Some(location(4, 2)));

        // Act
        let applied = table.update_downstream_delivery(
            SessionId::new(2),
            100,
            requested,
            Some(Some(location(4, 2))),
        );

        // Assert: a Joining FETCH finds what the update changed
        assert!(applied);
        let joinable = table.joinable_subscription(SessionId::new(2), 100).unwrap();
        assert!(joinable.ended && joinable.forward);
        assert_eq!(joinable.subscription.joining_location, Some(location(4, 2)));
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
            SessionId::new(2),
            producer_with(upstream_carrying(properties)),
        );

        // Act
        let admitted = table.admit_new_group_request(&track_key, 0, None);

        // Assert: draft-18 §10.2.13
        assert!(without_dynamic_groups.is_empty());
        let publishers: Vec<SessionId> = admitted.iter().map(|(session, _)| *session).collect();
        assert_eq!(publishers, [SessionId::new(2)]);
    }

    #[tokio::test]
    async fn downstream_subscription_states_report_delivery() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let signals = register_downstream(
            &table,
            SessionId::new(2),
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
        assert_eq!(
            (state.subscriber_session_id, state.request_id),
            (SessionId::new(2), 100)
        );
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
        assert!(table.tracks_fed_by(SUBSCRIBER_SESSION).is_empty());
    }

    #[tokio::test]
    async fn forward_update_for_an_unknown_subscription_is_reported() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let _signals = register_downstream(
            &table,
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(track_key, None),
            delivery_control(true),
        );

        // Act
        let registered =
            table.update_downstream_delivery(SessionId::new(2), 101, delivery_control(false), None);

        // Assert
        assert!(!registered);
    }

    #[tokio::test]
    async fn publisher_disconnect_tells_the_runners_of_its_downstream_subscriptions_why() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let mut runner_stop_receiver = register_downstream(
            &table,
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(track_key, None),
            delivery_control(true),
        )
        .unwrap()
        .stop_receiver;

        // Act
        table.remove_session(SessionId::new(1));

        // Assert
        assert_eq!(
            runner_stop_receiver.try_recv(),
            Ok(PublishDoneReason::publisher_session_closed())
        );
    }

    #[tokio::test]
    async fn a_malformed_track_ends_its_subscriptions_with_malformed_track() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let mut runner_stop_receiver = register_downstream(
            &table,
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap()
        .stop_receiver;

        // Act
        let released = table.remove_upstream_track(&track_key);

        // Assert: draft-18 §2.4.2
        assert_eq!(released.len(), 1);
        assert_eq!(
            runner_stop_receiver.try_recv(),
            Ok(PublishDoneReason::malformed_track())
        );
        assert!(table.downstream_subscription_states().is_empty());
    }

    #[tokio::test]
    async fn registration_for_a_removed_upstream_yields_no_runner() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        table.remove_session(SessionId::new(1));

        // Act
        let runner_signals = register_downstream(
            &table,
            SessionId::new(2),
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
                        SessionId::new(2),
                        100,
                        SessionPeer::Client,
                        downstream_subscription(track_key, None),
                        delivery_control(true),
                    )
                    .map(|signals| signals.stop_receiver)
                }
            });
            let remove = tokio::spawn({
                let table = table.clone();
                async move {
                    barrier.wait().await;
                    table.remove_session(SessionId::new(1));
                }
            });
            let registered = register.await.unwrap();
            remove.await.unwrap();

            // Assert
            if let Some(mut runner_stop_receiver) = registered {
                assert_eq!(
                    runner_stop_receiver.try_recv(),
                    Ok(PublishDoneReason::publisher_session_closed())
                );
            }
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
                SessionId::new(2),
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
                        SessionId::new(3),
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
                    table.remove_downstream_subscription(SessionId::new(2), 100)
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

    const SUBSCRIBER_SESSION: SessionId = SessionId::new(2);
    const SECOND_PUBLISHER_SESSION: SessionId = SessionId::new(3);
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
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap()
        .stop_receiver;
        let attempt = start_attempt(&table, &entry, Attempt::EXACT_CLIENT);

        // Act
        table.remove_session(PUBLISHER_SESSION);
        let taken = table.add_upstream_subscription_to_track(
            &entry,
            SECOND_PUBLISHER_SESSION,
            producer(SubscriptionInitiator::Subscriber),
        );
        let ended = table.pending_producer_ended(&entry, None, attempt);

        // Assert: the subscriber goes on with the publisher that answered
        assert_eq!(taken, ProducerJoin::Added);
        assert!(!ended);
        assert_eq!(runner_stop_receiver.try_recv(), Err(TryRecvError::Empty));
    }

    #[tokio::test]
    async fn a_track_whose_last_producer_ends_does_not_wait_for_a_prefix_publisher_subscribe() {
        // Arrange: the only pending SUBSCRIBE is to a publisher of an ancestor namespace
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let entry = table.track_entry(&track_key).unwrap();
        let mut runner_stop_receiver = register_downstream(
            &table,
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap()
        .stop_receiver;
        start_attempt(&table, &entry, PREFIX_CLIENT);

        // Act: the last producer ends its subscription
        let ended = table.end_upstream_subscription(
            PUBLISHER_SESSION,
            UPSTREAM_REQUEST_ID,
            PublishDoneReason::publisher_session_closed(),
        );

        // Assert: the subscriber ends at once without waiting for the prefix publisher
        assert_eq!(ended, Some(track_key.clone()));
        assert_eq!(
            runner_stop_receiver.try_recv(),
            Ok(PublishDoneReason::publisher_session_closed())
        );
        assert!(!table.upstream_tracks.contains_key(&track_key));
    }

    #[tokio::test]
    async fn a_subscribe_finding_a_track_kept_for_a_subscribe_in_flight_waits_for_its_answer() {
        // Arrange: the last producer left while an upstream SUBSCRIBE is unanswered
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let table = Arc::new(table);
        let entry = table.track_entry(&track_key).unwrap();
        register_downstream(
            &table,
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap();
        start_attempt(&table, &entry, Attempt::EXACT_CLIENT);
        table.remove_session(PUBLISHER_SESSION);

        // Act
        let TrackLookup::Creating(creation, _reservation) =
            table.track_or_begin_creation(&track_key, SUBSCRIBER_SESSION, SessionPeer::Client)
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
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap()
        .stop_receiver;
        let attempt = start_attempt(&table, &entry, Attempt::EXACT_CLIENT);
        table.remove_session(PUBLISHER_SESSION);
        let kept = runner_stop_receiver.try_recv() == Err(TryRecvError::Empty);
        let TrackLookup::Creating(creation, _reservation) =
            table.track_or_begin_creation(&track_key, SUBSCRIBER_SESSION, SessionPeer::Client)
        else {
            panic!("a track without a producer is being created");
        };

        // Act
        let ended =
            table.pending_producer_ended(&entry, Some(creation_failure("refused")), attempt);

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
            SessionId::new(2),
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
            SessionId::new(2),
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
            SessionId::new(4),
            producer_with(ProducerState {
                subscription: upstream_subscription(45),
                ..active_upstream(SubscriptionInitiator::Publisher)
            }),
        );
        register_downstream(
            &table,
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap();

        // Act
        let removed = table
            .remove_downstream_subscription(SessionId::new(2), 100)
            .unwrap();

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
            Some(vec![SessionId::new(4)])
        );
    }

    const RELAY_PUBLISHER_SESSION: SessionId = SessionId::new(5);
    const RELAY_SUBSCRIBER_SESSION: SessionId = SessionId::new(6);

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
            SessionId::new(2),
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
        let removed = table
            .remove_downstream_subscription(SessionId::new(2), 100)
            .unwrap();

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
        // Arrange: a relay publisher, a prefix-matched publisher still joining,
        // a client consumer and a relay consumer
        let table = InMemoryLocalPubSubDirectory::new();
        let track_key = TrackKey::new(ns("ns"), "track");
        add_relay_publisher(&table, &track_key);
        let entry = table.track_entry(&track_key).unwrap();
        start_attempt(&table, &entry, PREFIX_CLIENT);
        register_downstream(
            &table,
            SessionId::new(2),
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
        table.remove_downstream_subscription(SessionId::new(2), 100);

        // Assert
        assert_eq!(
            relay_runner_stop_receiver.try_recv(),
            Ok(PublishDoneReason::publisher_session_closed())
        );
        assert!(table.upstream_tracks.is_empty());
        assert!(table.downstream_subscription_states().is_empty());
    }

    fn add_published_relay_producer(table: &InMemoryLocalPubSubDirectory, track_key: &TrackKey) {
        table.register_upstream_subscription(
            track_key.clone(),
            RELAY_PUBLISHER_SESSION,
            producer_with(ProducerState {
                subscription: upstream_subscription(46),
                peer: SessionPeer::Relay,
                ..active_upstream(SubscriptionInitiator::Publisher)
            }),
        );
    }

    fn track_with_client_and_relay_producers() -> (
        InMemoryLocalPubSubDirectory,
        TrackKey,
        oneshot::Receiver<PublishDoneReason>,
        oneshot::Receiver<PublishDoneReason>,
    ) {
        let table = InMemoryLocalPubSubDirectory::new();
        let track_key = TrackKey::new(ns("ns"), "track");
        register_client_publish(&table, PUBLISHER_SESSION, &track_key);
        add_published_relay_producer(&table, &track_key);
        let client_consumer = register_downstream(
            &table,
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap()
        .stop_receiver;
        let relay_consumer = register_downstream(
            &table,
            RELAY_SUBSCRIBER_SESSION,
            200,
            SessionPeer::Relay,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap()
        .stop_receiver;
        (table, track_key, client_consumer, relay_consumer)
    }

    #[tokio::test]
    async fn a_client_publisher_ending_its_subscription_ends_relay_consumers_relays_still_feed() {
        // Arrange: a client producer, a relay producer, a client consumer and a relay consumer
        let (table, track_key, mut client_consumer, mut relay_consumer) =
            track_with_client_and_relay_producers();

        // Act
        let ended = table.end_upstream_subscription(
            PUBLISHER_SESSION,
            UPSTREAM_REQUEST_ID,
            PublishDoneReason::publisher_session_closed(),
        );

        // Assert: the relay consumer stops, the client consumer keeps running and the relay producer stays
        assert_eq!(ended, Some(track_key.clone()));
        assert_eq!(
            relay_consumer.try_recv(),
            Ok(PublishDoneReason::publisher_session_closed())
        );
        assert_eq!(client_consumer.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(
            table
                .track_state(&track_key)
                .map(|track| track.producers.into_keys().collect::<Vec<_>>()),
            Some(vec![RELAY_PUBLISHER_SESSION])
        );
    }

    #[tokio::test]
    async fn a_client_publisher_session_closing_ends_relay_consumers_relays_still_feed() {
        // Arrange: a client producer, a relay producer, a client consumer and a relay consumer
        let (table, track_key, mut client_consumer, mut relay_consumer) =
            track_with_client_and_relay_producers();

        // Act
        let removed = table.remove_session(PUBLISHER_SESSION);

        // Assert: the relay consumer stops, the client consumer keeps running and the relay producer stays
        assert_eq!(removed.upstream_track_keys, vec![track_key.clone()]);
        assert_eq!(
            relay_consumer.try_recv(),
            Ok(PublishDoneReason::publisher_session_closed())
        );
        assert_eq!(client_consumer.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(
            table
                .track_state(&track_key)
                .map(|track| track.producers.into_keys().collect::<Vec<_>>()),
            Some(vec![RELAY_PUBLISHER_SESSION])
        );
    }

    #[tokio::test]
    async fn a_pending_producer_keeps_a_relay_consumer_until_it_fails() {
        // Arrange: the client producer leaves while an upstream SUBSCRIBE is pending
        let (table, track_key, mut client_consumer, mut relay_consumer) =
            track_with_client_and_relay_producers();
        let entry = table.track_entry(&track_key).unwrap();
        let attempt = start_attempt(&table, &entry, Attempt::EXACT_CLIENT);
        table.end_upstream_subscription(
            PUBLISHER_SESSION,
            UPSTREAM_REQUEST_ID,
            PublishDoneReason::publisher_session_closed(),
        );
        assert_eq!(relay_consumer.try_recv(), Err(TryRecvError::Empty));

        // Act: the pending producer fails
        let ended =
            table.pending_producer_ended(&entry, Some(creation_failure("refused")), attempt);

        // Assert: the relay consumer ends, the client consumer keeps running and the relay producer stays
        assert!(!ended);
        assert_eq!(
            relay_consumer.try_recv(),
            Ok(PublishDoneReason::publisher_session_closed())
        );
        assert_eq!(client_consumer.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(
            table
                .track_state(&track_key)
                .map(|track| track.producers.into_keys().collect::<Vec<_>>()),
            Some(vec![RELAY_PUBLISHER_SESSION])
        );
    }

    #[tokio::test]
    async fn a_pending_producer_keeps_a_relay_consumer_when_a_client_publisher_joins() {
        // Arrange: the client producer leaves while an upstream SUBSCRIBE is pending
        let (table, track_key, mut client_consumer, mut relay_consumer) =
            track_with_client_and_relay_producers();
        let entry = table.track_entry(&track_key).unwrap();
        let attempt = start_attempt(&table, &entry, Attempt::EXACT_CLIENT);
        table.end_upstream_subscription(
            PUBLISHER_SESSION,
            UPSTREAM_REQUEST_ID,
            PublishDoneReason::publisher_session_closed(),
        );

        // Act: a client publisher joins and the pending producer ends
        let joined = table.add_upstream_subscription_to_track(
            &entry,
            SECOND_PUBLISHER_SESSION,
            producer_with(ProducerState {
                subscription: upstream_subscription(SECOND_UPSTREAM_REQUEST_ID),
                ..active_upstream(SubscriptionInitiator::Publisher)
            }),
        );
        let ended = table.pending_producer_ended(&entry, None, attempt);

        // Assert: the relay consumer stays because a client producer feeds the track
        assert_eq!(joined, ProducerJoin::Added);
        assert!(!ended);
        assert_eq!(relay_consumer.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(client_consumer.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(
            table
                .track_state(&track_key)
                .map(|track| track.producers.into_keys().collect::<Vec<_>>()),
            Some(vec![SECOND_PUBLISHER_SESSION, RELAY_PUBLISHER_SESSION])
        );
    }

    #[tokio::test]
    async fn a_relay_subscriber_is_not_registered_on_a_track_fed_only_by_relays() {
        // Arrange: only a relay feeds the track and no upstream SUBSCRIBE is pending
        let table = InMemoryLocalPubSubDirectory::new();
        let track_key = TrackKey::new(ns("ns"), "track");
        add_relay_publisher(&table, &track_key);

        // Act
        let runner = register_downstream(
            &table,
            RELAY_SUBSCRIBER_SESSION,
            200,
            SessionPeer::Relay,
            downstream_subscription(track_key, None),
            delivery_control(true),
        );

        // Assert
        assert!(runner.is_none());
        assert!(table.downstream_subscription_states().is_empty());
    }

    #[tokio::test]
    async fn two_relays_do_not_keep_feeding_a_track_after_their_publishers_leave() {
        // Arrange: each relay has the other as a relay producer and a relay consumer
        const RELAY0_PUBLISHER: SessionId = SessionId::new(11);
        const RELAY0_SUBSCRIBER: SessionId = SessionId::new(21);
        const RELAY1_PUBLISHER: SessionId = SessionId::new(12);
        const RELAY1_SUBSCRIBER: SessionId = SessionId::new(22);
        const RELAY_PRODUCER_REQUEST_ID: u64 = 60;
        let track_key = TrackKey::new(ns("ns"), "track");
        let relay1 = InMemoryLocalPubSubDirectory::new();
        register_client_publish(&relay1, PUBLISHER_SESSION, &track_key);
        relay1.register_upstream_subscription(
            track_key.clone(),
            RELAY0_PUBLISHER,
            producer_with(ProducerState {
                subscription: upstream_subscription(RELAY_PRODUCER_REQUEST_ID),
                peer: SessionPeer::Relay,
                ..active_upstream(SubscriptionInitiator::Publisher)
            }),
        );
        let mut relay1_consumer = register_downstream(
            &relay1,
            RELAY0_SUBSCRIBER,
            200,
            SessionPeer::Relay,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap()
        .stop_receiver;
        let relay0 = InMemoryLocalPubSubDirectory::new();
        register_client_publish(&relay0, SessionId::new(2), &track_key);
        relay0.register_upstream_subscription(
            track_key.clone(),
            RELAY1_PUBLISHER,
            producer_with(ProducerState {
                subscription: upstream_subscription(RELAY_PRODUCER_REQUEST_ID + 1),
                peer: SessionPeer::Relay,
                ..active_upstream(SubscriptionInitiator::Publisher)
            }),
        );
        let mut relay0_consumer = register_downstream(
            &relay0,
            RELAY1_SUBSCRIBER,
            201,
            SessionPeer::Relay,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap()
        .stop_receiver;

        // Act: the old publisher leaves relay-1 and its PUBLISH_DONE reaches relay-0
        relay1.end_upstream_subscription(
            PUBLISHER_SESSION,
            UPSTREAM_REQUEST_ID,
            PublishDoneReason::publisher_session_closed(),
        );
        let ended = relay1_consumer
            .try_recv()
            .expect("relay-1 ends its relay consumer");
        relay0.end_upstream_subscription(
            RELAY1_PUBLISHER,
            RELAY_PRODUCER_REQUEST_ID + 1,
            ended.clone(),
        );
        let relay0_keeps_consumer = relay0_consumer.try_recv() == Err(TryRecvError::Empty);
        // Act: the new publisher leaves relay-0 and its PUBLISH_DONE reaches relay-1
        relay0.end_upstream_subscription(
            SessionId::new(2),
            UPSTREAM_REQUEST_ID,
            PublishDoneReason::publisher_session_closed(),
        );
        let ended = relay0_consumer
            .try_recv()
            .expect("relay-0 ends its relay consumer");
        relay1.end_upstream_subscription(RELAY0_PUBLISHER, RELAY_PRODUCER_REQUEST_ID, ended);

        // Assert: neither relay keeps a track for the other
        assert!(relay0_keeps_consumer);
        assert!(!relay1.has_track(&track_key));
        assert!(!relay0.has_track(&track_key));
    }

    #[tokio::test]
    async fn a_relay_publisher_is_wanted_only_on_tracks_a_client_watches() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        for (track_name, subscriber_peer) in [
            ("client_watched", SessionPeer::Client),
            ("relay_watched", SessionPeer::Relay),
        ] {
            let track_key = TrackKey::new(ns("ns"), track_name);
            table.register_upstream_subscription(
                track_key.clone(),
                PUBLISHER_SESSION,
                producer(SubscriptionInitiator::Subscriber),
            );
            register_downstream(
                &table,
                SessionId::new(2),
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
            &ns("ns"),
            SessionPeer::Relay,
            Some(RELAY_PUBLISHER_SESSION),
        ));
        let mut client_tracks = keys(table.tracks_wanting_publisher(
            &ns("ns"),
            SessionPeer::Client,
            Some(RELAY_PUBLISHER_SESSION),
        ));
        client_tracks.sort_by(|a, b| a.track_name.cmp(&b.track_name));

        // Assert
        assert_eq!(
            relay_tracks,
            vec![TrackKey::new(ns("ns"), "client_watched")]
        );
        assert_eq!(
            client_tracks,
            vec![
                TrackKey::new(ns("ns"), "client_watched"),
                TrackKey::new(ns("ns"), "relay_watched")
            ]
        );
        assert_eq!(table.watched_namespaces(), HashSet::from([ns("ns")]));
    }

    #[tokio::test]
    async fn a_namespace_announced_wants_the_tracks_under_it() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        for track_namespace in ["room/member", "roomX/member"] {
            let track_key = TrackKey::new(ns(track_namespace), "video");
            table.register_upstream_subscription(
                track_key.clone(),
                PUBLISHER_SESSION,
                producer(SubscriptionInitiator::Subscriber),
            );
            register_downstream(
                &table,
                SessionId::new(2),
                100 + track_namespace.len() as u64,
                SessionPeer::Client,
                downstream_subscription(track_key, None),
                delivery_control(true),
            )
            .unwrap();
        }

        // Act
        let wanting: Vec<TrackKey> = table
            .tracks_wanting_publisher(&ns("room"), SessionPeer::Client, None)
            .into_iter()
            .map(|entry| entry.track_key)
            .collect();

        // Assert
        assert_eq!(wanting, vec![TrackKey::new(ns("room/member"), "video")]);
    }

    #[tokio::test]
    async fn finds_the_upstream_track_separately_from_publishers() {
        // Arrange
        let table = InMemoryLocalPubSubDirectory::new();
        let track_key = TrackKey::new(ns("room/member"), "video");
        table.register_upstream_subscription(
            track_key.clone(),
            SessionId::new(1),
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
            Some(vec![SessionId::new(1)])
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
        let TrackLookup::Started(creation, reservation, _) =
            table.track_or_begin_creation(&track_key(), SUBSCRIBER_SESSION, SessionPeer::Client)
        else {
            panic!("the first SUBSCRIBE starts the creation");
        };
        assert!(matches!(
            table.track_or_begin_creation(&track_key(), SUBSCRIBER_SESSION, SessionPeer::Client),
            TrackLookup::Creating(..)
        ));
        assert!(table.track_state(&track_key()).is_none());
        start_attempt(&table, reservation.entry(), Attempt::EXACT_CLIENT);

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
            table.track_or_begin_creation(&track_key(), SUBSCRIBER_SESSION, SessionPeer::Client),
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
            table.track_or_begin_creation(&track_key(), SUBSCRIBER_SESSION, SessionPeer::Client)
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
        let TrackLookup::Started(creation, reservation, lookup) =
            table.track_or_begin_creation(&track_key(), SUBSCRIBER_SESSION, SessionPeer::Client)
        else {
            panic!("the first SUBSCRIBE starts the creation");
        };
        start_attempt(&table, reservation.entry(), Attempt::EXACT_CLIENT);

        // Act
        table.pending_producer_ended(reservation.entry(), Some(creation_failure("none")), lookup);

        // Assert
        assert_eq!(*creation.borrow(), CreationState::Creating);
        assert!(table.upstream_tracks.contains_key(&track_key()));
    }

    #[tokio::test]
    async fn a_creation_whose_subscribes_all_fail_ends_with_the_last_failure() {
        // Arrange
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        let TrackLookup::Started(creation, reservation, lookup) =
            table.track_or_begin_creation(&track_key(), SUBSCRIBER_SESSION, SessionPeer::Client)
        else {
            panic!("the first SUBSCRIBE starts the creation");
        };
        let [first, last] =
            [(); 2].map(|()| start_attempt(&table, reservation.entry(), Attempt::EXACT_CLIENT));
        table.pending_producer_ended(reservation.entry(), None, lookup);

        // Act
        table.pending_producer_ended(reservation.entry(), Some(creation_failure("first")), first);
        let kept_after_first = table.upstream_tracks.contains_key(&track_key());
        table.pending_producer_ended(reservation.entry(), Some(creation_failure("last")), last);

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
        let TrackLookup::Started(creation, reservation, _) =
            table.track_or_begin_creation(&track_key(), SUBSCRIBER_SESSION, SessionPeer::Client)
        else {
            panic!("the first SUBSCRIBE starts the creation");
        };
        let attempt = start_attempt(&table, reservation.entry(), Attempt::EXACT_CLIENT);

        // Act
        table.register_upstream_subscription(
            track_key(),
            PUBLISHER_SESSION,
            producer(SubscriptionInitiator::Publisher),
        );
        table.pending_producer_ended(
            reservation.entry(),
            Some(creation_failure("refused")),
            attempt,
        );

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
            table.track_or_begin_creation(&track_key(), SUBSCRIBER_SESSION, SessionPeer::Client)
        else {
            panic!("a fed track is ready");
        };

        let entry = reservation.entry().clone();

        // Act / Assert
        assert!(table.track_takes_publisher(&entry, SessionId::new(3), SessionPeer::Client));
        drop(reservation);
        assert!(!table.track_takes_publisher(&entry, SessionId::new(3), SessionPeer::Client));
    }

    fn recreated_after_a_client_found_it() -> (
        Arc<InMemoryLocalPubSubDirectory>,
        TrackReservation,
        TrackReservation,
    ) {
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Publisher);
        let table = Arc::new(table);
        let TrackLookup::Ready(_, found) =
            table.track_or_begin_creation(&track_key, SUBSCRIBER_SESSION, SessionPeer::Client)
        else {
            panic!("a fed track is ready");
        };
        table.remove_session(PUBLISHER_SESSION);
        let TrackLookup::Started(_, recreating, _) =
            table.track_or_begin_creation(&track_key, SUBSCRIBER_SESSION, SessionPeer::Relay)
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
            SessionId::new(2),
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
            SessionId::new(3),
            producer(SubscriptionInitiator::Subscriber),
        );
        let TrackLookup::Ready(_, found_again) =
            table.track_or_begin_creation(&track_key(), SUBSCRIBER_SESSION, SessionPeer::Client)
        else {
            panic!("the track created again is ready");
        };

        // Act
        drop(found);

        // Assert: the client that found it again still wants relay publishers
        assert!(table.track_takes_publisher(
            found_again.entry(),
            SessionId::new(4),
            SessionPeer::Relay
        ));
    }

    #[tokio::test]
    async fn an_answer_to_the_removed_track_does_not_feed_the_one_created_again() {
        // Arrange
        let (table, found, recreating) = recreated_after_a_client_found_it();

        // Act
        let taken = table.add_upstream_subscription_to_track(
            found.entry(),
            SessionId::new(3),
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
        let forwarding = table.begin_forwarded_publish(&track_key(), SessionId::new(2));
        let second = table.begin_forwarded_publish(&track_key(), SessionId::new(2));

        // Assert
        assert!(forwarding.is_some());
        assert!(second.is_none());
        drop(forwarding);
        assert!(
            table
                .begin_forwarded_publish(&track_key(), SessionId::new(2))
                .is_some()
        );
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
        register_client_publish(
            &table,
            SessionId::new(1),
            &TrackKey::new(ns("room/member"), "video"),
        );
        register_relay_publish(
            &table,
            SessionId::new(2),
            &TrackKey::new(ns("room/member"), "video"),
        );
        register_client_publish(
            &table,
            SessionId::new(3),
            &TrackKey::new(ns("room/other"), "video"),
        );
        register_client_publish(
            &table,
            SessionId::new(4),
            &TrackKey::new(ns("room/member"), "audio"),
        );

        // Act
        let publishers = table.client_track_publishers(&TrackKey::new(ns("room/member"), "video"));

        // Assert: a relay's PUBLISH is found through the route registry instead
        assert_eq!(publishers, BTreeSet::from([SessionId::new(1)]));
    }

    #[tokio::test]
    async fn a_second_upstream_subscribe_to_a_publisher_waits_for_the_one_in_flight() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let entry = table.track_entry(&track_key).unwrap();
        let attempt = start_attempt(&table, &entry, Attempt::EXACT_CLIENT);
        table.begin_upstream_subscribe(&entry, SECOND_PUBLISHER_SESSION, attempt);

        // Act
        let second = table.begin_upstream_subscribe(&entry, SECOND_PUBLISHER_SESSION, attempt);

        // Assert
        assert!(!second);
    }

    #[tokio::test]
    async fn a_publish_done_before_the_producer_joins_leaves_its_sender_nothing_to_end() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let entry = table.track_entry(&track_key).unwrap();
        let attempt = start_attempt(&table, &entry, Attempt::EXACT_CLIENT);
        table.begin_upstream_subscribe(&entry, SECOND_PUBLISHER_SESSION, attempt);

        // Act
        let drained = table.drain_upstream_subscription(
            SECOND_PUBLISHER_SESSION,
            SECOND_UPSTREAM_REQUEST_ID,
            UpstreamEnd {
                reason: PublishDoneReason::publisher_session_closed(),
                stream_count: 0,
            },
        );

        // Assert: a producer joining from here on ends through its ingest only
        assert!(drained.is_ok());
    }

    #[tokio::test]
    async fn an_upstream_subscribe_to_a_publisher_can_start_again_once_the_last_one_ended() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let entry = table.track_entry(&track_key).unwrap();
        let attempt = start_attempt(&table, &entry, Attempt::EXACT_CLIENT);
        table.begin_upstream_subscribe(&entry, SECOND_PUBLISHER_SESSION, attempt);
        table.end_upstream_subscribe(&entry, SECOND_PUBLISHER_SESSION);

        // Act
        let after_end = table.begin_upstream_subscribe(&entry, SECOND_PUBLISHER_SESSION, attempt);

        // Assert
        assert!(after_end);
    }

    #[tokio::test]
    async fn the_last_subscriber_leaving_keeps_a_published_track() {
        // Arrange
        let (table, track_key) = published_track_with_one_subscriber(false);

        // Act
        let removed = table
            .remove_downstream_subscription(SessionId::new(2), 100)
            .unwrap();

        // Assert
        assert!(released_request_ids(&removed).is_empty());
        assert!(table.has_client_published_track(&track_key));
    }

    #[tokio::test]
    async fn the_last_subscriber_leaving_a_draining_relay_releases_the_publish() {
        // Arrange
        let (table, track_key) = published_track_with_one_subscriber(true);

        // Act
        let removed = table
            .remove_downstream_subscription(SessionId::new(2), 100)
            .unwrap();

        // Assert
        assert_eq!(
            released_request_ids(&removed),
            vec![(PUBLISHER_SESSION, UPSTREAM_REQUEST_ID)]
        );
        assert!(!table.has_client_published_track(&track_key));
    }

    #[tokio::test]
    async fn a_track_kept_for_a_subscribe_in_flight_does_not_end_with_a_failure_from_its_creation()
    {
        // Arrange
        let table = Arc::new(InMemoryLocalPubSubDirectory::new());
        let TrackLookup::Started(_creation, reservation, lookup) =
            table.track_or_begin_creation(&track_key(), SUBSCRIBER_SESSION, SessionPeer::Client)
        else {
            panic!("started");
        };
        let entry = reservation.entry().clone();
        let [first, second] =
            [(); 2].map(|()| start_attempt(&table, &entry, Attempt::EXACT_CLIENT));
        table.pending_producer_ended(&entry, None, lookup);
        table.pending_producer_ended(&entry, Some(creation_failure("refused long ago")), first);
        assert_eq!(
            table.add_upstream_subscription_to_track(
                &entry,
                PUBLISHER_SESSION,
                producer(SubscriptionInitiator::Subscriber),
            ),
            ProducerJoin::Added
        );
        table.pending_producer_ended(&entry, None, second);
        let third = start_attempt(&table, &entry, Attempt::EXACT_CLIENT);
        table.remove_session(PUBLISHER_SESSION);
        let TrackLookup::Creating(creation, _second) =
            table.track_or_begin_creation(&track_key(), SUBSCRIBER_SESSION, SessionPeer::Client)
        else {
            panic!("creating");
        };

        // Act
        table.pending_producer_ended(&entry, None, third);

        // Assert
        assert_eq!(
            *creation.borrow(),
            CreationState::Failed(CreationFailure::publisher_not_found())
        );
    }

    #[tokio::test]
    async fn a_publish_handoff_that_timed_out_late_leaves_a_later_one_waiting() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let table = Arc::new(table);
        let entry = table.track_entry(&track_key).unwrap();
        let mut stop = register_downstream(
            &table,
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap()
        .stop_receiver;
        let prefix = start_attempt(&table, &entry, PREFIX_CLIENT);
        table.begin_upstream_subscribe(&entry, SECOND_PUBLISHER_SESSION, prefix);
        let first = table
            .take_by_publish(&entry, SECOND_PUBLISHER_SESSION)
            .unwrap();
        table.publish_handled(SECOND_PUBLISHER_SESSION, &track_key);
        let exact = start_attempt(&table, &entry, Attempt::EXACT_CLIENT);
        table.begin_upstream_subscribe(&entry, SECOND_PUBLISHER_SESSION, exact);
        table.take_by_publish(&entry, SECOND_PUBLISHER_SESSION);

        // Act
        let first_timed_out = table.give_up_publish_wait(&entry, SECOND_PUBLISHER_SESSION, first);
        table.publish_handled(SECOND_PUBLISHER_SESSION, &track_key);
        table.remove_session(PUBLISHER_SESSION);

        // Assert
        assert!(!first_timed_out);
        assert_eq!(
            stop.try_recv(),
            Ok(PublishDoneReason::publisher_session_closed())
        );
    }

    #[tokio::test]
    async fn an_ended_subscription_stays_joinable_until_its_runner_drops_the_guard() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let largest = moqt::object::Location {
            group_id: 0,
            object_id: 0,
        };
        let signals = register_downstream(
            &table,
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), Some(largest)),
            delivery_control(false),
        )
        .unwrap();

        // Act: the upstream ends while the runner has yet to send PUBLISH_DONE
        table.remove_session(PUBLISHER_SESSION);

        // Assert: only the joining lookup still finds the subscription
        assert!(
            table
                .get_downstream_subscription(SessionId::new(2), 100)
                .is_none()
        );
        assert!(
            table
                .downstream_delivery_control(SessionId::new(2), 100)
                .is_none()
        );
        assert!(table.downstream_subscription_states().is_empty());
        assert_eq!(
            table.joinable_subscription(SessionId::new(2), 100),
            Some(JoinableSubscription {
                subscription: downstream_subscription(track_key, Some(largest)),
                forward: false,
                ended: true,
            })
        );

        // Act: the runner finishes and drops its guard after PUBLISH_DONE
        drop(signals);

        // Assert
        assert!(
            table
                .joinable_subscription(SessionId::new(2), 100)
                .is_none()
        );
        assert_eq!(table.ending_subscription_count(), 0);
    }

    #[tokio::test]
    async fn unsubscribe_removes_an_ended_subscriptions_joining_state() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let signals = register_downstream(
            &table,
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(track_key, None),
            delivery_control(true),
        )
        .unwrap();
        table.remove_session(PUBLISHER_SESSION);
        assert!(
            table
                .joinable_subscription(SessionId::new(2), 100)
                .is_some()
        );

        // Act
        let removed = table.remove_downstream_subscription(SessionId::new(2), 100);

        // Assert
        assert!(removed.is_none());
        assert!(
            table
                .joinable_subscription(SessionId::new(2), 100)
                .is_none()
        );
        drop(signals);
    }

    #[tokio::test]
    async fn the_subscriber_session_leaving_removes_its_ended_subscriptions() {
        // Arrange
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let signals = register_downstream(
            &table,
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(track_key, None),
            delivery_control(true),
        )
        .unwrap();
        table.remove_session(PUBLISHER_SESSION);
        assert!(
            table
                .joinable_subscription(SessionId::new(2), 100)
                .is_some()
        );

        // Act
        table.remove_session(SessionId::new(2));

        // Assert: nothing is left after both sessions leave
        assert!(
            table
                .joinable_subscription(SessionId::new(2), 100)
                .is_none()
        );
        assert_eq!(table.ending_subscription_count(), 0);
        drop(signals);
    }

    #[tokio::test]
    async fn a_late_guard_drop_leaves_a_reused_request_ids_ending_state() {
        // Arrange: a subscription ends, then a new one reuses its request ID
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Subscriber);
        let old_signals = register_downstream(
            &table,
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap();
        table.remove_session(PUBLISHER_SESSION);
        table.register_upstream_subscription(
            track_key.clone(),
            PUBLISHER_SESSION,
            producer(SubscriptionInitiator::Subscriber),
        );
        let new_signals = register_downstream(
            &table,
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(track_key, None),
            delivery_control(true),
        )
        .unwrap();
        table.remove_session(PUBLISHER_SESSION);
        assert!(
            table
                .joinable_subscription(SessionId::new(2), 100)
                .is_some()
        );

        // Act
        drop(old_signals);

        // Assert: the reused request ID keeps its own join state
        assert!(
            table
                .joinable_subscription(SessionId::new(2), 100)
                .is_some()
        );
        drop(new_signals);
        assert!(
            table
                .joinable_subscription(SessionId::new(2), 100)
                .is_none()
        );
    }

    fn published_track_with_one_subscriber(
        draining: bool,
    ) -> (InMemoryLocalPubSubDirectory, TrackKey) {
        let (table, track_key) = table_with_upstream(SubscriptionInitiator::Publisher);
        if draining {
            table.begin_draining(0);
        }
        register_downstream(
            &table,
            SessionId::new(2),
            100,
            SessionPeer::Client,
            downstream_subscription(track_key.clone(), None),
            delivery_control(true),
        )
        .unwrap();
        (table, track_key)
    }
}

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrdering},
    },
    time::Duration,
};

use tokio::{
    sync::{Notify, broadcast},
    time::Instant,
};

use moqt::{
    TrackProperties,
    fetch::{FetchRangeError, resolve_fetch_range},
    object::{ForwardingPreference, ObjectStatus},
};

#[cfg(test)]
use crate::modules::test_support::{drain_steps::DrainStep, steps::Steps};
use crate::modules::{
    data_plane::cache::{
        cached_object::CachedObject,
        disk_cache::{DiskSink, StoredPayload},
        subgroup_key::SubgroupKey,
    },
    domain::{
        location_cursor::LocationCursor,
        object_cursor::ObjectCursor,
        session_id::SessionId,
        single_preference::{
            CONVERTED_DATAGRAM_SUBGROUPS, SinglePreference, converted_datagram_subgroup,
        },
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TrackMalformed;

const PUBLISHER_GONE_GRACE: Duration = Duration::from_secs(10);

pub(crate) fn location(group_id: u64, object_id: u64) -> moqt::object::Location {
    moqt::object::Location {
        group_id,
        object_id,
    }
}

mod eviction_queues;
mod fetch_cursor;
mod fetch_plan;
mod ingress_stats;
mod ledger;
mod open_subgroup;
mod partial_object;

pub(crate) use eviction_queues::MemoryCapClass;
pub(crate) use fetch_cursor::FetchCursor;
pub(crate) use fetch_plan::PlannedFetch;
pub(crate) use ingress_stats::{IngressCounters, IngressStats};
use ledger::Ledger;
#[cfg(test)]
pub(crate) use ledger::MAX_SUBGROUPS_PER_GROUP;
pub(crate) use open_subgroup::{
    GroupRunsToken, NextDatagram, NextObject, OpenSubgroupGuard, PartialObjectWriter, SubgroupRun,
};
pub(crate) use partial_object::{PIECE_OVERHEAD_BYTES, PartialEnd, PartialObject};

pub(crate) struct TrackCache {
    ledger: RwLock<Ledger>,
    notify: Notify,
    live_ingest_count: AtomicUsize,
    eviction_generation: AtomicU64,
    malformed_at: std::sync::OnceLock<Instant>,
    malformed_notify: Notify,
    latest_live_datagram: AtomicBool,
    single_preferences: std::sync::Mutex<HashMap<SessionId, SinglePreference>>,
    subgroup_opened_sender: broadcast::Sender<SubgroupRun>,
    ingress_stats: IngressStats,
    payload_bytes: AtomicU64,
    /// The sum of `CachedObject::memory_len` over the cached objects.
    memory_bytes: AtomicU64,
    disk: Option<DiskSink>,
    /// The track properties the relay serves downstream; a FETCH served from
    /// the cache once no publisher is left answers with them (draft-18 §2.5).
    track_properties: std::sync::Mutex<ServedTrackProperties>,
    #[cfg(test)]
    pub(crate) steps: Steps<DrainStep>,
}

#[derive(Debug, Default)]
struct ServedTrackProperties {
    publishers: BTreeMap<SessionId, TrackProperties>,
    served: TrackProperties,
}

impl ServedTrackProperties {
    fn follow_the_newest_publisher(&mut self) {
        if let Some((_, track_properties)) = self.publishers.last_key_value() {
            self.served = track_properties.clone();
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CacheOccupancy {
    pub(crate) objects: u64,
    pub(crate) payload_bytes: u64,
}

#[derive(Default)]
struct Eviction {
    removed: Vec<moqt::object::Location>,
    removed_payload_bytes: u64,
    removed_memory_bytes: u64,
    swapped_payload_bytes: u64,
}

impl Eviction {
    fn remove(&mut self, ledger: &mut Ledger, at: moqt::object::Location) {
        if let Some(object) = ledger.remove_object(at) {
            if object.arrival > ledger.forgotten_at {
                ledger.evicted_largest = ledger.evicted_largest.max(Some(at));
            }
            ledger.forget_datagram_arrival(&object);
            ledger.record_evicted(object.subgroup_key(), at.object_id);
            ledger
                .eviction_queues
                .forget_memory((object.received_at, at));
            self.removed_payload_bytes += object.object.payload.len() as u64;
            self.removed_memory_bytes += object.memory_len();
            self.removed.push(at);
        }
    }

    fn keep_only_on_disk(&mut self, ledger: &mut Ledger, at: moqt::object::Location) {
        let Some(object) = ledger.objects().get(&at) else {
            return;
        };
        if object.object.payload.is_empty() {
            return;
        }
        let received_at = object.received_at;
        let freed = object.object.payload.len() as u64;
        let swapped = Arc::new(object.without_memory_payload());
        self.swapped_payload_bytes += freed;
        ledger
            .eviction_queues
            .keep_only_on_disk((received_at, at), swapped.memory_len());
        ledger.put_object(swapped);
    }

    fn remove_status_objects_of_emptied_groups(
        &mut self,
        ledger: &mut Ledger,
        kept_newest: Option<moqt::object::Location>,
    ) {
        let mut group_ids: Vec<u64> = self.removed.iter().map(|at| at.group_id).collect();
        group_ids.sort_unstable();
        group_ids.dedup();
        for group_id in group_ids {
            if ledger.group_holds_payload(group_id) {
                continue;
            }
            let status_objects: Vec<_> = ledger
                .persisted_status_objects(group_id)
                .map(|object| (object.received_at, object.object.location))
                .collect();
            for (received_at, at) in status_objects {
                if Some(at) == kept_newest {
                    ledger.eviction_queues.return_arrival((received_at, at));
                } else {
                    self.remove(ledger, at);
                }
            }
        }
    }
}

impl TrackCache {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_disk(None)
    }

    /// A cache whose subgroup-opened channel holds `capacity` runs, so that a
    /// test can make its receivers lag.
    #[cfg(test)]
    pub(crate) fn with_subgroup_opened_capacity(capacity: usize) -> Self {
        Self {
            subgroup_opened_sender: broadcast::channel(capacity).0,
            ..Self::new()
        }
    }

    pub(crate) fn with_disk(disk: Option<DiskSink>) -> Self {
        Self {
            ledger: RwLock::new(Ledger::default()),
            notify: Notify::new(),
            live_ingest_count: AtomicUsize::new(0),
            eviction_generation: AtomicU64::new(0),
            malformed_at: std::sync::OnceLock::new(),
            malformed_notify: Notify::new(),
            latest_live_datagram: AtomicBool::new(false),
            single_preferences: std::sync::Mutex::default(),
            subgroup_opened_sender: broadcast::channel(256).0,
            ingress_stats: IngressStats::default(),
            payload_bytes: AtomicU64::new(0),
            memory_bytes: AtomicU64::new(0),
            disk,
            track_properties: std::sync::Mutex::default(),
            #[cfg(test)]
            steps: Steps::default(),
        }
    }

    fn served_track_properties(&self) -> std::sync::MutexGuard<'_, ServedTrackProperties> {
        self.track_properties
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// draft-18 §2.5 forbids merging sets of unknown properties from different
    /// messages.
    pub(crate) fn publisher_started(
        &self,
        publisher_session_id: SessionId,
        track_properties: TrackProperties,
    ) {
        self.write().publisher_left_at = None;
        let mut served = self.served_track_properties();
        served
            .publishers
            .insert(publisher_session_id, track_properties);
        served.follow_the_newest_publisher();
    }

    pub(crate) fn publisher_stopped(&self, publisher_session_id: SessionId) {
        let mut served = self.served_track_properties();
        served.publishers.remove(&publisher_session_id);
        served.follow_the_newest_publisher();
    }

    pub(crate) fn fetched_track_properties(&self, track_properties: TrackProperties) {
        let mut served = self.served_track_properties();
        if served.publishers.is_empty() {
            served.served = track_properties;
        }
    }

    pub(crate) fn track_properties(&self) -> TrackProperties {
        self.served_track_properties().served.clone()
    }

    pub(crate) fn ingress_stats(&self) -> &IngressStats {
        &self.ingress_stats
    }

    pub(crate) fn occupancy(&self) -> CacheOccupancy {
        CacheOccupancy {
            objects: self.read().objects().len() as u64,
            payload_bytes: self.payload_bytes.load(AtomicOrdering::Relaxed),
        }
    }

    pub(crate) fn subscribe_subgroup_opened(&self) -> broadcast::Receiver<SubgroupRun> {
        self.subgroup_opened_sender.subscribe()
    }

    fn read(&self) -> RwLockReadGuard<'_, Ledger> {
        self.ledger.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Ledger> {
        self.ledger.write().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn is_malformed(&self) -> bool {
        self.malformed_at.get().is_some()
    }

    pub(crate) fn mark_malformed(&self) {
        let _ = self.malformed_at.set(Instant::now());
        self.malformed_notify.notify_waiters();
    }

    pub(crate) async fn malformed_track_detected(&self) {
        loop {
            let notified = self.malformed_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_malformed() {
                return;
            }
            notified.await;
        }
    }

    pub(crate) fn insert(&self, object: CachedObject) -> Result<(), TrackMalformed> {
        self.insert_copy(object, false)
    }

    fn insert_live(&self, object: CachedObject) -> Result<(), TrackMalformed> {
        self.ingress_stats.record_live_arrival(object.received_at);
        self.latest_live_datagram
            .store(object.is_datagram(), AtomicOrdering::Relaxed);
        self.insert_copy(object, true)
    }

    fn single_preferences(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<SessionId, SinglePreference>> {
        self.single_preferences
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn fix_single_preference(
        &self,
        session_id: SessionId,
        first: SinglePreference,
    ) -> SinglePreference {
        *self.single_preferences().entry(session_id).or_insert(first)
    }

    pub(crate) fn forget_downstream_session(&self, session_id: SessionId) {
        self.single_preferences().remove(&session_id);
    }

    /// The Subgroup ID a session that keeps the track on subgroups (draft-14
    /// §10) gets the object at `at` on, or `None` when it goes without the
    /// object because a converted datagram and a publisher's stream subgroup
    /// would share that ID. Whichever an egress reader could see first keeps
    /// it, so the answer for an object never changes while its group is cached,
    /// or after a refill once the track carries datagrams. A stream object on
    /// the converted ID of its own Object ID is a datagram an upstream relay
    /// converted, and stays.
    pub(crate) fn subgroup_id_for_subgroups_only_session(
        &self,
        at: moqt::object::Location,
        forwarding: ForwardingPreference,
    ) -> Option<u64> {
        let stream_keeps = |subgroup_id| {
            self.read()
                .early_converted_id_subgroups
                .contains(&SubgroupKey::Stream {
                    group_id: at.group_id,
                    subgroup_id,
                })
        };
        match forwarding {
            ForwardingPreference::Datagram => converted_datagram_subgroup(at.object_id)
                .filter(|&subgroup_id| !stream_keeps(subgroup_id)),
            ForwardingPreference::Subgroup { subgroup_id } => (subgroup_id
                < CONVERTED_DATAGRAM_SUBGROUPS
                || converted_datagram_subgroup(at.object_id) == Some(subgroup_id)
                || stream_keeps(subgroup_id))
            .then_some(subgroup_id),
        }
    }

    /// The forwarding preference a FETCH from the cache to `session_id`
    /// gives `object`, or `None` when live delivery leaves the object out. A
    /// session the track went to in one preference gets the object as live
    /// delivery gave it. Otherwise, as a draft-14 track keeps one preference
    /// (§10), while live ingest inserts datagrams an inferred copy in the
    /// subgroup of its Object ID is a datagram: a draft-18 FETCH then marks it
    /// (§11.4.4), matching the live datagram the subscriber may hold.
    pub(crate) fn fetch_forwarding(
        &self,
        object: &CachedObject,
        session_id: SessionId,
    ) -> Option<ForwardingPreference> {
        let single_preference = self.single_preferences().get(&session_id).copied();
        match single_preference {
            Some(SinglePreference::Datagrams) => return Some(ForwardingPreference::Datagram),
            Some(SinglePreference::Subgroups) => {
                return self
                    .subgroup_id_for_subgroups_only_session(
                        object.object.location,
                        object.object.forwarding,
                    )
                    .map(|subgroup_id| ForwardingPreference::Subgroup { subgroup_id });
            }
            None => {}
        }
        let in_subgroup_of_its_object_id = object.object.forwarding
            == ForwardingPreference::Subgroup {
                subgroup_id: object.object.location.object_id,
            };
        if object.forwarding_inferred
            && in_subgroup_of_its_object_id
            && self.latest_live_datagram.load(AtomicOrdering::Relaxed)
        {
            Some(ForwardingPreference::Datagram)
        } else {
            Some(object.object.forwarding)
        }
    }

    fn insert_copy(&self, mut object: CachedObject, live: bool) -> Result<(), TrackMalformed> {
        if self.is_malformed() {
            return Err(TrackMalformed);
        }
        object.persisted &= self.disk.is_some();
        let payload_bytes = object.object.payload.len();
        self.ingress_stats.record_object(payload_bytes);
        let at = object.object.location;
        let mut guard = self.write();
        let ledger = &mut *guard;
        let mut to_persist = None;
        let mut notify = false;
        let live_datagram = live && object.is_datagram();
        let allocated_arrival = live_datagram.then(|| ledger.allocate_datagram_arrival());
        let mut recorded_arrival = None;
        let object_follows = object.follows;
        let inserted = match ledger.objects().get(&at).cloned() {
            Some(cached) if cached.conflicts_with(&object) => {
                drop(guard);
                self.mark_malformed();
                return Err(TrackMalformed);
            }
            Some(mut cached) => {
                // A copy from before the last publisher left: the track may
                // have started over, so this is the object's first arrival.
                if cached.arrival <= ledger.forgotten_at {
                    let again = Arc::make_mut(&mut cached);
                    ledger.arrivals += 1;
                    again.arrival = ledger.arrivals;
                    again.arrived_live = live;
                    ledger.put_object(cached.clone());
                }
                let first_arrival =
                    allocated_arrival.filter(|_| cached.datagram_arrival_seq.is_none());
                let supplies_forwarding = cached.forwarding_inferred && !object.forwarding_inferred;
                let supplies_start = object.starts_subgroup && !cached.starts_subgroup;
                if let Some(seq) = first_arrival {
                    // A fetched copy arrived first. It may have expired or
                    // state another status, so the live datagram takes its
                    // place, and one in the arrival order, which datagram
                    // egress reads. It keeps when the fetched copy arrived
                    // and whether that was live.
                    let mut live_copy = object;
                    live_copy.datagram_arrival_seq = Some(seq);
                    live_copy.arrival = cached.arrival;
                    live_copy.arrived_live = cached.arrived_live;
                    live_copy.starts_subgroup |= cached.starts_subgroup;
                    recorded_arrival = Some(seq);
                    notify = true;
                    ledger
                        .eviction_queues
                        .forget_memory((cached.received_at, at));
                    self.payload_bytes
                        .fetch_sub(cached.object.payload.len() as u64, AtomicOrdering::Relaxed);
                    self.memory_bytes
                        .fetch_sub(cached.memory_len(), AtomicOrdering::Relaxed);
                    let live_copy = Arc::new(live_copy);
                    self.track_new_copy(ledger, &live_copy);
                    to_persist = live_copy.persisted.then(|| live_copy.clone());
                    ledger.put_object(live_copy);
                } else if supplies_forwarding || supplies_start {
                    // The first copy lacks something: a fetched one has no
                    // forwarding preference, and neither it nor one from a stream
                    // that joined late says it starts the subgroup. Take the
                    // forwarding preference from the copy that carries it, so a
                    // FETCH serves the object as live delivery did.
                    let mut upgraded = (*cached).clone();
                    upgraded.starts_subgroup |= object.starts_subgroup;
                    upgraded.object.forwarding = object.object.forwarding;
                    upgraded.forwarding_inferred = false;
                    ledger.put_object(Arc::new(upgraded));
                }
                false
            }
            None => {
                let mut object = object;
                if let Some(seq) = allocated_arrival {
                    object.datagram_arrival_seq = Some(seq);
                    recorded_arrival = Some(seq);
                }
                ledger.arrivals += 1;
                object.arrival = ledger.arrivals;
                object.arrived_live = live;
                let object = Arc::new(object);
                self.track_new_copy(ledger, &object);
                if object.persisted {
                    to_persist = Some(object.clone());
                }
                ledger.put_object(object);
                true
            }
        };
        if let Some(mut cached) = ledger.objects().get(&at).cloned() {
            if object_follows
                .is_some_and(|follows| cached.follows.is_none_or(|known| follows < known))
            {
                Arc::make_mut(&mut cached).follows = object_follows;
                ledger.put_object(cached.clone());
            }
            ledger.record_forwarding(&cached.object);
        }
        if let Some(seq) = recorded_arrival {
            ledger.record_datagram_arrival(at, seq);
        }
        if live && !live_datagram {
            ledger.register_live_object(at);
        }
        if ledger
            .objects()
            .get(&at)
            .is_some_and(|cached| cached.object.status == ObjectStatus::EndOfTrack)
        {
            ledger
                .known_ranges
                .insert_until(LocationCursor::At(at), LocationCursor::PastLast);
        }
        drop(guard);
        if let (Some(object), Some(disk)) = (to_persist, &self.disk) {
            disk.write(&object);
        }
        if inserted || notify {
            self.notify.notify_waiters();
        }
        Ok(())
    }

    /// Queues a copy about to be cached for eviction and counts its bytes.
    fn track_new_copy(&self, ledger: &mut Ledger, object: &CachedObject) {
        ledger.eviction_queues.track(object);
        self.payload_bytes
            .fetch_add(object.object.payload.len() as u64, AtomicOrdering::Relaxed);
        self.memory_bytes
            .fetch_add(object.memory_len(), AtomicOrdering::Relaxed);
    }

    pub(crate) fn record_stored(&self, at: moqt::object::Location, stored: StoredPayload) {
        let mut guard = self.write();
        let ledger = &mut *guard;
        if let Some(object) = ledger.objects().get(&at)
            && object.stored.is_none()
            && object.object.payload.len() == stored.len
        {
            let object = Arc::new(object.with_stored(stored.clone()));
            ledger.eviction_queues.track_stored(&object, &stored);
            ledger.put_object(object);
        }
    }

    #[cfg(test)]
    pub(crate) fn has_stored_payload(&self, at: moqt::object::Location) -> bool {
        self.read()
            .objects()
            .get(&at)
            .is_some_and(|object| object.stored.is_some())
    }

    pub(crate) fn groups_at_or_after(&self, group_id: u64) -> Vec<u64> {
        self.read().groups_in_range(group_id, u64::MAX)
    }

    pub(crate) fn subgroup_runs_in_group(
        &self,
        group_id: u64,
        from: ObjectCursor,
    ) -> Vec<SubgroupRun> {
        self.read().subgroup_runs_in_group(group_id, from)
    }

    /// The largest object the cache holds.
    #[cfg(test)]
    pub(crate) fn largest_location(&self) -> Option<moqt::object::Location> {
        self.read().largest_location()
    }

    /// draft-18 §10.2.11: the largest of what publishers reported and what
    /// the relay received, whether the cache still holds it or not.
    pub(crate) fn largest_known(&self) -> Option<moqt::object::Location> {
        self.read().largest_known()
    }

    /// The number to give `largest_before` for what is known now.
    pub(crate) fn arrivals(&self) -> u64 {
        self.read().arrivals
    }

    /// The Largest Object of the track as of `arrival`; see
    /// `Ledger::largest_before`.
    pub(crate) fn largest_before(&self, arrival: u64) -> Option<moqt::object::Location> {
        self.read().largest_before(arrival)
    }

    /// Records the Largest Object a publisher of the track reported.
    pub(crate) fn note_largest(&self, largest: moqt::object::Location) {
        let mut ledger = self.write();
        ledger.stated_largest = ledger.stated_largest.max(Some(largest));
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.read().objects().is_empty()
    }

    /// Empty, and not latched malformed within `ttl`: a request for a
    /// latched track is answered MALFORMED_TRACK (draft-18 §2.4.2) for the
    /// TTL even when nothing of it was cached.
    pub(crate) fn is_removable(&self, ttl: Duration) -> bool {
        self.is_empty()
            && self
                .malformed_at
                .get()
                .is_none_or(|malformed_at| malformed_at.elapsed() >= ttl)
    }

    /// A late subscriber joins at the largest location (draft-14 §9.8
    /// Content Exists) and fetches it, so a track whose publisher is still
    /// live keeps its newest object and newest payload object past the TTL.
    fn live_exemptions(ledger: &Ledger, live: bool) -> [Option<moqt::object::Location>; 2] {
        if live {
            [ledger.largest_location(), ledger.newest_payload_location()]
        } else {
            [None, None]
        }
    }

    fn finish_eviction(
        &self,
        ledger: &mut Ledger,
        mut eviction: Eviction,
        kept_newest: Option<moqt::object::Location>,
        purge_disk: bool,
    ) -> u64 {
        eviction.remove_status_objects_of_emptied_groups(ledger, kept_newest);
        self.payload_bytes.fetch_sub(
            eviction.removed_payload_bytes + eviction.swapped_payload_bytes,
            AtomicOrdering::Relaxed,
        );
        let freed_memory_bytes = eviction.removed_memory_bytes + eviction.swapped_payload_bytes;
        self.memory_bytes
            .fetch_sub(freed_memory_bytes, AtomicOrdering::Relaxed);
        ledger.known_ranges.remove_locations(&eviction.removed);
        ledger.forget_runs_of_vanished_groups(&eviction.removed);
        if !eviction.removed.is_empty() {
            self.eviction_generation
                .fetch_add(1, AtomicOrdering::Relaxed);
        }
        if purge_disk && let Some(disk) = &self.disk {
            disk.purge();
        }
        freed_memory_bytes
    }

    /// What `evict` does to each object it removes, for one the test names:
    /// which objects an eviction removes is the retention policy, outside the
    /// models.
    #[cfg(test)]
    pub(crate) fn evict_object(&self, at: moqt::object::Location) {
        let mut ledger = self.write();
        let mut eviction = Eviction::default();
        eviction.remove(&mut ledger, at);
        self.finish_eviction(&mut ledger, eviction, None, false);
    }

    pub(crate) fn evict(&self, ttl: Duration) {
        let mut guard = self.write();
        let ledger = &mut *guard;
        let live = self.live_ingest_count.load(AtomicOrdering::Relaxed) > 0;
        let [newest_of_live_track, newest_payload_of_live_track] =
            Self::live_exemptions(ledger, live);
        let now = Instant::now();
        let purge = !live
            && ledger
                .publisher_left_at
                .is_some_and(|left_at| now.duration_since(left_at) >= PUBLISHER_GONE_GRACE);
        let mut eviction = Eviction::default();
        if purge {
            ledger.publisher_left_at = None;
            let cached: Vec<_> = ledger.objects().keys().copied().collect();
            for at in cached {
                eviction.remove(ledger, at);
            }
            ledger.eviction_queues.forget_segments();
        }
        for at in ledger.eviction_queues.take_expired(now) {
            let Some(object) = ledger.objects().get(&at) else {
                continue;
            };
            if !object.is_expired(now) {
                continue;
            }
            let past_max_cache_duration = object
                .expires_at
                .is_some_and(|expires_at| now >= expires_at);
            if Some(at) == newest_of_live_track && !past_max_cache_duration {
                ledger.eviction_queues.return_expiry((now, at));
            } else {
                eviction.remove(ledger, at);
            }
        }
        let arrived = now
            .checked_sub(ttl)
            .map(|deadline| ledger.eviction_queues.take_arrived_before(deadline))
            .unwrap_or_default();
        for (received_at, at) in arrived {
            let Some(object) = ledger.objects().get(&at) else {
                continue;
            };
            if object.received_at != received_at {
                continue;
            }
            let stored = object.stored.is_some();
            let persisted = object.persisted;
            let payload_empty = object.object.payload.is_empty();
            let has_max_cache_duration = object.expires_at.is_some();
            if stored {
                eviction.keep_only_on_disk(ledger, at);
            } else if persisted && payload_empty && ledger.group_holds_payload(at.group_id) {
            } else if has_max_cache_duration {
                // A publisher's MAX_CACHE_DURATION replaces the relay TTL,
                // longer or shorter, and the newest-object exception does
                // not apply to it (draft-14 §9.2.1.3).
            } else if Some(at) == newest_of_live_track || Some(at) == newest_payload_of_live_track {
                ledger.eviction_queues.return_arrival((received_at, at));
            } else {
                eviction.remove(ledger, at);
            }
        }
        self.finish_eviction(ledger, eviction, newest_of_live_track, purge);
        ledger.retry_pending_forgets();
    }

    pub(crate) fn memory_bytes(&self) -> u64 {
        self.memory_bytes.load(AtomicOrdering::Relaxed)
    }

    pub(crate) fn disk_only_memory_bytes(&self) -> u64 {
        self.read().eviction_queues.disk_only_memory_bytes()
    }

    /// When the next candidate of `class` arrived.
    pub(crate) fn memory_cap_candidate(&self, class: MemoryCapClass) -> Option<Instant> {
        let ledger = self.read();
        let live = self.live_ingest_count.load(AtomicOrdering::Relaxed) > 0;
        ledger
            .memory_cap_candidate(class, Self::live_exemptions(&ledger, live))
            .map(|(received_at, _)| received_at)
    }

    /// Takes the next candidate's payload out of memory if disk holds it, and
    /// removes the object otherwise. Returns the bytes freed.
    pub(crate) fn evict_for_memory_cap(&self, class: MemoryCapClass) -> Option<u64> {
        let mut guard = self.write();
        let ledger = &mut *guard;
        let live = self.live_ingest_count.load(AtomicOrdering::Relaxed) > 0;
        let (_, at) = ledger.memory_cap_candidate(class, Self::live_exemptions(ledger, live))?;
        let newest = ledger.largest_location();
        let payload_on_disk_too = ledger
            .objects()
            .get(&at)
            .is_some_and(|object| object.stored.is_some() && !object.object.payload.is_empty());
        let mut eviction = Eviction::default();
        if payload_on_disk_too {
            eviction.keep_only_on_disk(ledger, at);
        } else {
            eviction.remove(ledger, at);
        }
        Some(self.finish_eviction(ledger, eviction, newest, false))
    }

    /// Evicts one object, in memory if there is one.
    #[cfg(test)]
    pub(crate) fn evict_one_for_memory_cap(&self) -> Option<u64> {
        self.evict_for_memory_cap(MemoryCapClass::InMemory)
            .or_else(|| self.evict_for_memory_cap(MemoryCapClass::DiskOnly))
    }

    #[cfg(test)]
    pub(crate) fn cached_payloads(&self) -> Vec<(moqt::object::Location, usize)> {
        self.read()
            .objects()
            .iter()
            .map(|(at, object)| (*at, object.object.payload.len()))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn insert_fetch_known_range(
        &self,
        start: moqt::object::Location,
        end: moqt::object::Location,
    ) {
        self.write().known_ranges.insert(start, end);
    }

    pub(crate) fn insert_known_until(&self, start: LocationCursor, end: LocationCursor) {
        self.write().known_ranges.insert_until(start, end);
    }

    pub(crate) fn eviction_generation(&self) -> u64 {
        self.eviction_generation.load(AtomicOrdering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn covers(
        &self,
        start: moqt::object::Location,
        end: moqt::object::Location,
    ) -> bool {
        self.read().known_ranges.contains_range(start, end)
    }

    pub(crate) fn begin_live_ingest(&self) {
        self.live_ingest_count.fetch_add(1, AtomicOrdering::Relaxed);
    }

    pub(crate) fn publisher_left(&self) {
        let mut ledger = self.write();
        ledger.publisher_left_at = Some(Instant::now());
        // Another publisher may start the track over at lower Locations.
        ledger.stated_largest = None;
        ledger.evicted_largest = None;
        ledger.forgotten_at = ledger.arrivals;
    }

    pub(crate) fn end_live_ingest(&self) {
        self.live_ingest_count.fetch_sub(1, AtomicOrdering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FetchInterrupted {
    Malformed,
    Incomplete,
}

impl From<TrackMalformed> for FetchInterrupted {
    fn from(_: TrackMalformed) -> Self {
        Self::Malformed
    }
}

/// What the caller of a FETCH knows of the track besides its cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FetchContext {
    /// An object the relay knew to exist when the FETCH arrived: the Largest
    /// Object known then and, for a Joining FETCH, the one the joined
    /// subscription was told (draft-14 §9.16.2).
    pub(crate) known_largest: Option<moqt::object::Location>,
    /// No publisher sends the track to the relay now, so it may hold objects
    /// past every location known here (draft-14 §9.17).
    pub(crate) may_be_behind: bool,
    /// Nobody is left to ask and a publisher is sending the track, so a gap
    /// below what is held or under way is waited for while its group is still
    /// being received.
    pub(crate) waits_for_gaps: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum FetchRangeResolution {
    Serve {
        end_location: moqt::object::Location,
    },
    InvalidRange,
    NoObjects,
    NotCovered,
}

impl TrackCache {
    pub(crate) fn resolve_fetch_range(
        &self,
        start: moqt::object::Location,
        end: moqt::object::Location,
        context: FetchContext,
    ) -> FetchRangeResolution {
        let ledger = self.read();
        let end_location = match Self::fetch_end_location(&ledger, start, end, context) {
            Ok(end_location) => end_location,
            Err(FetchRangeError::EmptyRange) => return FetchRangeResolution::InvalidRange,
            Err(FetchRangeError::StartAfterLargest)
                if !context.may_be_behind
                    && self.live_ingest_count.load(AtomicOrdering::Relaxed) > 0 =>
            {
                return FetchRangeResolution::InvalidRange;
            }
            Err(_) => return FetchRangeResolution::NotCovered,
        };
        // draft-14 §9.2.1.3: an expired object's status is unknown again, so
        // a range holding one is re-requested upstream.
        if ledger.has_expired_object_in(start, end_location, Instant::now()) {
            return FetchRangeResolution::NotCovered;
        }
        if context.may_be_behind && !ledger.known_ranges.contains_range(start, end) {
            return FetchRangeResolution::NotCovered;
        }
        if ledger.known_ranges.contains_range(start, end_location) {
            if !ledger.has_object_in(start, end_location) {
                return FetchRangeResolution::NoObjects;
            }
            return FetchRangeResolution::Serve { end_location };
        }

        let can_ask = !context.waits_for_gaps;
        if self.serves_after_in_flight_wait(&ledger, start, end_location, can_ask)
            && ledger.has_object_in(start, end_location)
        {
            return FetchRangeResolution::Serve { end_location };
        }

        FetchRangeResolution::NotCovered
    }

    /// The FETCH_OK End Location, or `None` when the cache holds no object at
    /// or after `start` and so serves nothing of the range.
    pub(crate) fn known_end_location(
        &self,
        start: moqt::object::Location,
        end: moqt::object::Location,
        context: FetchContext,
    ) -> Option<moqt::object::Location> {
        let ledger = self.read();
        ledger
            .largest_location()
            .filter(|&largest| largest >= start)?;
        Self::fetch_end_location(&ledger, start, end, context).ok()
    }

    fn fetch_end_location(
        ledger: &Ledger,
        start: moqt::object::Location,
        end: moqt::object::Location,
        context: FetchContext,
    ) -> Result<moqt::object::Location, FetchRangeError> {
        let largest = ledger.largest_known().max(context.known_largest);
        let end_location = resolve_fetch_range(start, end, largest)?;
        let whole_group = location(end.group_id, 0);
        if end == whole_group
            && end_location.group_id == end.group_id
            && ledger.known_ranges.contains_range(whole_group, whole_group)
        {
            return Ok(end);
        }
        Ok(end_location)
    }

    fn serves_after_in_flight_wait(
        &self,
        ledger: &Ledger,
        start: moqt::object::Location,
        end: moqt::object::Location,
        can_ask: bool,
    ) -> bool {
        if self.live_ingest_count.load(AtomicOrdering::Relaxed) == 0 {
            return false;
        }
        // Nobody is asked for the tail, so only gaps below it are waited for.
        if !can_ask && LocationCursor::fetch_end(end) > ledger.held_end() {
            return false;
        }
        let mut group_id = start.group_id;
        while group_id <= end.group_id {
            // What is unknown before the start is not owed.
            let from = if group_id == start.group_id {
                start
            } else {
                location(group_id, 0)
            };
            let range_end = match ledger.known_ranges.end_of_range_containing(from) {
                Some(range_end) => range_end,
                None if from.object_id > 0 => LocationCursor::At(from),
                None => return false,
            };
            let LocationCursor::At(range_end) = range_end else {
                return true;
            };
            // The positions from `range_end` are waited for only while they
            // can still arrive; a publisher is asked for the others. Only the
            // first such position of each group is looked at.
            if range_end.object_id != 0
                && LocationCursor::At(range_end) < LocationCursor::fetch_end(end)
                && !ledger.can_arrive_live(range_end, can_ask)
            {
                return false;
            }
            if range_end > location(end.group_id, 0) {
                return true;
            }
            group_id = range_end.group_id + u64::from(range_end.object_id != 0);
        }
        true
    }
}

#[cfg(test)]
mod model_based_tests;

#[cfg(test)]
mod tests {
    mod arriving_object;
    mod eviction_sequences;
    mod largest_before;

    use bytes::Bytes;
    use moqt::object::ObjectStatus;
    use proptest::prelude::*;

    use super::*;
    use crate::modules::{
        data_plane::cache::{cached_object::CacheStamp, subgroup_key::SubgroupKey},
        test_support::relay_harness::fixtures::{
            cached_object::{
                arriving_object, datagram_object, fetched_copy_in_subgroup, insert_aborted_group,
                insert_closed_group, next_subgroup_object, open_group, status_object, stream_key,
                stream_object, stream_object_in_subgroup, stream_object_with_payload,
            },
            subscription::unknown_track_properties,
        },
    };

    #[test]
    fn the_served_track_properties_are_the_newest_live_publishers() {
        // Arrange
        let cache = TrackCache::new();
        cache.publisher_started(SessionId::new(1), unknown_track_properties(1));
        cache.publisher_started(SessionId::new(2), unknown_track_properties(2));

        // Act
        let while_both_publish = cache.track_properties();
        cache.publisher_started(SessionId::new(1), unknown_track_properties(3));
        let after_the_older_sent_again = cache.track_properties();
        cache.publisher_stopped(SessionId::new(2));
        let after_the_newest_left = cache.track_properties();
        cache.publisher_stopped(SessionId::new(1));
        let after_every_publisher_left = cache.track_properties();

        // Assert: the set SUBSCRIBE_OK carries at each point, then the last
        // served one; draft-18 §2.5 replaces a set whole
        assert_eq!(while_both_publish, unknown_track_properties(2));
        assert_eq!(after_the_older_sent_again, unknown_track_properties(2));
        assert_eq!(after_the_newest_left, unknown_track_properties(3));
        assert_eq!(after_every_publisher_left, unknown_track_properties(3));
    }

    fn subgroup_keys_in_group(cache: &TrackCache, group_id: u64) -> Vec<SubgroupKey> {
        cache
            .subgroup_runs_in_group(group_id, ObjectCursor::At(0))
            .iter()
            .map(|run| run.key)
            .collect()
    }

    fn payload_at(cache: &TrackCache, group_id: u64, object_id: u64) -> Bytes {
        cache
            .read()
            .objects()
            .get(&location(group_id, object_id))
            .map(|object| object.object.payload.clone())
            .expect("object should be cached")
    }

    #[test]
    fn identical_duplicate_keeps_first() {
        // Arrange
        let cache = TrackCache::new();
        let first = cache.insert_live(stream_object_with_payload(
            0,
            0,
            Bytes::from_static(b"same"),
        ));
        // Act
        let second = cache.insert_live(stream_object_with_payload(
            0,
            0,
            Bytes::from_static(b"same"),
        ));
        // Assert
        assert_eq!(first, Ok(()));
        assert_eq!(second, Ok(()));
        assert!(!cache.is_malformed());
        assert_eq!(payload_at(&cache, 0, 0), Bytes::from_static(b"same"));
    }

    #[test]
    fn conflicting_duplicate_latches_the_track() {
        // Arrange
        let cache = TrackCache::new();
        let _ = cache.insert_live(stream_object_with_payload(
            0,
            0,
            Bytes::from_static(b"first"),
        ));
        // Act
        let outcome = cache.insert_live(stream_object_with_payload(
            0,
            0,
            Bytes::from_static(b"second"),
        ));
        // Assert: malformed and sticky; the first object is kept untouched
        assert_eq!(outcome, Err(TrackMalformed));
        assert!(cache.is_malformed());
        assert_eq!(payload_at(&cache, 0, 0), Bytes::from_static(b"first"));
        assert_eq!(cache.insert_live(stream_object(0, 1)), Err(TrackMalformed));
    }

    #[test]
    fn same_object_id_in_two_subgroups_is_malformed() {
        // Arrange
        let cache = TrackCache::new();
        let _ = cache.insert_live(stream_object(0, 0));
        // Act
        let outcome = cache.insert_live(stream_object_in_subgroup(0, 1, 0));
        // Assert
        assert_eq!(outcome, Err(TrackMalformed));
    }

    #[test]
    fn live_datagram_upgrades_the_fetched_copy_to_datagram_forwarding() {
        // Arrange: a fetch fill stored the datagram object first (§10.4.4 shape)
        let cache = TrackCache::new();
        let _ = cache.insert(fetched_copy_in_subgroup(0, 5, 5));
        // Act
        let _ = cache.insert_live(datagram_object(0, 5));
        // Assert: no conflict, and datagram egress now finds the object
        assert!(!cache.is_malformed());
        let key = SubgroupKey::Datagram { group_id: 0 };
        assert!(
            cache
                .read()
                .next_subgroup_object(key, ObjectCursor::At(0))
                .is_some()
        );
    }

    #[test]
    fn a_group_refilled_after_eviction_gets_the_converted_subgroup_id_answers_again() {
        // Arrange: a stream subgroup was cached before the first datagram, then evicted
        let cache = TrackCache::new();
        let subgroup_id = CONVERTED_DATAGRAM_SUBGROUPS + 3;
        let _ = cache.insert_live(stream_object_in_subgroup(0, subgroup_id, 0));
        let _ = cache.insert_live(datagram_object(1, 0));
        cache.evict(Duration::ZERO);

        // Act: a FETCH from upstream fills group 0 again
        let _ = cache.insert(stream_object_in_subgroup(0, subgroup_id, 0));
        let _ = cache.insert(datagram_object(0, 3));

        // Assert
        let kept = |at, forwarding| cache.subgroup_id_for_subgroups_only_session(at, forwarding);
        assert_eq!(
            kept(
                location(0, 0),
                ForwardingPreference::Subgroup { subgroup_id }
            ),
            Some(subgroup_id)
        );
        assert_eq!(kept(location(0, 3), ForwardingPreference::Datagram), None);
    }

    #[test]
    fn a_subgroup_forwarded_while_arriving_keeps_its_converted_subgroup_id() {
        // Arrange: a payload still arriving is forwarded before the track carries datagrams
        let cache = TrackCache::new();
        let subgroup_id = CONVERTED_DATAGRAM_SUBGROUPS + 3;
        let open = cache.open_subgroup(SubgroupKey::Stream {
            group_id: 0,
            subgroup_id,
        });
        let mut arriving = arriving_object(0, 0);
        arriving.forwarding = ForwardingPreference::Subgroup { subgroup_id };
        let _writer = open.begin_object(arriving, 8);

        // Act
        let _ = cache.insert_live(datagram_object(0, 3));

        // Assert
        assert_eq!(
            cache.subgroup_id_for_subgroups_only_session(
                location(0, 3),
                ForwardingPreference::Datagram
            ),
            None
        );
    }

    proptest! {
        #[test]
        fn a_subgroups_only_session_never_gets_a_stream_and_a_datagram_under_one_id(
            arrivals in prop::collection::vec((any::<bool>(), 0..4u64), 1..16)
        ) {
            // Arrange
            let cache = TrackCache::new();
            let answer = |(at, forwarding): (moqt::object::Location, ForwardingPreference)| {
                cache.subgroup_id_for_subgroups_only_session(at, forwarding)
            };
            let mut inserted = Vec::new();
            let mut answered_on_arrival = Vec::new();

            // Act: datagram n and stream subgroup 2^61+n of one group, in any order
            for (index, &(datagram, n)) in arrivals.iter().enumerate() {
                let object = if datagram {
                    datagram_object(0, n)
                } else {
                    stream_object_in_subgroup(0, CONVERTED_DATAGRAM_SUBGROUPS + n, 4 + index as u64)
                };
                let key = (object.object.location, object.object.forwarding);
                let _ = cache.insert_live(object);
                inserted.push(key);
                answered_on_arrival.push(answer(key));
            }

            // Assert: no answer changes later, the two kinds share no ID, and a
            // track without datagrams keeps every stream
            let answers: Vec<_> = inserted.iter().copied().map(answer).collect();
            prop_assert_eq!(&answers, &answered_on_arrival);
            let (datagrams, streams): (Vec<_>, Vec<_>) = inserted
                .iter()
                .zip(&answers)
                .partition(|((_, forwarding), _)| *forwarding == ForwardingPreference::Datagram);
            for (_, id) in datagrams.iter().filter(|(_, id)| id.is_some()) {
                prop_assert!(streams.iter().all(|(_, stream_id)| stream_id != id));
            }
            if datagrams.is_empty() {
                prop_assert!(streams.iter().all(|(_, id)| id.is_some()));
            }
        }
    }

    #[test]
    fn a_second_fetched_copy_leaves_the_forwarding_preference_to_infer() {
        // Arrange: live ingest delivers datagrams; a FETCH filled object 5
        let cache = TrackCache::new();
        let _ = cache.insert_live(datagram_object(0, 4));
        let _ = cache.insert(fetched_copy_in_subgroup(0, 5, 5));
        // Act
        let _ = cache.insert(fetched_copy_in_subgroup(0, 5, 5));
        // Assert: no live copy reached it, so a FETCH still serves it as a datagram
        let cached = cache.read().objects()[&location(0, 5)].clone();
        assert_eq!(
            cache.fetch_forwarding(&cached, SessionId::new(1)),
            Some(ForwardingPreference::Datagram)
        );
    }

    #[test]
    fn a_fetched_copy_with_a_known_preference_does_not_match_the_live_datagram() {
        // Arrange: a draft-18 FETCH marks a datagram object, so this one is in a subgroup
        let cache = TrackCache::new();
        let _ = cache.insert_live(datagram_object(0, 5));
        // Act
        let outcome = cache.insert(stream_object_in_subgroup(0, 5, 5));
        // Assert
        assert_eq!(outcome, Err(TrackMalformed));
    }

    #[test]
    fn fetched_copy_of_an_end_of_group_datagram_is_the_same_object() {
        // Arrange: FETCH cannot carry End of Group, so the fetched copy lacks `ends_group`
        let mut live = datagram_object(0, 5);
        live.object.ends_group = true;
        let fetched = fetched_copy_in_subgroup(0, 5, 5);
        let live_first = TrackCache::new();
        let fetched_first = TrackCache::new();
        // Act
        let _ = live_first.insert_live(live.clone());
        let _ = live_first.insert(fetched.clone());
        let _ = fetched_first.insert(fetched);
        let _ = fetched_first.insert_live(live);
        // Assert
        for cache in [&live_first, &fetched_first] {
            assert!(!cache.is_malformed());
            let cached = cache.read().objects()[&location(0, 5)].clone();
            assert_eq!(cached.object.forwarding, ForwardingPreference::Datagram);
            assert!(cached.object.ends_group);
        }
    }

    #[test]
    fn live_insert_registers_only_the_received_position() {
        // Arrange
        let cache = TrackCache::new();
        // Act
        let _ = cache.insert_live(stream_object(3, 2));
        // Assert: §10.4.2 — the skipped ids 0 and 1 stay undecided
        assert!(cache.covers(location(3, 2), location(3, 3)));
        assert!(!cache.covers(location(3, 0), location(3, 3)));
    }

    #[test]
    fn closing_the_group_decides_the_tail_but_not_a_skipped_id() {
        // Arrange: object 1 was never received
        let cache = TrackCache::new();
        insert_closed_group(&cache, 0, &[0, 2]);
        // Act / Assert: everything after the largest seen object is known absent
        assert!(cache.covers(location(0, 3), location(0, 0)));
        assert!(!cache.covers(location(0, 1), location(0, 2)));
    }

    #[test]
    fn closing_a_datagram_run_decides_nothing_about_the_group() {
        // Arrange
        let cache = TrackCache::new();
        let datagrams = cache.open_subgroup(SubgroupKey::Datagram { group_id: 0 });
        let _ = datagrams.insert(datagram_object(0, 1));
        // Act
        datagrams.finish();
        // Assert: a lost datagram leaves no trace, so no id of the group is known absent
        assert!(!cache.covers(location(0, 0), location(0, 1)));
        assert!(!cache.covers(location(0, 2), location(0, 3)));
    }

    #[test]
    fn fill_insert_does_not_register_knowledge() {
        // Arrange
        let cache = TrackCache::new();
        // Act
        let _ = cache.insert(stream_object(0, 0));
        // Assert: only Fetch::End may register the filled range as known
        assert!(!cache.covers(location(0, 0), location(0, 1)));
    }

    #[test]
    fn datagram_insert_does_not_register_knowledge() {
        // Arrange
        let cache = TrackCache::new();
        // Act
        let _ = cache.insert_live(datagram_object(0, 1));
        let _ = cache.insert_live(datagram_object(0, 3));
        // Assert: datagram-only contents never establish fetch coverage
        assert!(!cache.covers(location(0, 1), location(0, 4)));
        assert!(!cache.covers(location(0, 3), location(0, 4)));
    }

    fn expiring_datagram(group_id: u64, object_id: u64) -> CachedObject {
        CacheStamp {
            max_cache_duration: Some(Duration::from_millis(1)),
            ..CacheStamp::default()
        }
        .apply(datagram_object(group_id, object_id))
    }

    #[tokio::test(start_paused = true)]
    async fn a_datagram_run_with_all_objects_evicted_is_pruned() {
        // Arrange
        let cache = TrackCache::new();
        let key = SubgroupKey::Datagram { group_id: 0 };
        let first = cache.open_subgroup(key);
        let _ = first.insert(expiring_datagram(0, 0));
        first.finish();
        let second = cache.open_subgroup(key);
        let _ = second.insert(datagram_object(0, 1));
        tokio::time::advance(Duration::from_millis(2)).await;
        // Act
        cache.evict(Duration::from_secs(10));
        // Assert
        let ledger = cache.read();
        let runs = &ledger.datagram_runs[&key];
        assert_eq!(runs.len(), 1);
        assert!(runs[0].first_arrival == 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_datagram_run_keeping_an_object_is_not_pruned() {
        // Arrange
        let cache = TrackCache::new();
        let key = SubgroupKey::Datagram { group_id: 0 };
        let first = cache.open_subgroup(key);
        let _ = first.insert(datagram_object(0, 0));
        first.finish();
        let second = cache.open_subgroup(key);
        let _ = second.insert(expiring_datagram(0, 1));
        tokio::time::advance(Duration::from_millis(2)).await;
        // Act
        cache.evict(Duration::from_secs(10));
        // Assert
        assert_eq!(cache.read().datagram_runs[&key].len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn an_open_datagram_run_survives_evicting_its_only_object() {
        // Arrange
        let cache = TrackCache::new();
        let key = SubgroupKey::Datagram { group_id: 0 };
        let open = cache.open_subgroup(key);
        let _ = open.insert(expiring_datagram(0, 0));
        tokio::time::advance(Duration::from_millis(2)).await;
        // Act
        cache.evict(Duration::from_secs(10));
        // Assert
        let ledger = cache.read();
        let runs = &ledger.datagram_runs[&key];
        assert_eq!(runs.len(), 1);
        assert!(!runs[0].closed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_datagram_run_without_objects_is_forgotten_while_held() {
        // Arrange
        let cache = TrackCache::new();
        let key = SubgroupKey::Datagram { group_id: 0 };
        let open = cache.open_subgroup(key);
        let _ = open.insert(expiring_datagram(0, 0));
        open.finish();
        let _held = cache.hold_group_runs(0);
        tokio::time::advance(Duration::from_millis(2)).await;
        // Act
        cache.evict(Duration::from_secs(10));
        // Assert
        assert!(!cache.read().datagram_runs.contains_key(&key));
    }

    #[test]
    fn a_datagram_run_starts_after_earlier_arrivals_in_the_cache() {
        // Arrange
        let cache = TrackCache::new();
        let key = SubgroupKey::Datagram { group_id: 0 };
        let _ = cache.insert_live(datagram_object(0, 0));
        // Act
        let open = cache.open_subgroup(key);
        let _ = open.insert(datagram_object(0, 1));
        // Assert
        let ledger = cache.read();
        assert_eq!(ledger.datagram_runs[&key][0].first_arrival, 2);
    }

    #[test]
    fn datagram_arrivals_are_ordered_within_each_group() {
        // Arrange
        let cache = TrackCache::new();
        let _ = cache.insert_live(datagram_object(0, 5));
        let _ = cache.insert_live(datagram_object(1, 5));
        let _ = cache.insert_live(datagram_object(0, 3));
        // Act / Assert
        let ledger = cache.read();
        assert_eq!(ledger.first_datagram_arrival(0), Some(1));
        assert_eq!(ledger.first_datagram_arrival(1), Some(2));
        assert_eq!(ledger.first_datagram_arrival(2), None);
    }

    #[test]
    fn reopen_count_counts_only_datagram_runs_that_follow_an_abort() {
        // Arrange
        let cache = TrackCache::new();
        let key = SubgroupKey::Datagram { group_id: 0 };
        cache.open_subgroup(key).finish();
        let after_fin = cache.open_subgroup(key);
        let count_after_fin = cache.read().reopen_count_in_group(0, None);
        // Act
        drop(after_fin);
        let _after_abort = cache.open_subgroup(key);
        // Assert
        assert_eq!(count_after_fin, 0);
        assert_eq!(cache.read().reopen_count_in_group(0, None), 1);
    }

    #[tokio::test]
    async fn datagram_run_ended_or_wait_follows_run_close() {
        // Arrange
        let cache = TrackCache::new();
        let key = SubgroupKey::Datagram { group_id: 0 };
        let open = cache.open_subgroup(key);
        let generation = cache.read().datagram_runs[&key][0].generation;

        // Act / Assert: an open run waits
        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                cache.datagram_run_ended_or_wait(key, generation)
            )
            .await
            .is_err()
        );
        // Act / Assert: closing it wakes the waiter
        open.finish();
        tokio::time::timeout(
            Duration::from_millis(50),
            cache.datagram_run_ended_or_wait(key, generation),
        )
        .await
        .expect("a closed run should wake its waiter")
        .unwrap();
        // Act / Assert: missing runs end the wait
        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                cache.datagram_run_ended_or_wait(key, generation + 1)
            )
            .await
            .is_ok()
        );
        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                cache.datagram_run_ended_or_wait(SubgroupKey::Datagram { group_id: 1 }, 0)
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_datagram_is_skipped_before_eviction() {
        // Arrange
        let cache = TrackCache::new();
        let key = SubgroupKey::Datagram { group_id: 0 };
        let open = cache.open_subgroup(key);
        let _ = open.insert(expiring_datagram(0, 0));
        let generation = cache.read().datagram_runs[&key][0].generation;
        tokio::time::advance(Duration::from_millis(2)).await;
        // Act / Assert
        assert!(matches!(
            cache.next_datagram_or_wait(key, generation, 1).await,
            Ok(NextDatagram::Skipped { next_seq: 2 })
        ));
    }

    #[tokio::test]
    async fn a_superseded_datagram_run_ends_with_aborted() {
        // Arrange
        let cache = TrackCache::new();
        let key = SubgroupKey::Datagram { group_id: 0 };
        let first = cache.open_subgroup(key);
        let _ = first.insert(datagram_object(0, 0));
        first.finish();
        let generation = cache.read().datagram_runs[&key][0].generation;
        let second = cache.open_subgroup(key);
        let _ = second.insert(datagram_object(0, 1));
        // Act / Assert
        let NextDatagram::Object { seq, .. } = cache
            .next_datagram_or_wait(key, generation, 1)
            .await
            .unwrap()
        else {
            panic!("expected the old run's datagram");
        };
        assert_eq!(seq, 1);
        assert!(matches!(
            cache.next_datagram_or_wait(key, generation, 2).await,
            Ok(NextDatagram::Aborted)
        ));
    }

    #[tokio::test]
    async fn cached_datagrams_without_a_live_run_are_read_in_arrival_order() {
        // Arrange
        let cache = TrackCache::new();
        let _ = cache.insert_live(datagram_object(0, 5));
        let _ = cache.insert_live(datagram_object(0, 3));
        let key = SubgroupKey::Datagram { group_id: 0 };
        // Act / Assert
        let NextDatagram::Object { seq, object } =
            cache.next_datagram_or_wait(key, 0, 1).await.unwrap()
        else {
            panic!("expected the first datagram");
        };
        assert_eq!((seq, object.object.location), (1, location(0, 5)));
        let NextDatagram::Object { seq, object } =
            cache.next_datagram_or_wait(key, 0, 2).await.unwrap()
        else {
            panic!("expected the second datagram");
        };
        assert_eq!((seq, object.object.location), (2, location(0, 3)));
        assert!(matches!(
            cache.next_datagram_or_wait(key, 0, 3).await,
            Ok(NextDatagram::Finished)
        ));
    }

    #[tokio::test]
    async fn a_live_datagram_is_read_once_when_a_fetched_copy_came_first() {
        // Arrange: a draft-18 FETCH marks its copy a datagram but cannot carry End of Group
        let cache = TrackCache::new();
        let _ = cache.insert(datagram_object(0, 5));
        let key = SubgroupKey::Datagram { group_id: 0 };
        let open = cache.open_subgroup(key);
        let generation = cache.read().latest_run(key).generation;
        let mut live = datagram_object(0, 5);
        live.object.ends_group = true;
        // Act
        let _ = open.insert(live.clone());
        let _ = open.insert(live);
        open.finish();
        // Assert
        let NextDatagram::Object { seq, object } = cache
            .next_datagram_or_wait(key, generation, 0)
            .await
            .unwrap()
        else {
            panic!("expected the live datagram");
        };
        assert_eq!(object.object.location, location(0, 5));
        assert!(object.object.ends_group);
        assert!(matches!(
            cache.next_datagram_or_wait(key, generation, seq + 1).await,
            Ok(NextDatagram::Finished)
        ));
    }

    #[test]
    fn a_live_datagram_that_replaces_a_fetched_copy_is_counted_once() {
        // Arrange
        let cache = TrackCache::new();
        let _ = cache.insert(datagram_object(0, 5));
        let fetched = (cache.memory_bytes(), cache.occupancy().payload_bytes);
        // Act
        let _ = cache.insert_live(datagram_object(0, 5));
        // Assert
        assert_eq!(
            (cache.memory_bytes(), cache.occupancy().payload_bytes),
            fetched
        );
    }

    #[test]
    fn a_live_datagram_that_replaces_a_fetched_copy_keeps_it_known() {
        // Arrange: the fetched copy came after `earlier`
        let cache = TrackCache::new();
        let earlier = cache.arrivals();
        let _ = cache.insert(datagram_object(0, 5));
        // Act
        let _ = cache.insert_live(datagram_object(0, 5));
        // Assert: the object did not arrive live after `earlier`
        assert_eq!(cache.largest_before(earlier), Some(location(0, 5)));
    }

    #[test]
    fn a_live_datagram_after_the_track_started_over_is_not_already_known() {
        // Arrange: a fetched copy from before the last publisher left
        let cache = TrackCache::new();
        let _ = cache.insert(datagram_object(1, 0));
        cache.publisher_left();
        let started_over_at = cache.arrivals();
        // Act
        let open = cache.open_subgroup(SubgroupKey::Datagram { group_id: 1 });
        let _ = open.insert(datagram_object(1, 0));
        // Assert
        assert_eq!(cache.largest_before(started_over_at), None);
    }

    #[tokio::test]
    async fn a_datagram_fetched_again_after_eviction_is_not_read_again() {
        // Arrange: the reader has read the live datagram before its eviction
        let cache = TrackCache::new();
        let key = SubgroupKey::Datagram { group_id: 0 };
        let open = cache.open_subgroup(key);
        let generation = cache.read().latest_run(key).generation;
        let _ = open.insert(datagram_object(0, 5));
        let NextDatagram::Object { seq, .. } = cache
            .next_datagram_or_wait(key, generation, 0)
            .await
            .unwrap()
        else {
            panic!("expected the live datagram");
        };
        assert!(cache.evict_one_for_memory_cap().is_some());
        // Act
        let _ = cache.insert(datagram_object(0, 5));
        open.finish();
        // Assert
        assert!(matches!(
            cache.next_datagram_or_wait(key, generation, seq + 1).await,
            Ok(NextDatagram::Finished)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn evicting_datagrams_releases_their_arrival_entries() {
        // Arrange
        let cache = TrackCache::new();
        let _ = cache.insert_live(datagram_object(0, 0));
        let _ = cache.insert_live(datagram_object(0, 1));
        // Act: TTL removes both objects
        tokio::time::advance(Duration::from_secs(11)).await;
        cache.evict(Duration::from_secs(10));
        // Assert
        assert!(cache.read().datagram_arrivals.is_empty());
        assert!(matches!(
            cache
                .next_datagram_or_wait(SubgroupKey::Datagram { group_id: 0 }, 0, 1)
                .await,
            Ok(crate::modules::data_plane::cache::track_cache::NextDatagram::Finished)
        ));
    }

    #[test]
    fn memory_cap_eviction_releases_the_datagram_arrival_entry() {
        // Arrange
        let cache = TrackCache::new();
        let _ = cache.insert_live(datagram_object(0, 0));
        let _ = cache.insert_live(datagram_object(0, 1));
        // Act
        let freed = cache.evict_one_for_memory_cap();
        // Assert
        assert!(freed.is_some());
        assert_eq!(cache.read().datagram_arrivals.len(), 1);
    }

    #[test]
    fn a_late_datagram_after_eviction_starts_a_new_run() {
        // Arrange
        let cache = TrackCache::new();
        let key = SubgroupKey::Datagram { group_id: 0 };
        let open = cache.open_subgroup(key);
        let _ = open.insert(datagram_object(0, 0));
        open.finish();
        cache.evict(Duration::ZERO);
        let mut runs = cache.subscribe_subgroup_opened();
        // Act
        let reopened = cache.open_subgroup(key);
        let _ = reopened.insert(datagram_object(0, 1));
        // Assert
        let run = runs.try_recv().expect("reopening announces a run");
        assert!(run.generation > 0);
        assert_eq!(run.first_object_id, ObjectCursor::At(0));
    }

    #[test]
    fn largest_location_is_none_when_empty() {
        // Arrange / Act / Assert
        assert!(TrackCache::new().largest_location().is_none());
    }

    #[test]
    fn largest_location_is_the_highest_object_of_the_highest_group() {
        // Arrange
        let cache = TrackCache::new();
        insert_closed_group(&cache, 0, &[0, 5]);
        insert_closed_group(&cache, 2, &[0, 3]);
        let _ = cache.insert_live(datagram_object(2, 4));
        // Act / Assert: datagram objects count too
        assert_eq!(cache.largest_location(), Some(location(2, 4)));
    }

    #[test]
    fn subgroup_runs_in_group_lists_cached_and_open_subgroups() {
        // Arrange
        let cache = TrackCache::new();
        let _ = cache.insert(stream_object_in_subgroup(0, 1, 0));
        let _open = cache.open_subgroup(SubgroupKey::Datagram { group_id: 0 });
        // Act / Assert
        assert_eq!(
            subgroup_keys_in_group(&cache, 0),
            vec![
                SubgroupKey::Stream {
                    group_id: 0,
                    subgroup_id: 1
                },
                SubgroupKey::Datagram { group_id: 0 }
            ]
        );
        assert!(
            cache
                .subgroup_runs_in_group(1, ObjectCursor::At(0))
                .is_empty()
        );
    }

    #[test]
    fn every_received_payload_is_counted_but_only_stored_objects_occupy_the_cache() {
        // Arrange
        let cache = TrackCache::new();
        let payload = Bytes::from_static(b"12345");

        // Act
        let _ = cache.insert_live(stream_object_with_payload(0, 0, payload.clone()));
        let _ = cache.insert_live(stream_object_with_payload(0, 0, payload.clone()));
        let _ = cache.insert(stream_object_with_payload(0, 1, payload));

        // Assert
        let counters = cache.ingress_stats().take();
        assert_eq!(counters.bytes_received, 15);
        assert_eq!(
            cache.occupancy(),
            CacheOccupancy {
                objects: 2,
                payload_bytes: 10,
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn arrival_gap_is_measured_between_live_inserts_only() {
        // Arrange
        let cache = TrackCache::new();
        let _ = cache.insert_live(stream_object(0, 0));
        tokio::time::advance(Duration::from_millis(200)).await;
        let _ = cache.insert(stream_object(0, 1));
        tokio::time::advance(Duration::from_millis(100)).await;

        // Act
        let _ = cache.insert_live(stream_object(0, 2));

        // Assert
        assert_eq!(
            cache.ingress_stats().take().max_arrival_gap,
            Duration::from_millis(300)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn eviction_releases_the_payload_bytes_of_removed_objects() {
        // Arrange
        let cache = TrackCache::new();
        let _ = cache.insert_live(stream_object_with_payload(0, 0, Bytes::from_static(b"old")));
        tokio::time::advance(Duration::from_secs(6)).await;
        let _ = cache.insert_live(stream_object_with_payload(
            0,
            1,
            Bytes::from_static(b"fresh"),
        ));
        tokio::time::advance(Duration::from_secs(5)).await;

        // Act
        cache.evict(Duration::from_secs(10));

        // Assert
        assert_eq!(
            cache.occupancy(),
            CacheOccupancy {
                objects: 1,
                payload_bytes: 5,
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn evict_removes_objects_older_than_ttl() {
        // Arrange: object 0 at t=0, object 1 at t=6s, TTL=10s
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        let _ = cache.insert_live(stream_object(0, 0));
        tokio::time::advance(Duration::from_secs(6)).await;
        let _ = cache.insert_live(stream_object(0, 1));
        // Act: at t=11s, object 0 is 11s old (>10), object 1 is 5s old (<=10)
        tokio::time::advance(Duration::from_secs(5)).await;
        cache.evict(ttl);
        // Assert
        assert!(!cache.read().objects().contains_key(&location(0, 0)));
        assert!(cache.read().objects().contains_key(&location(0, 1)));
    }

    #[tokio::test(start_paused = true)]
    async fn evict_keeps_object_at_exactly_ttl() {
        // Arrange
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        let _ = cache.insert_live(stream_object(0, 0));
        // Act: age == TTL, which is not `> TTL`
        tokio::time::advance(Duration::from_secs(10)).await;
        cache.evict(ttl);
        // Assert
        assert!(!cache.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn evict_removes_a_status_object_older_than_ttl() {
        // Arrange: an End of Group object, which has no payload, is not persisted
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        let _ = cache.insert_live(status_object(0, 0, ObjectStatus::EndOfGroup));
        // Act
        tokio::time::advance(Duration::from_secs(11)).await;
        cache.evict(ttl);
        // Assert
        assert!(cache.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn evict_keeps_the_newest_object_of_a_live_track_past_ttl() {
        // Arrange
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        let _ = cache.insert_live(stream_object(0, 0));
        let _ = cache.insert_live(stream_object(1, 0));
        tokio::time::advance(Duration::from_secs(11)).await;

        // Act
        cache.evict(ttl);

        // Assert
        assert_eq!(cache.occupancy().objects, 1);
        assert_eq!(cache.largest_location(), Some(location(1, 0)));
    }

    #[tokio::test(start_paused = true)]
    async fn evict_removes_the_kept_newest_object_once_a_newer_one_arrives() {
        // Arrange: group 0 was kept past the TTL as the newest object
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        let _ = cache.insert_live(stream_object(0, 0));
        tokio::time::advance(Duration::from_secs(11)).await;
        cache.evict(ttl);
        let _ = cache.insert_live(stream_object(1, 0));
        tokio::time::advance(Duration::from_secs(11)).await;

        // Act
        cache.evict(ttl);

        // Assert
        assert_eq!(cache.occupancy().objects, 1);
        assert_eq!(cache.largest_location(), Some(location(1, 0)));
    }

    #[tokio::test(start_paused = true)]
    async fn evict_keeps_the_newest_payload_object_of_a_live_track_past_ttl() {
        // Arrange: an End of Group status object follows the group's payload
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        let open = cache.open_subgroup(stream_key(0));
        let _ = open.insert(stream_object_with_payload(
            0,
            0,
            Bytes::from_static(b"catalog"),
        ));
        let _ = open.insert(status_object(0, 1, ObjectStatus::EndOfGroup));
        open.finish();
        tokio::time::advance(Duration::from_secs(11)).await;

        // Act
        cache.evict(ttl);

        // Assert: a late subscriber is served the payload beside the End of Group
        assert_eq!(cache.occupancy().objects, 2);
        assert_eq!(cache.largest_location(), Some(location(0, 1)));
        assert_eq!(
            cache.resolve_fetch_range(location(0, 0), location(0, 2), FetchContext::default()),
            FetchRangeResolution::Serve {
                end_location: location(0, 2)
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn evict_removes_the_newest_object_once_live_ingest_ended() {
        // Arrange
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        let _ = cache.insert_live(stream_object(0, 0));
        cache.end_live_ingest();
        tokio::time::advance(Duration::from_secs(11)).await;

        // Act
        cache.evict(ttl);

        // Assert
        assert!(cache.is_empty());
    }

    #[test]
    fn a_closed_last_group_is_known_and_served_whole() {
        // Arrange
        let cache = TrackCache::new();
        insert_closed_group(&cache, u64::MAX, &[0, 1]);
        let whole_group = location(u64::MAX, 0);

        // Act
        let resolution =
            cache.resolve_fetch_range(whole_group, whole_group, FetchContext::default());

        // Assert: a Joining FETCH at Joining Location {MAX, MAX} asks for
        // this range (draft-18 §10.12.2.1)
        assert!(cache.covers(whole_group, whole_group));
        assert_eq!(
            resolution,
            FetchRangeResolution::Serve {
                end_location: whole_group
            }
        );
    }

    #[test]
    fn a_live_object_at_the_last_location_is_known() {
        // Arrange
        let cache = TrackCache::new();

        // Act
        let _ = cache.insert_live(stream_object(u64::MAX, u64::MAX));

        // Assert: {MAX, MAX} through End Location {MAX, 0} is that one position
        assert!(cache.covers(location(u64::MAX, u64::MAX), location(u64::MAX, 0)));
    }

    #[tokio::test(start_paused = true)]
    async fn evict_releases_knowledge_only_where_objects_were_removed() {
        // Arrange: object 0 expires before object 1
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        let _ = cache.insert_live(stream_object(0, 0));
        tokio::time::advance(Duration::from_secs(6)).await;
        let _ = cache.insert_live(stream_object(0, 1));
        // Act
        tokio::time::advance(Duration::from_secs(5)).await;
        cache.evict(ttl);
        // Assert
        assert!(!cache.covers(location(0, 0), location(0, 1)));
        assert!(cache.covers(location(0, 1), location(0, 2)));
    }

    #[tokio::test(start_paused = true)]
    async fn evicting_newer_location_keeps_fresh_fetch_known_range() {
        // Arrange: a high-location live object is older than a low-location fetched range
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        let _ = cache.insert_live(stream_object(5, 0));
        tokio::time::advance(Duration::from_secs(6)).await;
        cache.insert_fetch_known_range(location(0, 0), location(2, 0));
        // Act: only the live g5 object is past TTL
        tokio::time::advance(Duration::from_secs(5)).await;
        cache.evict(ttl);
        // Assert
        assert!(cache.covers(location(0, 0), location(2, 0)));
        assert!(!cache.covers(location(5, 0), location(5, 1)));
    }

    #[tokio::test(start_paused = true)]
    async fn evict_removes_fetch_known_range_for_deleted_objects() {
        // Arrange: a completed upstream FETCH made [g0:o0, g3:o0) known
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        let _ = cache.insert(stream_object(0, 0));
        cache.insert_fetch_known_range(location(0, 0), location(3, 0));
        // Act: object g0:o0 expires
        tokio::time::advance(Duration::from_secs(11)).await;
        cache.evict(ttl);
        // Assert: coverage can no longer claim the deleted head object
        assert!(!cache.covers(location(0, 0), location(1, 0)));
        assert!(cache.covers(location(0, 1), location(3, 0)));
    }

    #[tokio::test(start_paused = true)]
    async fn evict_keeps_an_open_group_visible_after_its_objects_expire() {
        // Arrange: live ingest may pause long after the header; the open subgroup
        // is what keeps egress waiters alive
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        let _open = open_group(&cache, 0, &[0]);
        // Act
        tokio::time::advance(Duration::from_secs(100)).await;
        cache.evict(ttl);
        // Assert
        assert!(cache.is_empty());
        assert_eq!(subgroup_keys_in_group(&cache, 0), vec![stream_key(0)]);
    }

    #[tokio::test(start_paused = true)]
    async fn evict_forgets_the_runs_of_a_vanished_group() {
        // Arrange
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        insert_aborted_group(&cache, 0, &[0]);
        drop(cache.open_subgroup(stream_key(0)));
        let mut subgroup_opened_receiver = cache.subscribe_subgroup_opened();
        tokio::time::advance(Duration::from_secs(11)).await;
        // Act
        cache.evict(ttl);
        let _open = cache.open_subgroup(stream_key(0));
        // Assert: numbered past the two forgotten runs, which no reopening counts
        assert_eq!(
            subgroup_opened_receiver
                .try_recv()
                .map(|run| run.generation),
            Ok(2)
        );
        assert_eq!(cache.read().reopen_count_in_group(0, None), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn evict_keeps_the_runs_of_a_group_while_a_reader_holds_it() {
        // Arrange: an aborted run whose objects expire while a reader is alive
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        insert_aborted_group(&cache, 0, &[0]);
        let reader = cache.hold_group_runs(0);
        tokio::time::advance(Duration::from_secs(11)).await;

        // Act
        cache.evict(ttl);
        let held = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::after(0)).await;

        // Assert: the aborted run is still known while the reader lives
        assert!(matches!(held, Ok(NextObject::Aborted)), "{held:?}");

        // Act: the reader drops and the next eviction forgets the group
        drop(reader);
        cache.evict(ttl);
        let dropped = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(0)).await;

        // Assert
        assert!(matches!(dropped, Ok(NextObject::Finished)), "{dropped:?}");
        assert!(cache.read().group_run_tokens.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn evict_keeps_the_runs_of_a_group_while_any_reader_holds_it() {
        // Arrange: two readers share the group's token; the newer one drops first
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        insert_aborted_group(&cache, 0, &[0]);
        let first = cache.hold_group_runs(0);
        let second = cache.hold_group_runs(0);
        drop(second);
        tokio::time::advance(Duration::from_secs(11)).await;

        // Act
        cache.evict(ttl);
        let held = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::after(0)).await;

        // Assert: the first reader still keeps the records
        assert!(matches!(held, Ok(NextObject::Aborted)), "{held:?}");
        drop(first);
        cache.evict(ttl);
        let dropped = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(0)).await;
        assert!(matches!(dropped, Ok(NextObject::Finished)), "{dropped:?}");
    }

    #[tokio::test]
    async fn memory_cap_eviction_forgets_the_runs_of_a_group_whose_reader_left() {
        // Arrange: an aborted run a reader held and then dropped
        let cache = TrackCache::new();
        insert_aborted_group(&cache, 0, &[0]);
        drop(cache.hold_group_runs(0));

        // Act
        cache.evict_one_for_memory_cap();
        let next = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(0)).await;

        // Assert: no periodic eviction is needed to forget the group
        assert!(matches!(next, Ok(NextObject::Finished)), "{next:?}");
    }

    #[test]
    fn reacquiring_a_group_token_replaces_a_dead_one() {
        // Arrange: acquire and drop the token repeatedly for one open group,
        // and leave dead tokens on other groups too
        let cache = TrackCache::new();
        let open = cache.open_subgroup(stream_key(0));
        for _ in 0..16 {
            drop(cache.hold_group_runs(0));
        }
        for group_id in 1..4 {
            drop(cache.hold_group_runs(group_id));
        }
        let token = cache.hold_group_runs(0);

        // Assert: the ledger holds one weak token per group
        assert_eq!(cache.read().group_run_tokens.len(), 4);
        assert_eq!(
            cache
                .read()
                .group_run_tokens
                .get(&0)
                .unwrap()
                .strong_count(),
            1
        );

        // Act: the last token drops and the group closes
        drop(token);
        drop(open);
        cache.evict(Duration::from_secs(10));

        // Assert: the dead weak token is gone with the group's records
        assert!(cache.read().group_run_tokens.is_empty());
    }

    #[test]
    fn evict_keeps_the_runs_of_an_aborted_group_whose_objects_remain() {
        // Arrange
        let cache = TrackCache::new();
        insert_aborted_group(&cache, 0, &[0]);
        let mut subgroup_opened_receiver = cache.subscribe_subgroup_opened();
        // Act
        cache.evict(Duration::from_secs(10));
        let _reopened = cache.open_subgroup(stream_key(0));
        // Assert: the reopened run starts past the object the aborted run left
        assert_eq!(
            subgroup_opened_receiver
                .try_recv()
                .map(|run| run.first_object_id),
            Ok(ObjectCursor::At(1))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn evict_forgets_the_runs_of_a_group_that_closes_after_its_objects_left() {
        // Arrange: the open group's only object was evicted, then the group aborted
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        let open = open_group(&cache, 0, &[0]);
        tokio::time::advance(Duration::from_secs(11)).await;
        cache.evict(ttl);
        drop(open);
        drop(cache.open_subgroup(stream_key(0)));
        let mut subgroup_opened_receiver = cache.subscribe_subgroup_opened();
        // Act
        cache.evict(ttl);
        let _open = cache.open_subgroup(stream_key(0));
        // Assert: numbered past the two forgotten runs, which no reopening counts
        assert_eq!(
            subgroup_opened_receiver
                .try_recv()
                .map(|run| run.generation),
            Ok(2)
        );
        assert_eq!(cache.read().reopen_count_in_group(0, None), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn eviction_generation_increments_only_when_objects_are_removed() {
        // Arrange
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        let _ = cache.insert_live(stream_object(0, 0));
        // Act / Assert: nothing expired yet
        cache.evict(ttl);
        assert_eq!(cache.eviction_generation(), 0);
        // Act / Assert: the object expired
        tokio::time::advance(Duration::from_secs(11)).await;
        cache.evict(ttl);
        assert_eq!(cache.eviction_generation(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn live_insert_after_eviction_does_not_reclaim_the_hole() {
        // Arrange: object 0 of an open group expired and was evicted
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        let open = open_group(&cache, 0, &[0]);
        tokio::time::advance(Duration::from_secs(11)).await;
        cache.evict(ttl);
        // Act: the group keeps going
        let _ = open.insert(stream_object(0, 1));
        // Assert: the evicted position stays unknown (§9.2.1.3), the new one is known
        assert!(!cache.covers(location(0, 0), location(0, 1)));
        assert!(cache.covers(location(0, 1), location(0, 2)));
    }

    #[tokio::test(start_paused = true)]
    async fn closing_a_group_after_eviction_claims_only_the_tail() {
        // Arrange
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        let open = open_group(&cache, 0, &[0, 1]);
        tokio::time::advance(Duration::from_secs(11)).await;
        cache.evict(ttl);
        // Act
        open.finish();
        // Assert: "no more objects after 1" is known, positions 0 and 1 are not
        assert!(!cache.covers(location(0, 0), location(0, 2)));
        assert!(cache.covers(location(0, 2), location(0, 0)));
    }

    #[tokio::test(start_paused = true)]
    async fn reordered_lower_object_id_does_not_reclaim_the_evicted_frontier() {
        // Arrange: object 5 arrived first (claiming 0..=4 as skipped) and was later evicted
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        let open = open_group(&cache, 0, &[5]);
        tokio::time::advance(Duration::from_secs(11)).await;
        cache.evict(ttl);
        // Act: a lower id from another subgroup arrives afterwards
        let _ = open.insert(stream_object_in_subgroup(0, 1, 2));
        // Assert: its own position is known again, the evicted object's is not
        assert!(cache.covers(location(0, 2), location(0, 3)));
        assert!(!cache.covers(location(0, 5), location(0, 6)));
    }
}

#[cfg(test)]
mod fetch_tests {
    use moqt::object::ObjectStatus;
    use proptest::prelude::*;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::modules::{
        data_plane::cache::subgroup_key::SubgroupKey,
        test_support::relay_harness::fixtures::cached_object::{
            arriving_object, datagram_object, fetch_all, insert_aborted_group, insert_closed_group,
            open_group, status_object, stream_key, stream_object, stream_object_in_subgroup,
        },
    };

    fn object_ids(objects: &[moqt::object::Object]) -> Vec<(u64, u64)> {
        objects
            .iter()
            .map(|object| (object.location.group_id, object.location.object_id))
            .collect()
    }

    fn spawn_fetch(
        cache: &Arc<TrackCache>,
        start: moqt::object::Location,
        end: moqt::object::Location,
    ) -> JoinHandle<Result<Vec<moqt::object::Object>, FetchInterrupted>> {
        let cache = cache.clone();
        tokio::spawn(async move {
            fetch_all(&cache, start, end, moqt::object::GroupOrder::Ascending).await
        })
    }

    async fn fetch(
        cache: &TrackCache,
        start: moqt::object::Location,
        end: moqt::object::Location,
    ) -> Vec<moqt::object::Object> {
        fetch_all(cache, start, end, moqt::object::GroupOrder::Ascending)
            .await
            .unwrap()
    }

    fn resolve(
        cache: &TrackCache,
        start: moqt::object::Location,
        end: moqt::object::Location,
    ) -> FetchRangeResolution {
        cache.resolve_fetch_range(start, end, FetchContext::default())
    }

    fn serve_to(end_location: moqt::object::Location) -> FetchRangeResolution {
        FetchRangeResolution::Serve { end_location }
    }

    #[test]
    fn resolve_fetch_range_returns_not_covered_for_empty_cache() {
        // Arrange / Act / Assert: no cached objects means the relay cannot safely FIN a fetch stream
        assert_eq!(
            resolve(&TrackCache::new(), location(0, 0), location(0, 1)),
            FetchRangeResolution::NotCovered
        );
    }

    #[test]
    fn a_finished_track_is_served_past_its_end_while_no_publisher_sends_it() {
        // Arrange: the track ended at (0, 2)
        let cache = TrackCache::new();
        insert_closed_group(&cache, 0, &[0, 1]);
        let _ = cache.insert(status_object(0, 2, ObjectStatus::EndOfTrack));
        let reported = FetchContext {
            may_be_behind: true,
            ..FetchContext::default()
        };

        // Act
        let resolution = cache.resolve_fetch_range(location(0, 0), location(5, 0), reported);

        // Assert
        assert_eq!(resolution, serve_to(location(0, 3)));
    }

    fn reported_by_publishers(largest: moqt::object::Location) -> FetchContext {
        FetchContext {
            known_largest: Some(largest),
            ..FetchContext::default()
        }
    }

    #[test]
    fn resolve_fetch_range_reaches_a_largest_the_cache_does_not_hold() {
        // Arrange: the relay left the group after object 1, and a publisher
        // then reported object 3
        let cache = TrackCache::new();
        insert_aborted_group(&cache, 0, &[0, 1]);
        let reported = reported_by_publishers(location(0, 3));

        // Act
        let resolution = cache.resolve_fetch_range(location(0, 0), location(0, 4), reported);
        let end_at_hand = cache.known_end_location(location(0, 0), location(0, 4), reported);

        // Assert
        assert_eq!(resolution, FetchRangeResolution::NotCovered);
        assert_eq!(end_at_hand, Some(location(0, 4)));
    }

    #[test]
    fn resolve_fetch_range_does_not_wait_for_an_object_before_the_reported_largest() {
        // Arrange: live delivery resumed after the Largest Object (0, 3)
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        let _open = open_group(&cache, 0, &[0, 1, 4]);

        // Act
        let resolution = cache.resolve_fetch_range(
            location(0, 0),
            location(0, 4),
            reported_by_publishers(location(0, 3)),
        );

        // Assert
        assert_eq!(resolution, FetchRangeResolution::NotCovered);
    }

    #[test]
    fn resolve_fetch_range_asks_for_an_object_below_one_already_received() {
        // Arrange: (0, 3) arrived and (0, 2) did not
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        let _open = open_group(&cache, 0, &[0, 1, 3]);

        // Act
        let resolution = cache.resolve_fetch_range(
            location(0, 0),
            location(0, 4),
            reported_by_publishers(location(0, 1)),
        );

        // Assert
        assert_eq!(resolution, FetchRangeResolution::NotCovered);
    }

    #[test]
    fn resolve_fetch_range_that_waits_for_gaps_waits_for_an_object_under_way() {
        // Arrange: (0, 2), the Largest Object a publisher reported, is still
        // arriving, and (0, 1) is not here
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        let open = open_group(&cache, 0, &[0]);
        let _writer = open.begin_object(arriving_object(0, 2), 8);
        let context = FetchContext {
            known_largest: Some(location(0, 2)),
            waits_for_gaps: true,
            ..FetchContext::default()
        };

        // Act
        let resolution = cache.resolve_fetch_range(location(0, 0), location(0, 3), context);

        // Assert
        assert_eq!(resolution, serve_to(location(0, 3)));
    }

    #[test]
    fn resolve_fetch_range_is_not_covered_across_a_gap_of_a_whole_group() {
        // Arrange: (0, 1) never arrived, and group 0 is over
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        insert_closed_group(&cache, 0, &[0, 2]);
        insert_closed_group(&cache, 1, &[0]);

        // Act: End Object ID 0 asks for the whole group
        let resolution = resolve(&cache, location(0, 0), location(0, 0));

        // Assert
        assert_eq!(resolution, FetchRangeResolution::NotCovered);
    }

    proptest! {
        #[test]
        fn a_range_served_from_a_cache_no_subgroup_is_open_in_is_fetched_whole(
            groups in prop::collection::vec(
                (prop::collection::btree_set(0..4u64, 1..4), any::<bool>()),
                2..4,
            ),
            start in (0..2u64, prop_oneof![3 => Just(0), 1 => 0..4u64]),
            end in (0..3u64, prop_oneof![1 => Just(0), 1 => 0..5u64]),
        ) {
            // Arrange
            let cache = TrackCache::new();
            cache.begin_live_ingest();
            for (group_id, (object_ids, finished)) in (0..).zip(&groups) {
                let object_ids: Vec<u64> = object_ids.iter().copied().collect();
                if *finished {
                    insert_closed_group(&cache, group_id, &object_ids);
                } else {
                    insert_aborted_group(&cache, group_id, &object_ids);
                }
            }
            let (start, end) = (location(start.0, start.1), location(end.0, end.1));

            // Act / Assert: nothing changes after the range is resolved
            if let FetchRangeResolution::Serve { end_location } =
                resolve(&cache, start, end)
            {
                let fetched = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .start_paused(true)
                    .build()
                    .unwrap()
                    .block_on(fetch_all(
                        &cache,
                        start,
                        end_location,
                        moqt::object::GroupOrder::Ascending,
                    ));
                prop_assert!(fetched.is_ok(), "{end_location:?} {fetched:?}");
            }
        }
    }

    #[test]
    fn resolve_fetch_range_waits_for_the_end_of_an_older_group_still_open() {
        // Arrange: group 1 started before the stream of group 0 ended
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        let _older = open_group(&cache, 0, &[0, 1]);
        let _newer = open_group(&cache, 1, &[0]);

        // Act
        let resolution = resolve(&cache, location(0, 0), location(1, 1));

        // Assert
        assert_eq!(resolution, serve_to(location(1, 1)));
    }

    #[test]
    fn resolve_fetch_range_ignores_what_is_unknown_before_the_start() {
        // Object 0 was never received, or arrived before a gap
        for held in [&[3, 4][..], &[0, 3, 4]] {
            // Arrange: group 0 is still open after group 1 started
            let cache = TrackCache::new();
            cache.begin_live_ingest();
            let _older = open_group(&cache, 0, held);
            let _newer = open_group(&cache, 1, &[0]);

            // Act
            let [skipped, held_start, coming_start] =
                [1, 3, 5].map(|start| resolve(&cache, location(0, start), location(1, 1)));

            // Assert: 1 never arrives live, and 5 still can
            let serve = serve_to(location(1, 1));
            assert_eq!(skipped, FetchRangeResolution::NotCovered, "{held:?}");
            assert_eq!(held_start, serve, "{held:?}");
            assert_eq!(coming_start, serve, "{held:?}");
        }
    }

    #[tokio::test]
    async fn fetch_from_the_middle_of_a_group_without_its_head_waits_for_its_tail() {
        // Arrange: group 0 was received from object 3 on and is still open
        let cache = Arc::new(TrackCache::new());
        cache.begin_live_ingest();
        let older = open_group(&cache, 0, &[3, 4]);
        insert_closed_group(&cache, 1, &[0]);
        let resolution = resolve(&cache, location(0, 3), location(1, 1));
        let fetch = spawn_fetch(&cache, location(0, 3), location(1, 1));
        tokio::task::yield_now().await;

        // Act
        let _ = older.insert(stream_object(0, 5));
        older.finish();
        let objects = fetch.await.unwrap().unwrap();

        // Assert: served from the cache, not sent upstream
        assert_eq!(resolution, serve_to(location(1, 1)));
        assert_eq!(object_ids(&objects), vec![(0, 3), (0, 4), (0, 5), (1, 0)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_fetch_that_loses_an_object_it_owes_to_eviction_fails_at_once() {
        // Object 0 was never received, or is known
        for held in [&[3, 4][..], &[0, 1, 2, 3, 4]] {
            // Arrange: a FETCH of [0:3, 1:1) has read object 3
            let cache = TrackCache::new();
            cache.begin_live_ingest();
            let older = open_group(&cache, 0, held);
            insert_closed_group(&cache, 1, &[0]);
            let mut cursor = FetchCursor::new(
                &cache,
                location(0, 3),
                location(1, 1),
                moqt::object::GroupOrder::Ascending,
            );
            let first = cursor.next().await.unwrap().unwrap().object.location;

            // Act: object 4 is evicted before it is read, and its stream goes on
            tokio::time::advance(Duration::from_secs(61)).await;
            cache.evict(Duration::from_secs(60));
            let _ = older.insert(stream_object(0, 5));
            let next = tokio::time::timeout(Duration::from_secs(60), cursor.next()).await;

            // Assert
            assert_eq!(first, location(0, 3));
            assert!(
                matches!(next, Ok(Err(FetchInterrupted::Incomplete))),
                "{held:?}: {next:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn resolve_fetch_range_does_not_wait_for_evicted_objects_of_an_open_older_group() {
        // Arrange: group 0 is still open, and all of it has outlived the cache
        // TTL
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        let _older = open_group(&cache, 0, &[0, 1, 2, 3, 4]);
        tokio::time::advance(Duration::from_secs(55)).await;
        let _newer = open_group(&cache, 1, &[0]);
        tokio::time::advance(Duration::from_secs(10)).await;
        cache.evict(Duration::from_secs(60));

        // Act
        let resolution = resolve(&cache, location(0, 3), location(1, 1));

        // Assert: the live streams have passed object 3, so it is asked for
        assert_eq!(resolution, FetchRangeResolution::NotCovered);
    }

    #[test]
    fn resolve_fetch_range_does_not_wait_for_what_was_published_while_paused() {
        // Arrange: the publisher left the stream of group 0 open when it was
        // paused, and named (0, 3) as its Largest Object when it resumed
        for (held, next_group_arrived) in
            [(&[0, 1][..], false), (&[0, 1], true), (&[0, 1, 2], true)]
        {
            let cache = TrackCache::new();
            cache.begin_live_ingest();
            let _abandoned = open_group(&cache, 0, held);
            cache.note_largest(location(0, 3));
            // A late statement of an older Largest Object takes nothing back.
            cache.note_largest(location(0, 0));
            let _newer = next_group_arrived.then(|| open_group(&cache, 1, &[0]));

            // Act
            let resolution = resolve(&cache, location(0, 0), location(0, 4));

            // Assert: what is missing up to (0, 3) is asked of the publisher
            assert_eq!(
                resolution,
                FetchRangeResolution::NotCovered,
                "{held:?} {next_group_arrived}"
            );
        }
    }

    #[test]
    fn resolve_fetch_range_waits_past_the_stated_largest_on_an_older_group() {
        // Arrange: the publisher stated (0, 1) and went on to group 1
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        let _older = open_group(&cache, 0, &[0, 1]);
        cache.note_largest(location(0, 1));
        let _newer = open_group(&cache, 1, &[0]);

        // Act
        let resolution = resolve(&cache, location(0, 0), location(1, 1));

        // Assert: the tail of group 0 is still on its way
        assert_eq!(resolution, serve_to(location(1, 1)));
    }

    #[test]
    fn resolve_fetch_range_waits_past_what_a_departed_publisher_stated() {
        // Arrange: the track started over after a publisher stated (0, 3)
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        cache.note_largest(location(0, 3));
        cache.publisher_left();
        let _older = open_group(&cache, 0, &[0, 1]);
        let _newer = open_group(&cache, 1, &[0]);

        // Act
        let resolution = resolve(&cache, location(0, 0), location(1, 1));

        // Assert: the tail of group 0 is still on its way
        assert_eq!(resolution, serve_to(location(1, 1)));
    }

    proptest! {
        #[test]
        fn a_range_served_from_the_cache_reaches_every_largest_the_relay_knows(
            cached in prop::collection::btree_set(0..6u64, 0..6),
            noted in prop::option::of(0..8u64),
            reported in prop::option::of(0..8u64),
            live in any::<bool>(),
            may_be_behind in any::<bool>(),
            start in 0..6u64,
            end in 1..9u64,
        ) {
            // Arrange: `noted` is a largest the cache remembers without
            // holding its object
            let cache = TrackCache::new();
            if live {
                cache.begin_live_ingest();
            }
            let object_ids: Vec<u64> = cached.iter().copied().collect();
            let _open = open_group(&cache, 0, &object_ids);
            if let Some(object_id) = noted {
                cache.note_largest(location(0, object_id));
            }
            let elsewhere = FetchContext {
                known_largest: reported.map(|object_id| location(0, object_id)),
                may_be_behind,
                ..FetchContext::default()
            };

            // Act
            let resolution =
                cache.resolve_fetch_range(location(0, start), location(0, end), elsewhere);

            // Assert: a served range ends at the largest location known from any
            // source and lacks nothing; a track that may be behind is served
            // by the cache alone only when the request does not go past it
            let largest = cached.last().copied().max(noted).max(reported);
            let known = |below: u64| (start..below).all(|id| cached.contains(&id));
            match resolution {
                FetchRangeResolution::Serve { end_location } => {
                    prop_assert_eq!(Some(end_location), largest.map(|largest| location(0, end.min(largest + 1))));
                    let decided_below = if may_be_behind { end } else { end_location.object_id };
                    prop_assert!(known(decided_below));
                }
                FetchRangeResolution::InvalidRange => {
                    prop_assert!(
                        start >= end
                            || (live && !may_be_behind && largest.is_none_or(|largest| start > largest))
                    );
                }
                FetchRangeResolution::NoObjects => prop_assert!(false, "no position is known to be empty"),
                FetchRangeResolution::NotCovered => {}
            }
        }
    }

    #[test]
    fn resolve_fetch_range_accepts_explicit_range() {
        // Arrange: group 0 has exactly the requested object coverage
        let cache = TrackCache::new();
        let _open = open_group(&cache, 0, &[0, 1, 2]);
        // Act / Assert
        assert_eq!(
            resolve(&cache, location(0, 0), location(0, 3)),
            serve_to(location(0, 3))
        );
    }

    #[test]
    fn resolve_fetch_range_is_not_covered_across_a_skipped_object_id() {
        // Arrange: object 1 was skipped by the publisher, so its existence is
        // undecided (§10.4.2) and the relay must not FIN a range spanning it
        let cache = TrackCache::new();
        let _open = open_group(&cache, 0, &[0, 2]);
        // Act / Assert
        assert_eq!(
            resolve(&cache, location(0, 0), location(0, 3)),
            FetchRangeResolution::NotCovered
        );
        assert_eq!(
            resolve(&cache, location(0, 2), location(0, 3)),
            serve_to(location(0, 3))
        );
    }

    #[test]
    fn resolve_fetch_range_rejects_missing_group() {
        // Arrange: group 1 is absent between cached group 0 and requested group 2
        let cache = TrackCache::new();
        insert_closed_group(&cache, 0, &[0]);
        let _open = open_group(&cache, 2, &[0]);
        // Act / Assert: local FIN would imply group 1 has no objects
        assert_eq!(
            resolve(&cache, location(0, 0), location(2, 1)),
            FetchRangeResolution::NotCovered
        );
    }

    #[test]
    fn resolve_fetch_range_clamps_entire_open_largest_group() {
        // Arrange: end.object_id == 0 requests the full group, but it is still open
        let cache = TrackCache::new();
        let _open = open_group(&cache, 0, &[0, 1, 2]);
        // Act / Assert: unpublished tail objects are not fetched; End Location is largest + 1
        assert_eq!(
            resolve(&cache, location(0, 0), location(0, 0)),
            serve_to(location(0, 3))
        );
    }

    #[test]
    fn resolve_fetch_range_accepts_entire_closed_group() {
        // Arrange
        let cache = TrackCache::new();
        insert_closed_group(&cache, 0, &[0, 1, 2]);
        // Act / Assert
        assert_eq!(
            resolve(&cache, location(0, 0), location(0, 0)),
            serve_to(location(0, 0))
        );
    }

    #[test]
    fn resolve_fetch_range_sends_a_range_after_the_largest_object_upstream() {
        // Arrange: no live ingest, so the cache does not know Largest Object
        let cache = TrackCache::new();
        insert_closed_group(&cache, 0, &[0, 1, 2]);
        // Act / Assert
        assert_eq!(
            resolve(&cache, location(0, 5), location(0, 0)),
            FetchRangeResolution::NotCovered
        );
    }

    #[test]
    fn resolve_fetch_range_sends_a_group_closed_without_objects_upstream() {
        // Arrange: group 1 opened and closed without objects between two live groups
        let cache = TrackCache::new();
        let _g0 = open_group(&cache, 0, &[0]);
        insert_closed_group(&cache, 1, &[]);
        let _g2 = open_group(&cache, 2, &[0]);
        // Act / Assert
        assert_eq!(
            resolve(&cache, location(1, 0), location(1, 0)),
            FetchRangeResolution::NotCovered
        );
    }

    #[test]
    fn resolve_fetch_range_serves_in_flight_groups_before_close() {
        // Arrange: live ingest delivered g0/g1 objects but their FINs have not
        // been processed yet (QUIC gives no cross-stream ordering)
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        let _g0 = open_group(&cache, 0, &[0, 1, 2]);
        let _g1 = open_group(&cache, 1, &[0, 1]);
        // Act / Assert: serve and let delivery wait for the pending closes
        assert_eq!(
            resolve(&cache, location(0, 0), location(1, 2)),
            serve_to(location(1, 2))
        );
    }

    #[test]
    fn resolve_fetch_range_steps_over_a_known_range_without_visiting_each_group_id() {
        // Arrange: a FETCH fill covers {0, 0} through a wall-clock group id; the
        // live group starts 2,000,000 ids later
        const FILLED_TO: u64 = 1_791_962_098_067_012;
        const LIVE_GROUP: u64 = FILLED_TO + 2_000_000;
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        cache.insert_fetch_known_range(location(0, 0), location(FILLED_TO, 0));
        let _live = open_group(&cache, LIVE_GROUP, &[0, 1]);

        // Act
        let resolution = resolve(&cache, location(0, 0), location(LIVE_GROUP, 2));

        // Assert: the group ids between the fill and the live group are unknown, so the FETCH goes upstream
        assert_eq!(resolution, FetchRangeResolution::NotCovered);
    }

    #[test]
    fn resolve_fetch_range_not_covered_for_the_rest_of_a_group_whose_stream_ended() {
        // Arrange: g0's upstream stream ended after object 0, but the publisher
        // sent object 1 too; g1 is live
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        insert_aborted_group(&cache, 0, &[0]);
        let _g1 = open_group(&cache, 1, &[0]);
        // Act / Assert
        assert_eq!(
            resolve(&cache, location(0, 0), location(0, 2)),
            FetchRangeResolution::NotCovered
        );
    }

    #[test]
    fn resolve_fetch_range_not_covered_for_open_groups_without_live_ingest() {
        // Arrange: same cache state, but no live ingest is running
        let cache = TrackCache::new();
        let _g0 = open_group(&cache, 0, &[0, 1, 2]);
        let _g1 = open_group(&cache, 1, &[0, 1]);
        // Act / Assert
        assert_eq!(
            resolve(&cache, location(0, 0), location(1, 2)),
            FetchRangeResolution::NotCovered
        );
    }

    #[tokio::test(start_paused = true)]
    async fn resolve_fetch_range_not_covered_when_group_head_was_evicted() {
        // Arrange: live ingest moved on to g1, then g0's only object expired and was evicted
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        let _g0 = open_group(&cache, 0, &[0]);
        tokio::time::advance(Duration::from_secs(11)).await;
        let _g1 = open_group(&cache, 1, &[0]);
        cache.evict(ttl);
        // Act / Assert: evicted knowledge must not be served as an in-flight wait
        assert_eq!(
            resolve(&cache, location(0, 0), location(1, 1)),
            FetchRangeResolution::NotCovered
        );
    }

    #[test]
    fn resolve_fetch_range_start_after_largest_depends_on_live_ingest() {
        // Arrange
        let cache = TrackCache::new();
        let _open = open_group(&cache, 0, &[0]);
        // Act / Assert: without live ingest the relay forwards upstream instead of asserting invalidity
        assert_eq!(
            resolve(&cache, location(0, 1), location(0, 2)),
            FetchRangeResolution::NotCovered
        );
        // Act / Assert: with live ingest Largest is trusted
        cache.begin_live_ingest();
        cache.begin_live_ingest();
        cache.end_live_ingest();
        assert_eq!(
            resolve(&cache, location(0, 1), location(0, 2)),
            FetchRangeResolution::InvalidRange
        );
        cache.end_live_ingest();
        assert_eq!(
            resolve(&cache, location(0, 1), location(0, 2)),
            FetchRangeResolution::NotCovered
        );
    }

    #[test]
    fn resolve_fetch_range_uses_fetch_known_range_before_live_coverage_start() {
        // Arrange: live cache started at g3, then an upstream FETCH filled g0..g2
        let cache = TrackCache::new();
        insert_closed_group(&cache, 3, &[0]);
        let _ = cache.insert(stream_object(0, 0));
        cache.insert_fetch_known_range(location(0, 0), location(3, 0));
        // Act / Assert
        assert_eq!(
            resolve(&cache, location(0, 0), location(3, 0)),
            serve_to(location(3, 0))
        );
    }

    #[test]
    fn resolve_fetch_range_serves_a_fetch_starting_at_the_largest_location() {
        // Arrange: live g0's largest location, where a late subscriber starts (§9.8), is (0, 1)
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        let _open = open_group(&cache, 0, &[0, 1]);
        // Act / Assert
        assert_eq!(
            resolve(&cache, location(0, 1), location(0, 2)),
            serve_to(location(0, 2))
        );
    }

    #[test]
    fn resolve_fetch_range_serves_a_range_ending_where_an_aborted_groups_knowledge_ends() {
        // Arrange: g0 is still live; g1's stream was reset after objects 0 and 1
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        let _g0 = open_group(&cache, 0, &[0]);
        insert_aborted_group(&cache, 1, &[0, 1]);
        // Act / Assert
        assert_eq!(
            resolve(&cache, location(0, 0), location(1, 2)),
            serve_to(location(1, 2))
        );
    }

    #[test]
    fn resolve_fetch_range_is_not_covered_when_the_last_groups_first_object_is_unknown() {
        // Arrange: g0 closed; g1 is live but its object 0 never arrived
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        insert_closed_group(&cache, 0, &[0]);
        let _g1 = open_group(&cache, 1, &[1, 2]);
        // Act / Assert
        assert_eq!(
            resolve(&cache, location(0, 0), location(1, 3)),
            FetchRangeResolution::NotCovered
        );
    }

    #[test]
    fn covers_live_range_from_first_ingested_object_to_open_largest_group() {
        // Arrange: live ingestion started at group 3, groups 3 and 4 closed, group 5 open
        let cache = TrackCache::new();
        insert_closed_group(&cache, 3, &[0]);
        insert_closed_group(&cache, 4, &[0]);
        let _g5 = open_group(&cache, 5, &[0]);
        // Act / Assert
        assert!(cache.covers(location(3, 0), location(5, 1)));
        assert!(!cache.covers(location(0, 0), location(5, 1)));
    }

    #[test]
    fn covers_merged_fetch_and_live_ranges_but_not_the_unknown_tail() {
        // Arrange: upstream FETCH filled groups 0..2, then live ingest reached group 5
        let cache = TrackCache::new();
        cache.insert_fetch_known_range(location(0, 0), location(2, 0));
        insert_closed_group(&cache, 3, &[0]);
        insert_closed_group(&cache, 4, &[0]);
        let _g5 = open_group(&cache, 5, &[0]);
        // Act / Assert
        assert!(cache.covers(location(0, 0), location(5, 1)));
        assert!(!cache.covers(location(0, 0), location(6, 0)));
    }

    #[tokio::test]
    async fn fetch_objects_excludes_end_object() {
        // Arrange
        let cache = TrackCache::new();
        insert_closed_group(&cache, 0, &[0, 1, 2, 3, 4]);
        // Act / Assert
        let objects = fetch(&cache, location(0, 0), location(0, 3)).await;
        assert_eq!(object_ids(&objects), vec![(0, 0), (0, 1), (0, 2)]);
    }

    #[tokio::test]
    async fn fetch_objects_preserves_status_objects() {
        // Arrange: a fill-only group carrying positive knowledge about non-existence
        let cache = TrackCache::new();
        let _ = cache.insert(status_object(0, 2, ObjectStatus::DoesNotExist));
        cache.insert_fetch_known_range(location(0, 0), location(0, 3));
        // Act
        let objects = fetch(&cache, location(0, 0), location(0, 3)).await;
        // Assert
        assert_eq!(object_ids(&objects), vec![(0, 2)]);
        assert_eq!(objects[0].status, ObjectStatus::DoesNotExist);
        assert!(objects[0].payload.is_empty());
    }

    #[tokio::test]
    async fn fetch_objects_end_object_zero_returns_entire_group() {
        // Arrange
        let cache = TrackCache::new();
        insert_closed_group(&cache, 0, &[0, 1, 2, 3, 4]);
        // Act / Assert
        let objects = fetch(&cache, location(0, 0), location(0, 0)).await;
        assert_eq!(
            object_ids(&objects),
            vec![(0, 0), (0, 1), (0, 2), (0, 3), (0, 4)]
        );
    }

    #[tokio::test]
    async fn fetch_objects_filters_range_with_gaps() {
        // Arrange
        let cache = TrackCache::new();
        insert_closed_group(&cache, 0, &[0, 3, 5, 8]);
        // Act / Assert: start 3 inclusive, end 4 exclusive ends before the undecided 4
        let objects = fetch(&cache, location(0, 3), location(0, 4)).await;
        assert_eq!(object_ids(&objects), vec![(0, 3)]);
    }

    #[tokio::test]
    async fn fetch_objects_is_incomplete_across_an_undecided_gap() {
        // Arrange: gapped object_ids 0, 3, 5, 8; ids 4 and 6..7 are undecided
        let cache = TrackCache::new();
        insert_closed_group(&cache, 0, &[0, 3, 5, 8]);
        // Act
        let result = fetch_all(
            &cache,
            location(0, 3),
            location(0, 8),
            moqt::object::GroupOrder::Ascending,
        )
        .await;
        // Assert: a FIN would claim the undecided gap does not exist
        assert!(matches!(result, Err(FetchInterrupted::Incomplete)));
    }

    #[tokio::test]
    async fn fetch_objects_spans_groups_with_exclusive_end() {
        // Arrange
        let cache = TrackCache::new();
        insert_closed_group(&cache, 0, &[0, 1, 2, 3, 4]);
        insert_closed_group(&cache, 1, &[0, 1, 2, 3, 4]);
        // Act / Assert
        let objects = fetch(&cache, location(0, 2), location(1, 3)).await;
        assert_eq!(
            object_ids(&objects),
            vec![(0, 2), (0, 3), (0, 4), (1, 0), (1, 1), (1, 2)]
        );
    }

    #[tokio::test]
    async fn fetch_objects_merges_subgroups_by_object_id() {
        // Arrange: one group split across even and odd object ids
        let cache = TrackCache::new();
        let even = open_group(&cache, 0, &[0, 2, 4]);
        let odd = cache.open_subgroup(SubgroupKey::Stream {
            group_id: 0,
            subgroup_id: 1,
        });
        for object_id in [1, 3, 5] {
            let _ = odd.insert(stream_object_in_subgroup(0, 1, object_id));
        }
        even.finish();
        odd.finish();
        // Act / Assert
        let objects = fetch(&cache, location(0, 0), location(0, 6)).await;
        assert_eq!(
            object_ids(&objects),
            vec![(0, 0), (0, 1), (0, 2), (0, 3), (0, 4), (0, 5)]
        );
    }

    #[tokio::test]
    async fn fetch_objects_includes_datagram_objects() {
        // Arrange
        let cache = TrackCache::new();
        insert_closed_group(&cache, 0, &[0]);
        let _ = cache.insert_live(datagram_object(0, 1));
        // Act
        let objects = fetch(&cache, location(0, 0), location(0, 2)).await;
        // Assert: the cache keeps the datagram preference; moqt gives it its object id as
        // subgroup id when encoding (§10.4.4)
        assert_eq!(object_ids(&objects), vec![(0, 0), (0, 1)]);
        assert_eq!(
            objects[1].forwarding,
            moqt::object::ForwardingPreference::Datagram
        );
    }

    #[tokio::test]
    async fn fetch_objects_descending_groups_keep_objects_ascending() {
        // Arrange
        let cache = TrackCache::new();
        insert_closed_group(&cache, 0, &[0, 1]);
        insert_closed_group(&cache, 1, &[0, 1]);
        // Act
        let objects = fetch_all(
            &cache,
            location(0, 0),
            location(1, 2),
            moqt::object::GroupOrder::Descending,
        )
        .await
        .unwrap();
        // Assert
        assert_eq!(object_ids(&objects), vec![(1, 0), (1, 1), (0, 0), (0, 1)]);
    }

    #[tokio::test]
    async fn fetch_objects_waits_for_in_flight_group() {
        // Arrange: group 0 is open with no objects yet while group 1 already
        // completed — the cross-stream reordering QUIC allows
        let cache = Arc::new(TrackCache::new());
        let open_g0 = cache.open_subgroup(stream_key(0));
        insert_closed_group(&cache, 1, &[0, 1, 2, 3, 4]);
        // Act: fetch [{0,0}, {1,3}) while group 0's objects have not arrived yet
        let fetch = spawn_fetch(&cache, location(0, 0), location(1, 3));
        tokio::task::yield_now().await;
        for object_id in 0..3 {
            let _ = open_g0.insert(stream_object(0, object_id));
        }
        open_g0.finish();
        // Assert: the late group 0 objects are delivered, not silently dropped
        let objects = tokio::time::timeout(Duration::from_secs(5), fetch)
            .await
            .expect("fetch must complete once the in-flight group closes")
            .unwrap()
            .unwrap();
        assert_eq!(
            object_ids(&objects),
            vec![(0, 0), (0, 1), (0, 2), (1, 0), (1, 1), (1, 2)]
        );
    }

    #[tokio::test]
    async fn fetch_objects_aborts_when_track_goes_malformed() {
        // Arrange: a live group whose tail the fetch will wait for
        let cache = Arc::new(TrackCache::new());
        let open = open_group(&cache, 0, &[0]);
        let fetch = spawn_fetch(&cache, location(0, 0), location(0, 3));
        tokio::task::yield_now().await;
        // Act: a conflicting duplicate latches the track mid-wait
        let outcome = open.insert(stream_object_in_subgroup(0, 1, 0));
        assert_eq!(outcome, Err(TrackMalformed));
        // Assert
        let result = tokio::time::timeout(Duration::from_secs(5), fetch)
            .await
            .expect("fetch must abort once the track is malformed")
            .unwrap();
        assert!(matches!(result, Err(FetchInterrupted::Malformed)));
    }

    #[tokio::test]
    async fn fetch_objects_is_incomplete_when_a_waited_subgroup_aborts() {
        // Arrange: the fetch waits on an open group whose stream is then reset upstream
        let cache = Arc::new(TrackCache::new());
        let open = open_group(&cache, 0, &[0]);
        let fetch = spawn_fetch(&cache, location(0, 0), location(0, 3));
        tokio::task::yield_now().await;
        // Act
        drop(open);
        // Assert: the relay must not FIN a range that may be missing objects
        let result = tokio::time::timeout(Duration::from_secs(5), fetch)
            .await
            .expect("fetch must end once the subgroup aborts")
            .unwrap();
        assert_eq!(result, Err(FetchInterrupted::Incomplete));
    }

    #[tokio::test(start_paused = true)]
    async fn fetch_objects_is_incomplete_when_the_ttl_evicts_an_object_of_the_range() {
        // Arrange: object 1 arrived first, so only it is past the TTL when
        // eviction runs; the group closed, so [0:0, 0:3) is decided and cached
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        let group = cache.open_subgroup(stream_key(0));
        let _ = group.insert(stream_object(0, 1));
        tokio::time::advance(Duration::from_secs(6)).await;
        let _ = group.insert(stream_object(0, 0));
        let _ = group.insert(stream_object(0, 2));
        group.finish();
        let mut cursor = FetchCursor::new(
            &cache,
            location(0, 0),
            location(0, 3),
            moqt::object::GroupOrder::Ascending,
        );
        let first = cursor.next().await.unwrap().unwrap();

        // Act: object 1 leaves the cache while the FETCH still owes it
        tokio::time::advance(Duration::from_secs(5)).await;
        cache.evict(ttl);
        let mut rest = Vec::new();
        let interrupted = loop {
            match cursor.next().await {
                Ok(Some(object)) => rest.push(object.object.location),
                Ok(None) => break None,
                Err(interrupted) => break Some(interrupted),
            }
        };

        // Assert: the subscriber is not handed a range with a hole as complete
        assert_eq!(first.object.location, location(0, 0));
        assert_eq!(interrupted, Some(FetchInterrupted::Incomplete));
        assert!(rest.is_empty(), "objects sent after the hole: {rest:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn an_eviction_past_the_fetch_end_does_not_fail_a_running_fetch() {
        // Arrange: object 2 arrived first, so only it is past the TTL when
        // eviction runs; the group closed and a FETCH of [0:0, 0:2) took object 0
        let ttl = Duration::from_secs(10);
        let cache = TrackCache::new();
        let group = cache.open_subgroup(stream_key(0));
        let _ = group.insert(stream_object(0, 2));
        tokio::time::advance(Duration::from_secs(6)).await;
        let _ = group.insert(stream_object(0, 0));
        let _ = group.insert(stream_object(0, 1));
        group.finish();
        let mut cursor = FetchCursor::new(
            &cache,
            location(0, 0),
            location(0, 2),
            moqt::object::GroupOrder::Ascending,
        );
        assert!(cursor.next().await.unwrap().is_some());

        // Act
        tokio::time::advance(Duration::from_secs(5)).await;
        cache.evict(ttl);
        let second = cursor.next().await;
        let end = cursor.next().await;

        // Assert: every position the FETCH owes is still decided
        assert_eq!(cache.occupancy().objects, 2);
        assert!(
            matches!(&second, Ok(Some(object)) if object.object.location == location(0, 1)),
            "{second:?}"
        );
        assert!(matches!(end, Ok(None)), "{end:?}");
    }

    #[tokio::test]
    async fn fetch_objects_is_incomplete_when_a_waited_subgroup_reopens_before_the_fetch_wakes() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let open = open_group(&cache, 0, &[0]);
        let fetch = spawn_fetch(&cache, location(0, 0), location(0, 3));
        tokio::task::yield_now().await;
        // Act
        drop(open);
        let _reopened = cache.open_subgroup(stream_key(0));
        // Assert: the reopened stream cannot restore objects lost with the reset
        let result = tokio::time::timeout(Duration::from_secs(5), fetch)
            .await
            .expect("fetch must end once the subgroup aborts")
            .unwrap();
        assert_eq!(result, Err(FetchInterrupted::Incomplete));
    }
}

#[cfg(test)]
mod max_cache_duration_tests {
    use super::*;
    use crate::modules::data_plane::cache::cached_object::{CacheStamp, RETENTION_LIMIT};
    use crate::modules::test_support::relay_harness::fixtures::cached_object::{
        fetch_all, next_subgroup_object, open_group, stream_key, stream_object,
    };
    use crate::modules::test_support::within;

    const MAX_CACHE_DURATION: Duration = Duration::from_secs(2);

    fn expiring_after(object: CachedObject, max_cache_duration: Duration) -> CachedObject {
        CacheStamp {
            max_cache_duration: Some(max_cache_duration),
            persist: false,
            ..CacheStamp::default()
        }
        .apply(object)
    }
    const RELAY_TTL: Duration = Duration::from_secs(10);

    fn closed_expiring_group(cache: &TrackCache, after: Duration) {
        let open = cache.open_subgroup(stream_key(0));
        let _ = open.insert(expiring_after(stream_object(0, 0), after));
        let _ = open.insert(expiring_after(stream_object(0, 1), after));
        open.finish();
    }

    #[tokio::test(start_paused = true)]
    async fn live_read_reports_an_object_past_its_max_cache_duration_as_lost() {
        // Arrange: object 0 expires, object 1 was received without a limit
        let cache = TrackCache::new();
        let open = cache.open_subgroup(stream_key(0));
        let _ = open.insert(expiring_after(stream_object(0, 0), MAX_CACHE_DURATION));
        let _ = open.insert(stream_object(0, 1));
        tokio::time::advance(MAX_CACHE_DURATION).await;

        // Act
        let next = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(0))
            .await
            .unwrap();

        // Assert: the sender resets before object 1 goes out on a new stream
        assert!(
            matches!(
                next,
                NextObject::Evicted { resume_from } if resume_from == ObjectCursor::after(0)
            ),
            "{next:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fetch_from_cache_stops_at_an_object_past_its_max_cache_duration() {
        // Arrange
        let cache = TrackCache::new();
        closed_expiring_group(&cache, MAX_CACHE_DURATION);
        tokio::time::advance(MAX_CACHE_DURATION).await;

        // Act
        let result = fetch_all(
            &cache,
            location(0, 0),
            location(1, 0),
            moqt::object::GroupOrder::Ascending,
        )
        .await;

        // Assert
        assert!(matches!(result, Err(FetchInterrupted::Incomplete)));
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_object_past_the_fetch_end_does_not_fail_a_fetch_of_known_positions() {
        // Arrange: a fill decided that 1 and 2 do not exist, and object 3 expired
        let cache = TrackCache::new();
        let _ = cache.insert(stream_object(0, 0));
        let _ = cache.insert(expiring_after(stream_object(0, 3), MAX_CACHE_DURATION));
        cache.insert_fetch_known_range(location(0, 0), location(0, 4));
        tokio::time::advance(MAX_CACHE_DURATION).await;
        let resolution =
            cache.resolve_fetch_range(location(0, 0), location(0, 2), FetchContext::default());

        // Act
        let result = fetch_all(
            &cache,
            location(0, 0),
            location(0, 2),
            moqt::object::GroupOrder::Ascending,
        )
        .await;

        // Assert: object 3 is past the range, which is served whole
        assert_eq!(
            resolution,
            FetchRangeResolution::Serve {
                end_location: location(0, 2)
            }
        );
        assert!(
            matches!(&result, Ok(objects) if objects.len() == 1),
            "{result:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_object_at_the_fetch_end_does_not_fail_a_waiting_fetch() {
        // Arrange: a FETCH of [(0, 0), (0, 2)) took object 0 while 1 is undecided
        let cache = TrackCache::new();
        let open = cache.open_subgroup(stream_key(0));
        let _ = open.insert(stream_object(0, 0));
        let _ = open.insert(expiring_after(stream_object(0, 2), MAX_CACHE_DURATION));
        tokio::time::advance(MAX_CACHE_DURATION).await;
        let mut cursor = FetchCursor::new(
            &cache,
            location(0, 0),
            location(0, 2),
            moqt::object::GroupOrder::Ascending,
        );
        assert!(cursor.next().await.unwrap().is_some());

        // Act: a fill decides that object 1 does not exist
        cache.insert_fetch_known_range(location(0, 1), location(0, 2));
        let rest = within(cursor.next()).await;

        // Assert: object 2 is past the range, so its age does not matter
        assert!(matches!(rest, Ok(None)), "{rest:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_fetch_range_holding_an_expired_object_goes_upstream() {
        // Arrange: the range is fully known, so only the expiry stops serving it
        let cache = TrackCache::new();
        closed_expiring_group(&cache, MAX_CACHE_DURATION);
        let before_expiry =
            cache.resolve_fetch_range(location(0, 0), location(0, 2), FetchContext::default());
        tokio::time::advance(MAX_CACHE_DURATION).await;

        // Act
        let after_expiry =
            cache.resolve_fetch_range(location(0, 0), location(0, 2), FetchContext::default());

        // Assert
        assert_eq!(
            before_expiry,
            FetchRangeResolution::Serve {
                end_location: location(0, 2)
            }
        );
        assert_eq!(after_expiry, FetchRangeResolution::NotCovered);
    }

    #[tokio::test(start_paused = true)]
    async fn a_whole_group_fetch_holding_an_expired_object_goes_upstream() {
        // Arrange: end {0, 0} asks for all of group 0
        let cache = TrackCache::new();
        closed_expiring_group(&cache, MAX_CACHE_DURATION);
        tokio::time::advance(MAX_CACHE_DURATION).await;

        // Act
        let resolution =
            cache.resolve_fetch_range(location(0, 0), location(0, 0), FetchContext::default());

        // Assert
        assert_eq!(resolution, FetchRangeResolution::NotCovered);
    }

    #[tokio::test(start_paused = true)]
    async fn evict_keeps_an_object_past_the_relay_ttl_until_its_max_cache_duration() {
        // Arrange
        let cache = TrackCache::new();
        closed_expiring_group(&cache, RELAY_TTL * 3);
        tokio::time::advance(RELAY_TTL * 2).await;

        // Act
        cache.evict(RELAY_TTL);

        // Assert
        assert_eq!(cache.occupancy().objects, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn evict_caps_a_longer_max_cache_duration_at_the_retention_limit() {
        // Arrange
        let cache = TrackCache::new();
        closed_expiring_group(&cache, RETENTION_LIMIT * 2);
        tokio::time::advance(RETENTION_LIMIT + Duration::from_secs(1)).await;

        // Act
        cache.evict(RELAY_TTL);

        // Assert
        assert!(cache.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn evict_drops_the_newest_object_of_a_live_track_at_its_max_cache_duration() {
        // Arrange: well within the relay TTL, and the newest object of a live track
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        let _ = cache.insert_live(expiring_after(stream_object(0, 0), MAX_CACHE_DURATION));
        tokio::time::advance(MAX_CACHE_DURATION).await;

        // Act
        cache.evict(RELAY_TTL);

        // Assert
        assert_eq!(cache.occupancy().objects, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn an_evicted_tail_of_the_newest_open_group_is_asked_upstream() {
        // Arrange: object 1 left the cache while its stream is still open
        let cache = TrackCache::new();
        cache.begin_live_ingest();
        let open = open_group(&cache, 0, &[0]);
        let _ = open.insert(expiring_after(stream_object(0, 1), MAX_CACHE_DURATION));
        tokio::time::advance(MAX_CACHE_DURATION).await;
        cache.evict(RELAY_TTL);

        // Act
        let resolution =
            cache.resolve_fetch_range(location(0, 0), location(0, 2), FetchContext::default());

        // Assert: it is not sent live again, so a wait for it would not give it
        assert_eq!(resolution, FetchRangeResolution::NotCovered);
    }
}

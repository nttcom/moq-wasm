use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ops::{Range, RangeInclusive},
    sync::{Arc, Weak},
};

use moqt::object::ForwardingPreference;
use tokio::time::Instant;

use crate::modules::{
    data_plane::{
        cache::subgroup_key::SubgroupKey,
        cache::{cached_object::CachedObject, known_ranges::KnownRanges},
    },
    domain::{
        location_cursor::LocationCursor, object_cursor::ObjectCursor, session_peer::SessionPeer,
        single_preference::CONVERTED_DATAGRAM_SUBGROUPS,
    },
};

use super::{
    SubgroupRun,
    eviction_queues::{EvictionQueues, MemoryCapClass},
    location,
    partial_object::PartialObject,
};

/// Tells the guards of one opening of a subgroup from those of a later one.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct SubgroupEpoch(u64);

impl SubgroupEpoch {
    /// No open subgroup has it: a guard of a finished subgroup changes nothing.
    pub(super) const FINISHED: Self = Self(0);

    pub(super) fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

pub(super) struct OpenSubgroup {
    pub(super) guards: usize,
    /// Those of `guards` whose stream comes from a client.
    pub(super) client_guards: usize,
    /// Those of `guards` that have delivered no object.
    pub(super) silent_guards: usize,
    pub(super) epoch: SubgroupEpoch,
    pub(super) earliest_first_object_id: Option<u64>,
    pub(super) any_finished: bool,
    /// Past the last object of the stream that got least far among those that
    /// ended without a FIN; `None` when none did. No object before it was lost
    /// to such an end.
    pub(super) lost_from: Option<ObjectCursor>,
}

#[derive(Default)]
pub(super) struct LiveGroup {
    pub(super) open_subgroups: HashMap<SubgroupKey, OpenSubgroup>,
    pub(super) knowledge_frontier: ObjectCursor,
}

impl LiveGroup {
    pub(super) fn has_open_stream(&self) -> bool {
        self.open_subgroups
            .keys()
            .any(|key| matches!(key, SubgroupKey::Stream { .. }))
    }
}

fn subgroup_keys_of(group_id: u64) -> [RangeInclusive<SubgroupKey>; 2] {
    [
        SubgroupKey::Stream {
            group_id,
            subgroup_id: 0,
        }..=SubgroupKey::Stream {
            group_id,
            subgroup_id: u64::MAX,
        },
        SubgroupKey::Datagram { group_id }..=SubgroupKey::Datagram { group_id },
    ]
}

/// draft-14 sets no limit on the subgroups of a group.
pub(crate) const MAX_SUBGROUPS_PER_GROUP: usize = 1024;

#[derive(Debug, Clone, Copy)]
pub(super) struct DatagramRun {
    pub(super) generation: usize,
    pub(super) first_arrival: u64,
    pub(super) closed: bool,
}

#[derive(Default)]
pub(super) struct Ledger {
    /// Written only by `put_object` and `remove_object`, which keep the two
    /// indexes below equal to it.
    objects: BTreeMap<moqt::object::Location, Arc<CachedObject>>,
    /// The objects with a payload, in memory or on disk.
    payload_locations: BTreeSet<moqt::object::Location>,
    /// The persisted objects without one.
    persisted_status_locations: BTreeSet<moqt::object::Location>,
    pub(super) partial_objects: BTreeMap<moqt::object::Location, Arc<PartialObject>>,
    pub(super) live_groups: HashMap<u64, LiveGroup>,
    /// The subgroups whose run ended without being complete, with the first
    /// position it may have lost.
    pub(super) aborted_subgroups: BTreeMap<SubgroupKey, ObjectCursor>,
    pub(super) finished_subgroups: BTreeSet<SubgroupKey>,
    /// For a subgroup whose latest run had a stream end with a FIN: the lowest
    /// first Object ID of such a stream. An aborted run is still complete from
    /// that object on.
    pub(super) fin_first_object_ids: BTreeMap<SubgroupKey, u64>,
    /// Inclusive ranges of IDs ever evicted per stream run. A refill bounds
    /// the reader's search, so it need not split a range.
    evicted_ranges: BTreeMap<(SubgroupKey, usize), BTreeMap<u64, u64>>,
    /// The generation of the first Stream run of every subgroup of a group,
    /// kept as long as the group's run records. A generation never returns for
    /// a subgroup: an egress scheduler would take it for a run already sent.
    first_run_generations: HashMap<u64, usize>,
    /// Above every Stream run generation of the forgotten groups.
    next_first_run_generation: usize,
    reopened_run_first_object_ids: BTreeMap<SubgroupKey, Vec<ObjectCursor>>,
    /// For each time a subgroup reopened after an abort: the first position
    /// the aborted run may have lost. A datagram run has no Object ID range,
    /// so its is 0.
    reopened_lost_from: BTreeMap<SubgroupKey, Vec<ObjectCursor>>,
    /// Live datagrams by (group ID, arrival sequence); removals follow objects
    /// out of the cache so a slow reader never retains their payloads.
    pub(super) datagram_arrivals: BTreeMap<(u64, u64), moqt::object::Location>,
    pub(super) next_datagram_arrival: u64,
    pub(super) datagram_runs: BTreeMap<SubgroupKey, Vec<DatagramRun>>,
    next_datagram_run_generation: usize,
    carries_datagrams: bool,
    /// Stream subgroups on converted Subgroup IDs that an egress reader could
    /// see before the track carried datagrams, and so may have forwarded.
    pub(super) early_converted_id_subgroups: BTreeSet<SubgroupKey>,
    /// Shared with the egress readers of each group; a live token keeps the
    /// group's run records from being forgotten.
    pub(super) group_run_tokens: HashMap<u64, Weak<()>>,
    pub(super) groups_pending_forget: Vec<u64>,
    pub(super) known_ranges: KnownRanges,
    pub(super) eviction_queues: EvictionQueues,
    pub(super) last_open_epoch: SubgroupEpoch,
    pub(super) publisher_left_at: Option<Instant>,
    /// The largest Location a present publisher stated as its own Largest
    /// Object (PUBLISH, SUBSCRIBE_OK, answer to a Forward State update).
    /// Forgotten when the track is left without a publisher, as
    /// `evicted_largest` is.
    pub(super) stated_largest: Option<moqt::object::Location>,
    /// The largest Location of the objects removed from the cache among those
    /// that arrived after `forgotten_at`.
    pub(super) evicted_largest: Option<moqt::object::Location>,
    /// The arrival number of the last object cached.
    pub(super) arrivals: u64,
    /// `arrivals` when the track was last left without a publisher.
    pub(super) forgotten_at: u64,
}

impl Ledger {
    pub(super) fn objects(&self) -> &BTreeMap<moqt::object::Location, Arc<CachedObject>> {
        &self.objects
    }

    /// Adds the object, or replaces the one at its location.
    pub(super) fn put_object(&mut self, object: Arc<CachedObject>) {
        let at = object.object.location;
        self.number_runs_of(at.group_id);
        self.forget_indexes(at);
        if object.payload_len() > 0 {
            self.payload_locations.insert(at);
        } else if object.persisted {
            self.persisted_status_locations.insert(at);
        }
        self.objects.insert(at, object);
    }

    pub(super) fn remove_object(
        &mut self,
        at: moqt::object::Location,
    ) -> Option<Arc<CachedObject>> {
        self.forget_indexes(at);
        self.objects.remove(&at)
    }

    fn forget_indexes(&mut self, at: moqt::object::Location) {
        self.payload_locations.remove(&at);
        self.persisted_status_locations.remove(&at);
    }

    /// Whether the two indexes are what a scan of the objects finds.
    #[cfg(test)]
    pub(super) fn indexes_match_objects(&self) -> bool {
        let with = |wanted: fn(&CachedObject) -> bool| -> BTreeSet<moqt::object::Location> {
            self.objects
                .iter()
                .filter(|(_, object)| wanted(object))
                .map(|(at, _)| *at)
                .collect()
        };
        self.payload_locations == with(|object| object.payload_len() > 0)
            && self.persisted_status_locations
                == with(|object| object.payload_len() == 0 && object.persisted)
    }

    pub(super) fn persisted_status_objects(
        &self,
        group_id: u64,
    ) -> impl Iterator<Item = &Arc<CachedObject>> {
        self.persisted_status_locations
            .range(location(group_id, 0)..=location(group_id, u64::MAX))
            .map(|at| &self.objects[at])
    }

    pub(super) fn is_group_aborted(&self, group_id: u64) -> bool {
        subgroup_keys_of(group_id)
            .into_iter()
            .any(|keys| self.aborted_subgroups.range(keys).next().is_some())
    }

    /// Whether a Stream subgroup opened since its group was last forgotten:
    /// it is then open, finished or aborted.
    pub(super) fn has_opened(&self, key: SubgroupKey) -> bool {
        self.is_open(key)
            || self.finished_subgroups.contains(&key)
            || self.aborted_subgroups.contains_key(&key)
    }

    pub(super) fn refuses_new_subgroup(&self, key: SubgroupKey) -> bool {
        if self.has_opened(key) {
            return false;
        }
        let group_id = key.group_id();
        let open = self
            .live_groups
            .get(&group_id)
            .map_or(0, |live| live.open_subgroups.len());
        let closed: usize = subgroup_keys_of(group_id)
            .into_iter()
            .map(|keys| {
                self.finished_subgroups.range(keys.clone()).count()
                    + self.aborted_subgroups.range(keys).count()
            })
            .sum();
        open + closed >= MAX_SUBGROUPS_PER_GROUP
    }

    /// Called before the group gets an object or an open subgroup.
    pub(super) fn number_runs_of(&mut self, group_id: u64) {
        self.first_run_generations
            .entry(group_id)
            .or_insert(self.next_first_run_generation);
    }

    fn first_run_generation(&self, group_id: u64) -> usize {
        self.first_run_generations
            .get(&group_id)
            .copied()
            .unwrap_or_default()
    }

    pub(super) fn hold_group_runs(&mut self, group_id: u64) -> Arc<()> {
        if let Some(token) = self.group_run_tokens.get(&group_id).and_then(Weak::upgrade) {
            return token;
        }
        let token = Arc::new(());
        self.group_run_tokens
            .insert(group_id, Arc::downgrade(&token));
        token
    }

    /// Run on every periodic eviction: forgets the dead tokens, and the groups
    /// that vanished while a reader held them.
    pub(super) fn retry_pending_forgets(&mut self) {
        self.group_run_tokens
            .retain(|_, token| token.strong_count() > 0);
        let group_ids = std::mem::take(&mut self.groups_pending_forget);
        self.forget_runs_of_groups(group_ids);
    }

    pub(super) fn forget_runs_of_vanished_groups(&mut self, removed: &[moqt::object::Location]) {
        self.forget_runs_of_groups(removed.iter().map(|at| at.group_id).collect());
    }

    fn forget_runs_of_groups(&mut self, mut group_ids: Vec<u64>) {
        group_ids.sort_unstable();
        group_ids.dedup();
        for group_id in group_ids {
            let held = self
                .group_run_tokens
                .get(&group_id)
                .is_some_and(|token| token.strong_count() > 0);
            if self
                .group_objects(group_id, ObjectCursor::At(0))
                .next()
                .is_some()
                || self.live_groups.contains_key(&group_id)
            {
                continue;
            }
            if held {
                self.groups_pending_forget.push(group_id);
                continue;
            }
            let mut reopen_count = 0;
            for keys in subgroup_keys_of(group_id) {
                // Kept once the track carries datagrams, so a refilled group
                // gets the answers live delivery got.
                if !self.carries_datagrams {
                    self.early_converted_id_subgroups
                        .extract_if(keys.clone(), |_| true)
                        .for_each(drop);
                }
                self.aborted_subgroups
                    .extract_if(keys.clone(), |_, _| true)
                    .for_each(drop);
                self.finished_subgroups
                    .extract_if(keys.clone(), |_| true)
                    .for_each(drop);
                self.fin_first_object_ids
                    .extract_if(keys.clone(), |_, _| true)
                    .for_each(drop);
                let run_keys = (*keys.start(), 0)..=(*keys.end(), usize::MAX);
                self.evicted_ranges
                    .extract_if(run_keys, |_, _| true)
                    .for_each(drop);
                self.reopened_lost_from
                    .extract_if(keys.clone(), |_, _| true)
                    .for_each(drop);
                reopen_count = self
                    .reopened_run_first_object_ids
                    .extract_if(keys, |_, _| true)
                    .map(|(_, first_object_ids)| first_object_ids.len())
                    .fold(reopen_count, usize::max);
            }
            self.datagram_runs
                .remove(&SubgroupKey::Datagram { group_id });
            if let Some(first) = self.first_run_generations.remove(&group_id) {
                self.next_first_run_generation =
                    self.next_first_run_generation.max(first + reopen_count + 1);
            }
        }
    }

    /// Called in the critical section that makes `object` readable.
    pub(super) fn record_forwarding(&mut self, object: &moqt::object::Object) {
        match object.forwarding {
            ForwardingPreference::Datagram => self.carries_datagrams = true,
            ForwardingPreference::Subgroup { subgroup_id }
                if subgroup_id >= CONVERTED_DATAGRAM_SUBGROUPS && !self.carries_datagrams =>
            {
                self.early_converted_id_subgroups
                    .insert(SubgroupKey::Stream {
                        group_id: object.location.group_id,
                        subgroup_id,
                    });
            }
            ForwardingPreference::Subgroup { .. } => {}
        }
    }

    pub(super) fn allocate_datagram_arrival(&mut self) -> u64 {
        self.next_datagram_arrival += 1;
        self.next_datagram_arrival
    }

    pub(super) fn record_datagram_arrival(&mut self, at: moqt::object::Location, seq: u64) {
        self.datagram_arrivals.insert((at.group_id, seq), at);
    }

    pub(super) fn forget_datagram_arrival(&mut self, object: &CachedObject) {
        let Some(seq) = object.datagram_arrival_seq else {
            return;
        };
        let group_id = object.object.location.group_id;
        self.datagram_arrivals.remove(&(group_id, seq));
        self.prune_datagram_runs(group_id);
    }

    fn prune_datagram_runs(&mut self, group_id: u64) {
        let key = SubgroupKey::Datagram { group_id };
        let Some(runs) = self.datagram_runs.get_mut(&key) else {
            return;
        };
        loop {
            let Some(first) = runs.first() else {
                self.datagram_runs.remove(&key);
                return;
            };
            let next_start = runs.get(1).map(|run| run.first_arrival);
            let has_arrivals = self
                .datagram_arrivals
                .range((group_id, first.first_arrival)..)
                .take_while(|((group, _), _)| *group == group_id)
                .next()
                .is_some_and(|((_, seq), _)| next_start.is_none_or(|end| *seq < end));
            if has_arrivals || (runs.len() == 1 && !first.closed) {
                return;
            }
            runs.remove(0);
        }
    }

    pub(super) fn open_datagram_run(&mut self, key: SubgroupKey) {
        let first_arrival = self.next_datagram_arrival + 1;
        self.next_datagram_run_generation += 1;
        let generation = self.next_datagram_run_generation;
        self.datagram_runs
            .entry(key)
            .or_default()
            .push(DatagramRun {
                generation,
                first_arrival,
                closed: false,
            });
    }

    pub(super) fn close_datagram_run(&mut self, key: SubgroupKey) {
        if let Some(run) = self
            .datagram_runs
            .get_mut(&key)
            .and_then(|runs| runs.last_mut())
        {
            run.closed = true;
        }
    }

    pub(super) fn first_datagram_arrival(&self, group_id: u64) -> Option<u64> {
        self.datagram_arrivals
            .range((group_id, 0)..)
            .take_while(|((group, _), _)| *group == group_id)
            .next()
            .map(|((_, seq), _)| *seq)
    }

    pub(super) fn record_evicted(&mut self, key: SubgroupKey, object_id: u64) {
        if !matches!(key, SubgroupKey::Stream { .. }) {
            return;
        }
        let reopens_before =
            self.reopened_run_first_object_ids
                .get(&key)
                .map_or(0, |first_object_ids| {
                    first_object_ids.partition_point(|first| *first <= ObjectCursor::At(object_id))
                });
        let generation = self.first_run_generation(key.group_id()) + reopens_before;
        let ranges = self.evicted_ranges.entry((key, generation)).or_default();
        let mut start = object_id;
        if let Some((&prev, &end)) = ranges.range(..=object_id).next_back() {
            if end >= object_id {
                return;
            }
            if end + 1 == object_id {
                start = prev;
            }
        }
        let end = object_id
            .checked_add(1)
            .and_then(|next| ranges.remove(&next))
            .unwrap_or(object_id);
        ranges.insert(start, end);
    }

    /// Whether an object of `key` with an ID in `ids` was evicted, in any run.
    pub(super) fn evicted_in(&self, key: SubgroupKey, ids: &Range<u64>) -> bool {
        let runs = (key, 0)..=(key, usize::MAX);
        !ids.is_empty()
            && self.evicted_ranges.range(runs).any(|(_, evicted)| {
                evicted
                    .range(..ids.end)
                    .next_back()
                    .is_some_and(|(_, &end)| end >= ids.start)
            })
    }

    pub(super) fn group_holds_payload(&self, group_id: u64) -> bool {
        self.payload_locations
            .range(location(group_id, 0)..=location(group_id, u64::MAX))
            .next()
            .is_some()
    }

    pub(super) fn start_run_if_reopening_aborted(&mut self, key: SubgroupKey) {
        if self.is_open(key) || !self.record_reopening_if_aborted(key) {
            return;
        }
        self.fin_first_object_ids.remove(&key);
        let after_cached_objects = self
            .group_objects(key.group_id(), ObjectCursor::At(0))
            .rev()
            .find(|object| object.subgroup_key() == key)
            .map_or(ObjectCursor::At(0), |object| {
                ObjectCursor::after(object.object.location.object_id)
            });
        let first_object_id = after_cached_objects.max(self.latest_run(key).first_object_id);
        self.reopened_run_first_object_ids
            .entry(key)
            .or_default()
            .push(first_object_id);
    }

    /// Returns whether the last run of `key` was aborted; it no longer is.
    pub(super) fn record_reopening_if_aborted(&mut self, key: SubgroupKey) -> bool {
        let Some(lost_from) = self.aborted_subgroups.remove(&key) else {
            return false;
        };
        self.reopened_lost_from
            .entry(key)
            .or_default()
            .push(lost_from);
        true
    }

    pub(super) fn latest_run(&self, key: SubgroupKey) -> SubgroupRun {
        if matches!(key, SubgroupKey::Datagram { .. }) {
            let generation = self
                .datagram_runs
                .get(&key)
                .and_then(|runs| runs.last())
                .map_or(0, |run| run.generation);
            return SubgroupRun {
                key,
                generation,
                first_object_id: ObjectCursor::At(0),
            };
        }
        let first_object_ids = self
            .reopened_run_first_object_ids
            .get(&key)
            .map(Vec::as_slice)
            .unwrap_or_default();
        SubgroupRun {
            key,
            generation: self.first_run_generation(key.group_id()) + first_object_ids.len(),
            first_object_id: first_object_ids.last().copied().unwrap_or_default(),
        }
    }

    /// How often a subgroup of the group reopened after an abort that may have
    /// lost an object before `end_exclusive`, or any when `None`.
    pub(super) fn reopen_count_in_group(&self, group_id: u64, end_exclusive: Option<u64>) -> usize {
        self.reopened_lost_from
            .iter()
            .filter(|(key, _)| key.group_id() == group_id)
            .flat_map(|(_, lost_from)| lost_from)
            .filter(|&&from| end_exclusive.is_none_or(|end| from < ObjectCursor::At(end)))
            .count()
    }

    /// Where the Stream run `generation` ends: `None` for the latest one, and
    /// its very start for a run forgotten before the group came back.
    pub(super) fn superseded_run_end(
        &self,
        key: SubgroupKey,
        generation: usize,
    ) -> Option<ObjectCursor> {
        let Some(index) = generation.checked_sub(self.first_run_generation(key.group_id())) else {
            return Some(ObjectCursor::At(0));
        };
        self.reopened_run_first_object_ids
            .get(&key)?
            .get(index)
            .copied()
    }

    pub(super) fn is_open(&self, key: SubgroupKey) -> bool {
        self.live_groups
            .get(&key.group_id())
            .is_some_and(|live| live.open_subgroups.contains_key(&key))
    }

    /// Split horizon: what only relays still send is not waited for on behalf of
    /// a relay.
    pub(super) fn is_open_for(&self, key: SubgroupKey, subscriber_peer: SessionPeer) -> bool {
        self.live_groups
            .get(&key.group_id())
            .and_then(|live| live.open_subgroups.get(&key))
            .is_some_and(|open| subscriber_peer == SessionPeer::Client || open.client_guards > 0)
    }

    fn open_keys_in_group(&self, group_id: u64) -> impl Iterator<Item = SubgroupKey> {
        self.live_groups
            .get(&group_id)
            .into_iter()
            .flat_map(|live| live.open_subgroups.keys().copied())
    }

    /// A live object proves only its own position (draft-14 §10.4.2: the ids
    /// skipped by a non-zero delta cannot be inferred); the rest of the group is
    /// decided when its last subgroup closes.
    pub(super) fn register_live_object(&mut self, location: moqt::object::Location) {
        self.known_ranges.insert_until(
            LocationCursor::At(location),
            LocationCursor::after(location),
        );
        if let Some(live) = self.live_groups.get_mut(&location.group_id) {
            live.knowledge_frontier = live
                .knowledge_frontier
                .max(ObjectCursor::after(location.object_id));
        }
    }

    pub(super) fn group_objects(
        &self,
        group_id: u64,
        from: ObjectCursor,
    ) -> impl DoubleEndedIterator<Item = &Arc<CachedObject>> {
        self.objects
            .range(from.rest_of_group(group_id))
            .map(|(_, object)| object)
    }

    pub(super) fn last_eviction_before(
        &self,
        key: SubgroupKey,
        generation: usize,
        next: Option<u64>,
    ) -> Option<u64> {
        let ranges = self.evicted_ranges.get(&(key, generation))?;
        let limit = match next {
            Some(id) => id.checked_sub(1)?,
            None => u64::MAX,
        };
        let (_, &end) = ranges.range(..=limit).next_back()?;
        Some(end.min(limit))
    }

    pub(super) fn next_subgroup_object(
        &self,
        key: SubgroupKey,
        from: ObjectCursor,
    ) -> Option<Arc<CachedObject>> {
        self.group_objects(key.group_id(), from)
            .find(|object| object.subgroup_key() == key)
            .cloned()
    }

    pub(super) fn next_subgroup_partial(
        &self,
        key: SubgroupKey,
        from: ObjectCursor,
    ) -> Option<Arc<PartialObject>> {
        self.partial_objects
            .range(from.rest_of_group(key.group_id()))
            .map(|(_, partial)| partial)
            .find(|partial| SubgroupKey::of(&partial.object) == key)
            .cloned()
    }

    pub(super) fn next_group_object(
        &self,
        group_id: u64,
        from: ObjectCursor,
    ) -> Option<Arc<CachedObject>> {
        self.group_objects(group_id, from).next().cloned()
    }

    pub(super) fn positions_decided(
        &self,
        group_id: u64,
        from: ObjectCursor,
        until: LocationCursor,
    ) -> bool {
        match from {
            ObjectCursor::At(object_id) => self
                .known_ranges
                .covers_until(LocationCursor::At(location(group_id, object_id)), until),
            ObjectCursor::PastGroup => true,
        }
    }

    pub(super) fn has_open_subgroup_in_group(&self, group_id: u64) -> bool {
        self.live_groups.contains_key(&group_id)
    }

    pub(super) fn subgroup_runs_in_group(
        &self,
        group_id: u64,
        from: ObjectCursor,
    ) -> Vec<SubgroupRun> {
        let mut keys: BTreeSet<SubgroupKey> = self
            .group_objects(group_id, from)
            .map(|object| object.subgroup_key())
            .collect();
        keys.extend(self.open_keys_in_group(group_id));
        let mut runs = Vec::new();
        for key in keys {
            let latest = self.latest_run(key);
            // Each run of a Datagram group holds its own datagrams.
            let datagram_runs = self.datagram_runs.get(&key).into_iter().flatten();
            runs.extend(
                datagram_runs
                    .filter(|run| run.generation < latest.generation)
                    .map(|run| SubgroupRun {
                        generation: run.generation,
                        ..latest
                    }),
            );
            // So does each run of a reopened Stream subgroup, from where the
            // one before it ends.
            let reopened = self.reopened_run_first_object_ids.get(&key);
            let mut first_object_id = ObjectCursor::At(0);
            for (generation, &end) in
                (self.first_run_generation(group_id)..).zip(reopened.into_iter().flatten())
            {
                if first_object_id.max(from) < end {
                    runs.push(SubgroupRun {
                        key,
                        generation,
                        first_object_id,
                    });
                }
                first_object_id = end;
            }
            runs.push(latest);
        }
        runs
    }

    pub(super) fn groups_in_range(&self, first_group_id: u64, last_group_id: u64) -> Vec<u64> {
        let first_cached_group_from = |group_id: u64| {
            self.objects
                .range(location(group_id, 0)..)
                .next()
                .map(|(location, _)| location.group_id)
        };
        let mut groups: BTreeSet<u64> =
            std::iter::successors(first_cached_group_from(first_group_id), |&group_id| {
                group_id.checked_add(1).and_then(first_cached_group_from)
            })
            .take_while(|&group_id| group_id <= last_group_id)
            .collect();
        groups.extend(
            self.live_groups
                .keys()
                .filter(|group_id| (first_group_id..=last_group_id).contains(group_id)),
        );
        groups.into_iter().collect()
    }

    pub(super) fn largest_location(&self) -> Option<moqt::object::Location> {
        self.objects.last_key_value().map(|(location, _)| *location)
    }

    /// draft-18 §10.2.11: what a relay reports as LARGEST_OBJECT.
    pub(super) fn largest_known(&self) -> Option<moqt::object::Location> {
        self.largest_forgettable().max(self.largest_location())
    }

    /// `largest_known` as it was when `arrivals` was `arrival`: what arrived
    /// live since then is left out, unless it has left the cache again, as
    /// only a FETCH can then give it.
    pub(super) fn largest_before(&self, arrival: u64) -> Option<moqt::object::Location> {
        let cached = self
            .objects
            .iter()
            .rev()
            .find(|(_, object)| !(object.arrived_live && object.arrival > arrival))
            .map(|(location, _)| *location);
        self.largest_forgettable().max(cached)
    }

    fn largest_forgettable(&self) -> Option<moqt::object::Location> {
        self.stated_largest.max(self.evicted_largest)
    }

    /// The position after the last object held or under way.
    pub(super) fn held_end(&self) -> LocationCursor {
        self.largest_location()
            .max(self.partial_objects.keys().next_back().copied())
            .map_or(LocationCursor::At(location(0, 0)), LocationCursor::after)
    }

    /// Whether the object at `at` can still arrive on a live subscription.
    /// While a publisher `can_ask` for it, only an object under way counts, or
    /// one of an older group that the group's live objects have not passed,
    /// with nothing held after it, that is past what a publisher stated as
    /// Largest Object: what it published up to there while paused is never sent
    /// live, whatever stream of the group is still open.
    pub(super) fn can_arrive_live(&self, at: moqt::object::Location, can_ask: bool) -> bool {
        self.partial_objects.contains_key(&at)
            || self.live_groups.get(&at.group_id).is_some_and(|live| {
                !can_ask
                    || (live.knowledge_frontier <= ObjectCursor::At(at.object_id)
                        && self.stated_largest.is_none_or(|stated| stated < at)
                        && self
                            .largest_known()
                            .is_some_and(|largest| at.group_id < largest.group_id)
                        // A FETCH may have brought objects the live ones have
                        // not reached.
                        && self
                            .group_objects(at.group_id, ObjectCursor::At(at.object_id))
                            .next()
                            .is_none())
            })
    }

    pub(super) fn newest_payload_location(&self) -> Option<moqt::object::Location> {
        self.payload_locations.last().copied()
    }

    /// The object of `class` the memory cap evicts next, and when it arrived.
    /// Besides `exempt`, the newest object is kept once memory holds no
    /// payload of it.
    pub(super) fn memory_cap_candidate(
        &self,
        class: MemoryCapClass,
        exempt: [Option<moqt::object::Location>; 2],
    ) -> Option<(Instant, moqt::object::Location)> {
        let newest_without_payload = self
            .objects
            .last_key_value()
            .filter(|(_, object)| object.object.payload.is_empty())
            .map(|(at, _)| *at);
        self.eviction_queues
            .memory_cap_order(class)
            .find(|(_, at)| !exempt.contains(&Some(*at)) && newest_without_payload != Some(*at))
    }

    pub(super) fn has_object_in(
        &self,
        start: moqt::object::Location,
        end: moqt::object::Location,
    ) -> bool {
        self.objects_in(start, end).next().is_some()
    }

    pub(super) fn has_expired_object_in(
        &self,
        start: moqt::object::Location,
        end: moqt::object::Location,
        now: Instant,
    ) -> bool {
        let range = LocationCursor::At(start)..LocationCursor::fetch_end(end);
        self.eviction_queues
            .expired_candidates(now)
            .filter(|at| range.contains(&LocationCursor::At(*at)))
            .any(|at| {
                self.objects
                    .get(&at)
                    .is_some_and(|object| object.is_expired(now))
            })
    }

    fn objects_in(
        &self,
        start: moqt::object::Location,
        end: moqt::object::Location,
    ) -> impl Iterator<Item = &Arc<CachedObject>> {
        let end = LocationCursor::fetch_end(end);
        self.objects
            .range(start..)
            .take_while(move |(at, _)| LocationCursor::At(**at) < end)
            .map(|(_, object)| object)
    }
}

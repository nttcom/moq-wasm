use std::collections::{BTreeMap, BTreeSet};

use tokio::time::Instant;

use crate::modules::data_plane::cache::{cached_object::CachedObject, disk_cache::StoredPayload};

/// Where an object the memory cap may evict keeps its content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemoryCapClass {
    InMemory,
    /// Memory holds only the index entry of what disk holds.
    DiskOnly,
}

#[derive(Default)]
pub(super) struct EvictionQueues {
    arrivals: BTreeSet<(Instant, moqt::object::Location)>,
    /// Every object the memory cap may evict, apart from `disk_only`.
    in_memory: BTreeSet<(Instant, moqt::object::Location)>,
    /// Objects whose content only disk holds, with their `memory_len`.
    disk_only: BTreeMap<(Instant, moqt::object::Location), u64>,
    /// The sum over `disk_only`.
    disk_only_memory_bytes: u64,
    expiries: BTreeSet<(Instant, moqt::object::Location)>,
    segments: Vec<SegmentObjects>,
}

struct SegmentObjects {
    payload: StoredPayload,
    locations: Vec<moqt::object::Location>,
}

impl EvictionQueues {
    pub(super) fn track(&mut self, object: &CachedObject) {
        let at = object.object.location;
        let entry = (object.received_at, at);
        self.arrivals.insert(entry);
        let on_disk = object.persisted || object.stored.is_some();
        if on_disk && object.object.payload.is_empty() {
            self.keep_only_on_disk(entry, object.memory_len());
        } else {
            self.in_memory.insert(entry);
        }
        if let Some(expiry) = object.expiry() {
            self.expiries.insert((expiry, at));
        }
    }

    pub(super) fn forget_memory(&mut self, entry: (Instant, moqt::object::Location)) {
        self.in_memory.remove(&entry);
        if let Some(memory_len) = self.disk_only.remove(&entry) {
            self.disk_only_memory_bytes -= memory_len;
        }
    }

    pub(super) fn keep_only_on_disk(
        &mut self,
        entry: (Instant, moqt::object::Location),
        memory_len: u64,
    ) {
        self.forget_memory(entry);
        self.disk_only.insert(entry, memory_len);
        self.disk_only_memory_bytes += memory_len;
    }

    pub(super) fn disk_only_memory_bytes(&self) -> u64 {
        self.disk_only_memory_bytes
    }

    /// The objects of `class`, oldest first.
    pub(super) fn memory_cap_order(
        &self,
        class: MemoryCapClass,
    ) -> impl Iterator<Item = (Instant, moqt::object::Location)> + '_ {
        let (in_memory, disk_only) = match class {
            MemoryCapClass::InMemory => (Some(&self.in_memory), None),
            MemoryCapClass::DiskOnly => (None, Some(&self.disk_only)),
        };
        in_memory
            .into_iter()
            .flatten()
            .chain(disk_only.into_iter().flat_map(BTreeMap::keys))
            .copied()
    }

    pub(super) fn track_stored(&mut self, object: &CachedObject, stored: &StoredPayload) {
        self.track(object);
        let at = object.object.location;
        match self
            .segments
            .iter_mut()
            .rev()
            .find(|segment| segment.payload.is_in_segment_of(stored))
        {
            Some(segment) => segment.locations.push(at),
            None => self.segments.push(SegmentObjects {
                payload: stored.clone(),
                locations: vec![at],
            }),
        }
    }

    pub(super) fn take_arrived_before(
        &mut self,
        deadline: Instant,
    ) -> Vec<(Instant, moqt::object::Location)> {
        let mut arrived = Vec::new();
        while let Some(&entry) = self.arrivals.first()
            && entry.0 < deadline
        {
            self.arrivals.pop_first();
            arrived.push(entry);
        }
        arrived
    }

    pub(super) fn return_arrival(&mut self, entry: (Instant, moqt::object::Location)) {
        self.arrivals.insert(entry);
    }

    pub(super) fn return_expiry(&mut self, entry: (Instant, moqt::object::Location)) {
        self.expiries.insert(entry);
    }

    pub(super) fn take_expired(&mut self, now: Instant) -> Vec<moqt::object::Location> {
        let mut expired = Vec::new();
        while let Some(&(expiry, at)) = self.expiries.first()
            && expiry <= now
        {
            self.expiries.pop_first();
            expired.push(at);
        }
        self.segments.retain_mut(|segment| {
            let lost = segment.payload.is_lost();
            if lost {
                expired.append(&mut segment.locations);
            }
            !lost
        });
        expired
    }

    pub(super) fn expired_candidates(
        &self,
        now: Instant,
    ) -> impl Iterator<Item = moqt::object::Location> {
        self.expiries
            .iter()
            .take_while(move |(expiry, _)| *expiry <= now)
            .map(|(_, at)| *at)
            .chain(
                self.segments
                    .iter()
                    .filter(|segment| segment.payload.is_lost())
                    .flat_map(|segment| segment.locations.iter().copied()),
            )
    }

    pub(super) fn forget_segments(&mut self) {
        self.segments.clear();
    }
}

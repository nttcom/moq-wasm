use std::collections::BTreeSet;

use tokio::time::Instant;

use crate::modules::data_plane::cache::{cached_object::CachedObject, disk_cache::StoredPayload};

#[derive(Default)]
pub(super) struct EvictionQueues {
    arrivals: BTreeSet<(Instant, moqt::object::Location)>,
    memory_payloads: BTreeSet<(Instant, moqt::object::Location)>,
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
        self.arrivals.insert((object.received_at, at));
        if !object.object.payload.is_empty() {
            self.memory_payloads.insert((object.received_at, at));
        }
        if let Some(expiry) = object.expiry() {
            self.expiries.insert((expiry, at));
        }
    }

    pub(super) fn forget_memory_payload(&mut self, entry: (Instant, moqt::object::Location)) {
        self.memory_payloads.remove(&entry);
    }

    pub(super) fn memory_payload_arrivals(
        &self,
    ) -> impl Iterator<Item = (Instant, moqt::object::Location)> + '_ {
        self.memory_payloads.iter().copied()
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

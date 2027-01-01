use std::{
    collections::BTreeSet,
    sync::{Arc, Weak},
    time::Duration,
};

use dashmap::DashMap;
use tokio::time::Instant;

use crate::modules::{
    data_plane::cache::{
        disk_cache::{DiskCache, DiskSink},
        track_cache::{MemoryCapClass, TrackCache},
        unfinished_bytes::UnfinishedBytes,
    },
    domain::{session_id::SessionId, session_peer::SessionPeer, track_key::TrackKey},
};

pub(crate) struct TrackCacheStore {
    caches: DashMap<TrackKey, Arc<TrackCache>>,
    disk: Option<DiskCache>,
    memory_cache_bytes: u64,
    /// The publisher sessions with an ingest, which holds the strong reference.
    unfinished: DashMap<SessionId, Weak<UnfinishedBytes>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct StoreOccupancy {
    pub(crate) tracks: u64,
    pub(crate) objects: u64,
    pub(crate) payload_bytes: u64,
    pub(crate) disk_payload_bytes: u64,
    pub(crate) disk_max_bytes: u64,
}

impl TrackCacheStore {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_disk(
            None,
            crate::config::CacheConfig::default().memory_cache_bytes,
        )
    }

    pub(crate) fn with_disk(disk: Option<DiskCache>, memory_cache_bytes: u64) -> Self {
        Self {
            caches: DashMap::new(),
            disk,
            memory_cache_bytes,
            unfinished: DashMap::new(),
        }
    }

    /// The count that every ingest from the publisher session shares.
    pub(crate) fn unfinished_bytes_of(
        &self,
        publisher_session_id: SessionId,
        peer: SessionPeer,
    ) -> Arc<UnfinishedBytes> {
        let mut entry = self.unfinished.entry(publisher_session_id).or_default();
        entry.upgrade().unwrap_or_else(|| {
            let unfinished = Arc::new(UnfinishedBytes::new(publisher_session_id, peer));
            *entry = Arc::downgrade(&unfinished);
            unfinished
        })
    }

    fn unfinished_bytes(&self) -> u64 {
        let mut total = 0;
        self.unfinished.retain(|_, session| {
            session
                .upgrade()
                .inspect(|session| total += session.held())
                .is_some()
        });
        total
    }

    pub(crate) fn get(&self, track_key: &TrackKey) -> Option<Arc<TrackCache>> {
        self.caches.get(track_key).map(|v| v.clone())
    }

    pub(crate) fn get_or_create(&self, track_key: &TrackKey) -> Arc<TrackCache> {
        self.caches
            .entry(track_key.clone())
            .or_insert_with(|| {
                Arc::new_cyclic(|cache| {
                    TrackCache::with_disk(self.disk.clone().map(|disk| DiskSink {
                        disk,
                        track_key: track_key.clone(),
                        cache: cache.clone(),
                    }))
                })
            })
            .clone()
    }

    pub(crate) fn forget_downstream_session(&self, session_id: SessionId) {
        for cache in self.caches.iter() {
            cache.forget_downstream_session(session_id);
        }
    }

    pub(crate) fn publisher_left(&self, track_key: &TrackKey) {
        if let Some(cache) = self.get(track_key) {
            cache.publisher_left();
        }
    }

    pub(crate) fn occupancy(&self) -> StoreOccupancy {
        let caches: Vec<Arc<TrackCache>> = self
            .caches
            .iter()
            .map(|entry| entry.value().clone())
            .collect();
        let mut total = StoreOccupancy {
            tracks: caches.len() as u64,
            disk_payload_bytes: self.disk.as_ref().map_or(0, DiskCache::stored_bytes),
            disk_max_bytes: self.disk.as_ref().map_or(0, DiskCache::max_bytes),
            ..StoreOccupancy::default()
        };
        for cache in &caches {
            let occupancy = cache.occupancy();
            total.objects += occupancy.objects;
            total.payload_bytes += occupancy.payload_bytes;
        }
        total
    }

    pub(crate) fn evict(&self, ttl: Duration) {
        let entries: Vec<(TrackKey, Arc<TrackCache>)> = self
            .caches
            .iter()
            .map(|entry| (entry.key().clone(), entry.value().clone()))
            .collect();
        for (_, track) in &entries {
            track.evict(ttl);
        }
        self.evict_memory_over_cap(&entries);
        let empty_keys: Vec<TrackKey> = entries
            .into_iter()
            .filter_map(|(key, track)| track.is_removable(ttl).then_some(key))
            .collect();
        for key in empty_keys {
            self.caches.remove_if(&key, |_, track| {
                Arc::strong_count(track) == 1 && track.is_removable(ttl)
            });
        }
    }

    /// Each class is sure of half the cap: while the total is over it, the
    /// oldest `DiskOnly` object goes if those hold more than half, and the
    /// oldest `InMemory` one otherwise, or one of the other class if there is
    /// none.
    fn evict_memory_over_cap(&self, entries: &[(TrackKey, Arc<TrackCache>)]) {
        // Unfinished objects cannot be evicted; complete ones make room for them.
        let cached: u64 = entries.iter().map(|(_, track)| track.memory_bytes()).sum();
        let mut total = cached + self.unfinished_bytes();
        if total <= self.memory_cache_bytes {
            return;
        }
        let mut disk_only: u64 = entries
            .iter()
            .map(|(_, track)| track.disk_only_memory_bytes())
            .sum();
        let mut in_memory_candidates = MemoryCapCandidates::new(MemoryCapClass::InMemory, entries);
        let mut disk_only_candidates = MemoryCapCandidates::new(MemoryCapClass::DiskOnly, entries);
        let mut evicted = false;
        while total > self.memory_cache_bytes {
            let [first, second] = if disk_only > self.memory_cache_bytes / 2 {
                [&disk_only_candidates, &in_memory_candidates]
            } else {
                [&in_memory_candidates, &disk_only_candidates]
            };
            let Some((class, index)) = first.oldest().or_else(|| second.oldest()) else {
                break;
            };
            let track = &entries[index].1;
            let disk_only_before = track.disk_only_memory_bytes();
            if let Some(freed) = track.evict_for_memory_cap(class) {
                total = total.saturating_sub(freed);
                evicted = true;
            }
            disk_only =
                (disk_only + track.disk_only_memory_bytes()).saturating_sub(disk_only_before);
            in_memory_candidates.refresh(index, track);
            disk_only_candidates.refresh(index, track);
        }
        if evicted {
            tracing::debug!(
                memory_cache_bytes = total,
                "memory cache byte cap evicted the oldest objects"
            );
        }
    }
}

/// The oldest candidate of one class of each track.
struct MemoryCapCandidates {
    class: MemoryCapClass,
    oldest: BTreeSet<(Instant, usize)>,
    /// What `oldest` holds for each track.
    queued: Vec<Option<Instant>>,
}

impl MemoryCapCandidates {
    fn new(class: MemoryCapClass, entries: &[(TrackKey, Arc<TrackCache>)]) -> Self {
        let mut candidates = Self {
            class,
            oldest: BTreeSet::new(),
            queued: vec![None; entries.len()],
        };
        for (index, (_, track)) in entries.iter().enumerate() {
            candidates.refresh(index, track);
        }
        candidates
    }

    fn refresh(&mut self, index: usize, track: &TrackCache) {
        let candidate = track.memory_cap_candidate(self.class);
        if candidate == self.queued[index] {
            return;
        }
        if let Some(received_at) = self.queued[index] {
            self.oldest.remove(&(received_at, index));
        }
        if let Some(received_at) = candidate {
            self.oldest.insert((received_at, index));
        }
        self.queued[index] = candidate;
    }

    fn oldest(&self) -> Option<(MemoryCapClass, usize)> {
        self.oldest.first().map(|&(_, index)| (self.class, index))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::test_support::ns;
    use crate::modules::{
        data_plane::cache::disk_cache::DiskCacheTask,
        test_support::relay_harness::fixtures::disk_cache::{TempDir, wait_until_stored},
    };
    use crate::modules::{
        data_plane::cache::{
            cached_object::{CacheStamp, OBJECT_OVERHEAD_BYTES, RETENTION_LIMIT},
            track_cache::{CacheOccupancy, FetchContext, FetchRangeResolution, location},
        },
        domain::single_preference::SinglePreference,
        test_support::relay_harness::fixtures::cached_object::{
            insert_closed_group, status_object, stream_object_with_payload,
        },
    };
    use bytes::Bytes;
    use moqt::object::{ExtensionHeaders, KeyValuePair, ObjectStatus, VariantType};
    use std::time::Duration;

    const PERSIST: CacheStamp = CacheStamp {
        max_cache_duration: None,
        persist: true,
        status_may_change: false,
    };

    #[test]
    fn an_ended_session_leaves_no_single_preference_behind() {
        // Arrange
        let store = TrackCacheStore::new();
        let cache = store.get_or_create(&TrackKey::new(ns("ns"), "track"));
        cache.fix_single_preference(SessionId::new(2), SinglePreference::Datagrams);
        cache.fix_single_preference(SessionId::new(3), SinglePreference::Datagrams);

        // Act
        store.forget_downstream_session(SessionId::new(2));

        // Assert: session 2's preference is gone; session 3 keeps its own
        assert_eq!(
            cache.fix_single_preference(SessionId::new(2), SinglePreference::Subgroups),
            SinglePreference::Subgroups
        );
        assert_eq!(
            cache.fix_single_preference(SessionId::new(3), SinglePreference::Subgroups),
            SinglePreference::Datagrams
        );
    }

    #[tokio::test(start_paused = true)]
    async fn evict_removes_unreferenced_track() {
        // Arrange: a track held only by the store (the returned Arc is dropped immediately)
        let store = TrackCacheStore::new();
        let key = TrackKey::new(ns("ns"), "track");
        store.get_or_create(&key);
        // Act
        store.evict(Duration::from_secs(10));
        // Assert: strong_count == 1 and the track is empty, so it is reclaimed
        assert!(store.get(&key).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn evict_keeps_unreferenced_track_with_fresh_objects() {
        // Arrange: a publisher ingested one closed group and disconnected, so
        // only the store holds the track (strong_count == 1).
        let ttl = Duration::from_secs(30);
        let store = TrackCacheStore::new();
        let key = TrackKey::new(ns("ns"), "track");
        insert_closed_group(&store.get_or_create(&key), 0, &[0]);

        // Act / Assert: within the TTL the track must survive to serve FETCH.
        tokio::time::advance(Duration::from_secs(1)).await;
        store.evict(ttl);
        assert!(store.get(&key).is_some());

        // Act / Assert: once the objects drain past the TTL, the track is reclaimed.
        tokio::time::advance(Duration::from_secs(31)).await;
        store.evict(ttl);
        assert!(store.get(&key).is_none());
    }

    #[test]
    fn unfinished_objects_push_complete_ones_out_of_a_full_cache() {
        // Arrange: two complete objects that just fit
        let key = TrackKey::new(ns("ns"), "track");
        let object_bytes = OBJECT_OVERHEAD_BYTES + b"payload".len() as u64;
        let store = TrackCacheStore::with_disk(None, 2 * object_bytes);
        let cache = store.get_or_create(&key);
        insert_closed_group(&cache, 0, &[0]);
        insert_closed_group(&cache, 1, &[0]);
        store.evict(Duration::from_secs(60));
        let before = cache.memory_bytes();
        let publisher = store.unfinished_bytes_of(SessionId::new(1), SessionPeer::Client);
        let mut arriving = publisher.object();

        // Act
        assert!(arriving.add(1));
        store.evict(Duration::from_secs(60));

        // Assert
        assert_eq!(before, 2 * object_bytes);
        assert_eq!(cache.memory_bytes(), object_bytes);
    }

    #[tokio::test]
    async fn a_group_on_disk_stays_fetchable_when_another_track_fills_memory() {
        // Arrange: two recorded groups, each a payload and an End of Group, on disk only
        let dir = TempDir::new("memory-cap-groups");
        let disk = DiskCacheTask::run(dir.config(u64::MAX));
        let store = TrackCacheStore::with_disk(Some(disk.handle()), 8 * OBJECT_OVERHEAD_BYTES);
        let recorded = store.get_or_create(&TrackKey::new(ns("app"), "recorded"));
        for group_id in 0..2 {
            recorded
                .insert(PERSIST.apply(stream_object_with_payload(
                    group_id,
                    0,
                    Bytes::from_static(b"payload"),
                )))
                .unwrap();
            recorded
                .insert(PERSIST.apply(status_object(group_id, 1, ObjectStatus::EndOfGroup)))
                .unwrap();
            wait_until_stored(&recorded, location(group_id, 0)).await;
        }
        recorded.insert_fetch_known_range(location(0, 0), location(2, 0));
        recorded.evict(Duration::ZERO);
        let live = store.get_or_create(&TrackKey::new(ns("other-app"), "video"));
        for group_id in 0..8 {
            insert_closed_group(&live, group_id, &[0]);
        }

        // Act
        store.evict(Duration::from_secs(60));

        // Assert
        assert_eq!(recorded.occupancy().objects, 4);
        assert!(matches!(
            recorded.resolve_fetch_range(location(0, 0), location(0, 0), FetchContext::default()),
            FetchRangeResolution::Serve { .. }
        ));
    }

    #[tokio::test]
    async fn objects_only_on_disk_leave_other_tracks_half_of_the_cap() {
        // Arrange: far more index entries of objects on disk than the cap holds
        let dir = TempDir::new("memory-cap-share");
        let disk = DiskCacheTask::run(dir.config(u64::MAX));
        let object_bytes = OBJECT_OVERHEAD_BYTES + b"payload".len() as u64;
        let store = TrackCacheStore::with_disk(Some(disk.handle()), 8 * object_bytes);
        let recorded = store.get_or_create(&TrackKey::new(ns("app"), "recorded"));
        for group_id in 0..40 {
            recorded
                .insert(PERSIST.apply(stream_object_with_payload(
                    group_id,
                    0,
                    Bytes::from_static(b"x"),
                )))
                .unwrap();
            wait_until_stored(&recorded, location(group_id, 0)).await;
        }
        recorded.evict(Duration::ZERO);
        let live = store.get_or_create(&TrackKey::new(ns("other-app"), "video"));
        for group_id in 0..4 {
            insert_closed_group(&live, group_id, &[0]);
        }

        // Act
        store.evict(Duration::from_secs(60));

        // Assert: the live track holds less than half of the cap and keeps all
        assert_eq!(live.occupancy().objects, 4);
        assert!(recorded.occupancy().objects < 40);
        assert!(live.memory_bytes() + recorded.memory_bytes() <= 8 * object_bytes);
    }

    #[test]
    fn occupancy_sums_every_cached_track() {
        // Arrange
        let store = TrackCacheStore::new();
        insert_closed_group(
            &store.get_or_create(&TrackKey::new(ns("ns"), "a")),
            0,
            &[0, 1],
        );
        insert_closed_group(&store.get_or_create(&TrackKey::new(ns("ns"), "b")), 0, &[0]);

        // Act
        let occupancy = store.occupancy();

        // Assert
        assert_eq!(
            occupancy,
            StoreOccupancy {
                tracks: 2,
                objects: 3,
                payload_bytes: 3 * b"payload".len() as u64,
                disk_payload_bytes: 0,
                disk_max_bytes: 0,
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn evict_keeps_an_unreferenced_latched_track_for_the_ttl() {
        // Arrange: a track latched malformed with nothing cached, whose
        // publisher has left, so only the store holds it
        let ttl = Duration::from_secs(30);
        let store = TrackCacheStore::new();
        let key = TrackKey::new(ns("ns"), "track");
        store.get_or_create(&key).mark_malformed();

        // Act
        tokio::time::advance(Duration::from_secs(1)).await;
        store.evict(ttl);
        let within_the_ttl = store.get(&key).is_some_and(|cache| cache.is_malformed());
        tokio::time::advance(ttl).await;
        store.evict(ttl);
        let past_the_ttl = store.get(&key).is_some();

        // Assert: a later request still finds the latch and is answered
        // MALFORMED_TRACK (draft-18 §2.4.2); past the TTL the track goes like
        // any drained one
        assert!(within_the_ttl);
        assert!(!past_the_ttl);
    }

    #[tokio::test]
    async fn evict_keeps_referenced_track() {
        // Arrange: a track someone else still holds (simulating an active ingress/egress)
        let store = TrackCacheStore::new();
        let key = TrackKey::new(ns("ns"), "track");
        let _held = store.get_or_create(&key);
        // Act
        store.evict(Duration::from_secs(10));
        // Assert: strong_count > 1, so the track survives (new-join race avoidance)
        assert!(store.get(&key).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn memory_cap_evicts_a_long_lived_memory_only_track() {
        // Arrange: a publisher sets MAX_CACHE_DURATION to the 1 h retention
        // limit, which keeps its payloads past the 60 s memory TTL
        let stamp = CacheStamp {
            max_cache_duration: Some(RETENTION_LIMIT),
            persist: false,
            status_may_change: false,
        };
        let store = TrackCacheStore::with_disk(None, 6 + OBJECT_OVERHEAD_BYTES);
        let cache = store.get_or_create(&TrackKey::new(ns("ns"), "track"));
        let _ = cache.insert(stamp.apply(stream_object_with_payload(
            0,
            0,
            Bytes::from_static(b"first!"),
        )));
        tokio::time::advance(Duration::from_secs(1)).await;
        let _ = cache.insert(stamp.apply(stream_object_with_payload(
            1,
            0,
            Bytes::from_static(b"second"),
        )));
        cache.insert_fetch_known_range(location(0, 0), location(0, 1));
        tokio::time::advance(Duration::from_secs(60)).await;

        // Act
        store.evict(Duration::from_secs(60));

        // Assert: the oldest payload is gone, the newest stays within the cap,
        // and a fetch over the removed object no longer claims to know it
        assert_eq!(store.occupancy().payload_bytes, 6);
        assert_eq!(store.occupancy().objects, 1);
        assert_eq!(cache.largest_location(), Some(location(1, 0)));
        assert!(!cache.covers(location(0, 0), location(0, 1)));
        assert_eq!(
            cache.resolve_fetch_range(location(0, 0), location(0, 1), FetchContext::default()),
            FetchRangeResolution::NotCovered
        );
        assert_eq!(cache.eviction_generation(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn memory_cap_evicts_the_oldest_payloads_across_tracks() {
        // Arrange: four payloads alternate between two tracks, oldest first
        let store = TrackCacheStore::with_disk(None, 2 * (6 + OBJECT_OVERHEAD_BYTES));
        let a = store.get_or_create(&TrackKey::new(ns("ns"), "a"));
        let b = store.get_or_create(&TrackKey::new(ns("ns"), "b"));
        let _ = a.insert(stream_object_with_payload(
            0,
            0,
            Bytes::from_static(b"aaaaaa"),
        ));
        tokio::time::advance(Duration::from_secs(1)).await;
        let _ = b.insert(stream_object_with_payload(
            0,
            0,
            Bytes::from_static(b"bbbbbb"),
        ));
        tokio::time::advance(Duration::from_secs(1)).await;
        let _ = a.insert(stream_object_with_payload(
            1,
            0,
            Bytes::from_static(b"cccccc"),
        ));
        tokio::time::advance(Duration::from_secs(1)).await;
        let _ = b.insert(stream_object_with_payload(
            1,
            0,
            Bytes::from_static(b"dddddd"),
        ));

        // Act
        store.evict(Duration::from_secs(60));

        // Assert: both tracks lose their group 0 payload and keep group 1
        assert_eq!(
            a.occupancy(),
            CacheOccupancy {
                objects: 1,
                payload_bytes: 6,
            }
        );
        assert_eq!(a.largest_location(), Some(location(1, 0)));
        assert_eq!(
            b.occupancy(),
            CacheOccupancy {
                objects: 1,
                payload_bytes: 6,
            }
        );
        assert_eq!(b.largest_location(), Some(location(1, 0)));
    }

    #[tokio::test(start_paused = true)]
    async fn memory_cap_keeps_a_live_tracks_newest_object_and_newest_payload() {
        // Arrange: a zero cap would evict every payload, but a live track
        // keeps its newest object and its newest payload object
        let store = TrackCacheStore::with_disk(None, 0);
        let track = store.get_or_create(&TrackKey::new(ns("ns"), "a"));
        track.begin_live_ingest();
        let _ = track.insert(stream_object_with_payload(
            0,
            0,
            Bytes::from_static(b"old!!!"),
        ));
        tokio::time::advance(Duration::from_secs(1)).await;
        let _ = track.insert(stream_object_with_payload(
            0,
            1,
            Bytes::from_static(b"new!!!"),
        ));
        tokio::time::advance(Duration::from_secs(1)).await;
        let _ = track.insert(status_object(0, 2, ObjectStatus::EndOfGroup));
        tokio::time::advance(Duration::from_secs(1)).await;
        let only = store.get_or_create(&TrackKey::new(ns("ns"), "b"));
        only.begin_live_ingest();
        let _ = only.insert(stream_object_with_payload(
            0,
            0,
            Bytes::from_static(b"only!!"),
        ));

        // Act
        store.evict(Duration::from_secs(60));

        // Assert: only the non-exempt oldest payload left track a; track b's
        // sole payload is both its newest object and newest payload object
        assert_eq!(
            track.occupancy(),
            CacheOccupancy {
                objects: 2,
                payload_bytes: 6,
            }
        );
        assert_eq!(track.largest_location(), Some(location(0, 2)));
        assert_eq!(
            only.occupancy(),
            CacheOccupancy {
                objects: 1,
                payload_bytes: 6,
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn memory_cap_counts_extension_headers() {
        // Arrange: 100 objects of 1,000 pairs and 1 payload byte against a 1 MiB cap
        let store = TrackCacheStore::with_disk(None, 1024 * 1024);
        let cache = store.get_or_create(&TrackKey::new(ns("ns"), "track"));
        for group_id in 0..100 {
            let mut object = stream_object_with_payload(group_id, 0, Bytes::from_static(b"p"));
            object.object.extension_headers = ExtensionHeaders::new(vec![
                KeyValuePair {
                    key: 2,
                    value: VariantType::Even(0),
                };
                1000
            ]);
            let _ = cache.insert(object);
            tokio::time::advance(Duration::from_millis(1)).await;
        }

        // Act
        store.evict(Duration::from_secs(60));

        // Assert: only as many objects as 1 MiB holds are left
        let object_bytes = 1 + 1000 * size_of::<KeyValuePair>() as u64 + 256;
        assert_eq!(store.occupancy().objects, 1024 * 1024 / object_bytes);
        assert_eq!(cache.largest_location(), Some(location(99, 0)));
    }

    #[tokio::test(start_paused = true)]
    async fn memory_cap_evicts_payload_less_objects_but_the_newest() {
        // Arrange
        let store = TrackCacheStore::with_disk(None, 0);
        let cache = store.get_or_create(&TrackKey::new(ns("ns"), "track"));
        for group_id in 0..3 {
            let _ = cache.insert(status_object(group_id, 0, ObjectStatus::EndOfGroup));
            tokio::time::advance(Duration::from_millis(1)).await;
        }

        // Act
        store.evict(Duration::from_secs(60));

        // Assert
        assert_eq!(store.occupancy().objects, 1);
        assert_eq!(cache.largest_location(), Some(location(2, 0)));
    }

    #[tokio::test(start_paused = true)]
    async fn memory_cap_leaves_objects_within_the_cap() {
        // Arrange: two tracks holding less than the cap
        let store = TrackCacheStore::with_disk(None, 1024);
        let a = store.get_or_create(&TrackKey::new(ns("ns"), "a"));
        let b = store.get_or_create(&TrackKey::new(ns("ns"), "b"));
        let _ = a.insert(stream_object_with_payload(
            0,
            0,
            Bytes::from_static(b"aaaaaa"),
        ));
        tokio::time::advance(Duration::from_secs(1)).await;
        let _ = b.insert(stream_object_with_payload(
            0,
            0,
            Bytes::from_static(b"bbbbbb"),
        ));
        let before = store.occupancy();

        // Act
        store.evict(Duration::from_secs(60));

        // Assert
        assert_eq!(store.occupancy(), before);
        assert_eq!(a.largest_location(), Some(location(0, 0)));
        assert_eq!(b.largest_location(), Some(location(0, 0)));
    }
}

#[cfg(test)]
mod memory_cap_property {
    use std::collections::{BTreeMap, BTreeSet};

    use proptest::{collection::vec, prelude::*};
    use tokio::time::Instant;

    use super::*;
    use crate::modules::test_support::ns;
    use crate::modules::{
        data_plane::cache::{disk_cache::StoredPayload, track_cache::location},
        test_support::relay_harness::fixtures::cached_object::stream_object_with_payload,
    };
    use bytes::Bytes;
    use moqt::object::{ExtensionHeaders, KeyValuePair, VariantType};

    const TTL: Duration = Duration::from_secs(3600);

    #[derive(Clone, Debug)]
    enum Operation {
        Insert {
            track: usize,
            payload_len: usize,
            pairs: usize,
            value_len: usize,
        },
        /// The disk cache took the payload of the track's `nth` object.
        Store {
            track: usize,
            nth: usize,
        },
        SetLive {
            track: usize,
            live: bool,
        },
        Evict,
    }

    fn operation(track_count: usize) -> impl Strategy<Value = Operation> {
        prop_oneof![
            6 => (
                0..track_count,
                prop_oneof![Just(0usize), Just(1usize), 2usize..=16],
                0usize..=3,
                prop_oneof![Just(0usize), 1usize..=64],
            )
                .prop_map(|(track, payload_len, pairs, value_len)| Operation::Insert {
                    track,
                    payload_len,
                    pairs,
                    value_len,
                }),
            4 => (0..track_count, 0usize..40)
                .prop_map(|(track, nth)| Operation::Store { track, nth }),
            1 => (0..track_count, any::<bool>())
                .prop_map(|(track, live)| Operation::SetLive { track, live }),
            3 => Just(Operation::Evict),
        ]
    }

    #[derive(Clone, Copy)]
    struct ModelObject {
        received_at: Instant,
        /// What memory holds; `size` is the payload's length wherever it is.
        payload_len: usize,
        size: usize,
        memory_len: u64,
        stored: bool,
        disk_only: bool,
    }

    struct ModelTrack {
        live_ingests: usize,
        next_group_id: u64,
        objects: BTreeMap<moqt::object::Location, ModelObject>,
    }

    struct Harness {
        store: TrackCacheStore,
        caches: Vec<Arc<TrackCache>>,
        model: Vec<ModelTrack>,
        cap: u64,
    }

    impl Harness {
        fn new(track_count: usize, cap: u64) -> Self {
            let store = TrackCacheStore::with_disk(None, cap);
            let mut caches = Vec::new();
            let mut model = Vec::new();
            for index in 0..track_count {
                let key = TrackKey::new(ns("ns"), format!("track{index}"));
                caches.push(store.get_or_create(&key));
                model.push(ModelTrack {
                    live_ingests: 0,
                    next_group_id: 0,
                    objects: BTreeMap::new(),
                });
            }
            Self {
                store,
                caches,
                model,
                cap,
            }
        }

        fn apply(&mut self, operation: &Operation) -> Result<(), TestCaseError> {
            match *operation {
                Operation::Insert {
                    track,
                    payload_len,
                    pairs,
                    value_len,
                } => {
                    let group_id = self.model[track].next_group_id;
                    self.model[track].next_group_id += 1;
                    let mut object = stream_object_with_payload(
                        group_id,
                        0,
                        Bytes::from(vec![b'p'; payload_len]),
                    );
                    let mut headers = vec![
                        KeyValuePair {
                            key: 2,
                            value: VariantType::Even(0),
                        };
                        pairs
                    ];
                    if value_len > 0 {
                        headers.push(KeyValuePair {
                            key: 11,
                            value: VariantType::Odd(Bytes::from(vec![0; value_len])),
                        });
                    }
                    let memory_len = (payload_len
                        + headers.len() * size_of::<KeyValuePair>()
                        + value_len) as u64
                        + 256;
                    object.object.extension_headers = ExtensionHeaders::new(headers);
                    let received_at = object.received_at;
                    let _ = self.caches[track].insert(object);
                    self.model[track].objects.insert(
                        location(group_id, 0),
                        ModelObject {
                            received_at,
                            payload_len,
                            size: payload_len,
                            memory_len,
                            stored: false,
                            disk_only: false,
                        },
                    );
                }
                Operation::Store { track, nth } => {
                    let Some((&at, object)) = self.model[track].objects.iter_mut().nth(nth) else {
                        return Ok(());
                    };
                    self.caches[track]
                        .record_stored(at, StoredPayload::unwritten(object.payload_len));
                    object.stored = true;
                    object.disk_only |= object.payload_len == 0;
                }
                Operation::SetLive { track, live } => {
                    if live {
                        self.caches[track].begin_live_ingest();
                        self.model[track].live_ingests += 1;
                    } else if self.model[track].live_ingests > 0 {
                        self.caches[track].end_live_ingest();
                        self.model[track].live_ingests -= 1;
                    }
                }
                Operation::Evict => self.evict()?,
            }
            Ok(())
        }

        fn exempt_locations(&self) -> BTreeSet<(usize, moqt::object::Location)> {
            let mut exempt = BTreeSet::new();
            for (track_index, track) in self.model.iter().enumerate() {
                if let Some((at, object)) = track.objects.last_key_value()
                    && object.payload_len == 0
                {
                    exempt.insert((track_index, *at));
                }
                if track.live_ingests == 0 {
                    continue;
                }
                if let Some(at) = track.objects.keys().next_back() {
                    exempt.insert((track_index, *at));
                }
                if let Some(at) = track
                    .objects
                    .iter()
                    .rev()
                    .find(|(_, object)| object.size > 0)
                    .map(|(at, _)| *at)
                {
                    exempt.insert((track_index, at));
                }
            }
            exempt
        }

        fn held(&self) -> impl Iterator<Item = (usize, moqt::object::Location, ModelObject)> + '_ {
            self.model
                .iter()
                .enumerate()
                .flat_map(|(track_index, track)| {
                    track
                        .objects
                        .iter()
                        .map(move |(at, object)| (track_index, *at, *object))
                })
        }

        fn evict(&mut self) -> Result<(), TestCaseError> {
            self.store.evict(TTL);
            let mut total: u64 = self.held().map(|(.., object)| object.memory_len).sum();
            while total > self.cap {
                let exemptions = self.exempt_locations();
                let oldest = |disk_only: bool| {
                    self.held()
                        .filter(|(track_index, at, object)| {
                            object.disk_only == disk_only
                                && !exemptions.contains(&(*track_index, *at))
                        })
                        .min_by_key(|(.., object)| object.received_at)
                };
                let disk_only_memory_bytes: u64 = self
                    .held()
                    .filter(|(.., object)| object.disk_only)
                    .map(|(.., object)| object.memory_len)
                    .sum();
                let over_half = disk_only_memory_bytes > self.cap / 2;
                let Some((track_index, at, object)) =
                    oldest(over_half).or_else(|| oldest(!over_half))
                else {
                    break;
                };
                if object.stored && object.payload_len > 0 {
                    let object = self.model[track_index].objects.get_mut(&at).unwrap();
                    total -= object.payload_len as u64;
                    object.memory_len -= object.payload_len as u64;
                    object.payload_len = 0;
                    object.disk_only = true;
                } else {
                    self.model[track_index].objects.remove(&at);
                    total -= object.memory_len;
                }
            }
            Ok(())
        }

        fn check(&self) -> Result<(), TestCaseError> {
            let mut actual = BTreeMap::new();
            let mut actual_bytes = 0u64;
            for (track_index, cache) in self.caches.iter().enumerate() {
                let payloads = cache.cached_payloads();
                let occupancy = cache.occupancy();
                prop_assert_eq!(
                    occupancy.objects,
                    payloads.len() as u64,
                    "objects in track {}",
                    track_index
                );
                let track_bytes: u64 = payloads.iter().map(|(_, len)| *len as u64).sum();
                prop_assert_eq!(
                    occupancy.payload_bytes,
                    track_bytes,
                    "payload byte counter in track {}",
                    track_index
                );
                prop_assert_eq!(
                    cache.memory_bytes(),
                    self.model[track_index]
                        .objects
                        .values()
                        .map(|object| object.memory_len)
                        .sum::<u64>(),
                    "memory byte counter in track {}",
                    track_index
                );
                for (at, len) in payloads {
                    actual.insert((track_index, at), len);
                }
                actual_bytes += track_bytes;
            }
            let expected: BTreeMap<(usize, moqt::object::Location), usize> = self
                .held()
                .map(|(track_index, at, object)| ((track_index, at), object.payload_len))
                .collect();
            prop_assert_eq!(&actual, &expected, "cached objects match the model");
            prop_assert_eq!(
                self.store.occupancy().payload_bytes,
                actual_bytes,
                "store payload byte counter"
            );
            Ok(())
        }

        fn check_cap(&self) -> Result<(), TestCaseError> {
            let total: u64 = self.caches.iter().map(|cache| cache.memory_bytes()).sum();
            let exempt_bytes: u64 = self
                .exempt_locations()
                .into_iter()
                .map(|(track_index, at)| self.model[track_index].objects[&at].memory_len)
                .sum();
            prop_assert!(
                total <= self.cap + exempt_bytes,
                "total {} exceeds cap {} + exempt {}",
                total,
                self.cap,
                exempt_bytes
            );
            Ok(())
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        #[test]
        fn memory_cap_matches_the_brute_force_model(
            (track_count, cap, operations) in (1usize..=4).prop_flat_map(|track_count| {
                (
                    Just(track_count),
                    prop_oneof![Just(0u64), Just(1u64), 2u64..=3000],
                    vec(operation(track_count), 1..40),
                )
            })
        ) {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .start_paused(true)
                .build()
                .unwrap();
            let _runtime = runtime.enter();
            let mut harness = Harness::new(track_count, cap);

            for operation in &operations {
                runtime.block_on(tokio::time::advance(Duration::from_millis(1)));
                harness.apply(operation)?;
                harness.check()?;
                if matches!(operation, Operation::Evict) {
                    harness.check_cap()?;
                }
            }
        }
    }
}

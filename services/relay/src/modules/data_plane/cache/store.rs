use std::{sync::Arc, time::Duration};

use dashmap::DashMap;

use crate::modules::{
    data_plane::cache::{
        disk_cache::{DiskCache, DiskSink},
        track_cache::TrackCache,
    },
    domain::{session_id::SessionId, track_key::TrackKey},
};

pub(crate) struct TrackCacheStore {
    caches: DashMap<TrackKey, Arc<TrackCache>>,
    disk: Option<DiskCache>,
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
        Self::with_disk(None)
    }

    pub(crate) fn with_disk(disk: Option<DiskCache>) -> Self {
        Self {
            caches: DashMap::new(),
            disk,
        }
    }

    pub(crate) fn get(&self, track_key: &TrackKey) -> Option<Arc<TrackCache>> {
        // clone the Arc to drop the Ref and release the DashMap shard lock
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

    /// `session_id` ended: no track keeps what it fixed for that session.
    pub(crate) fn forget_downstream_session(&self, session_id: SessionId) {
        for cache in self.caches.iter() {
            cache.forget_downstream_session(session_id);
        }
    }

    /// The track's last publisher left; see `TrackCache::publisher_left`.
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
        // Snapshot handles so per-track eviction runs without holding a shard lock.
        let entries: Vec<(TrackKey, Arc<TrackCache>)> = self
            .caches
            .iter()
            .map(|entry| (entry.key().clone(), entry.value().clone()))
            .collect();
        // Consuming the snapshot drops each Arc with its iteration, so the
        // strong_count check below sees only real holders.
        let mut empty_keys = Vec::new();
        for (key, track) in entries {
            track.evict(ttl);
            if track.is_removable(ttl) {
                empty_keys.push(key);
            }
        }
        // Remove only tracks that are drained and not latched within the TTL
        // (is_removable): an unreferenced track must keep serving FETCH until
        // then, and a latch must keep answering MALFORMED_TRACK. Both guards
        // are re-checked under the shard lock because a session may attach,
        // write, and detach in the gap since the loop above: with
        // strong_count == 1 no other handle can write through, and the
        // is_removable re-check keeps objects written in that gap.
        for key in empty_keys {
            self.caches.remove_if(&key, |_, track| {
                Arc::strong_count(track) == 1 && track.is_removable(ttl)
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::test_support::ns;
    use crate::modules::{
        domain::single_preference::SinglePreference,
        test_support::relay_harness::fixtures::cached_object::insert_closed_group,
    };
    use std::time::Duration;

    #[test]
    fn an_ended_session_leaves_no_single_preference_behind() {
        // Arrange
        let store = TrackCacheStore::new();
        let cache = store.get_or_create(&TrackKey::new(ns("ns"), "track"));
        cache.fix_single_preference(2, SinglePreference::Datagrams);
        cache.fix_single_preference(3, SinglePreference::Datagrams);

        // Act
        store.forget_downstream_session(2);

        // Assert: session 2's preference is gone; session 3 keeps its own
        assert_eq!(
            cache.fix_single_preference(2, SinglePreference::Subgroups),
            SinglePreference::Subgroups
        );
        assert_eq!(
            cache.fix_single_preference(3, SinglePreference::Subgroups),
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
}

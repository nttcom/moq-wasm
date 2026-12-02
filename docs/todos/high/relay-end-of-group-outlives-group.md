# [S] Drop a persisted track's End of Group object when its group leaves the cache

Next: in `TrackCache::evict` (`services/relay/src/modules/data_plane/cache/track_cache.rs:471`), decide what removes the object that branch keeps: nothing visits it again until the publisher leaves.

## Goal

The object count of a persisted track stops growing once its groups pass `RETENTION_LIMIT`; today it grows by one End of Group object per group for as long as the publisher stays connected.
The relay stores an End of Group status object (Object Status 0x3, no payload) for a subgroup stream that ends its group (`ingress/stream_reader.rs:142`).
`DiskSink::write` skips an empty payload (`cache/disk_cache.rs:84`), so the object has no `stored`, and without MAX_CACHE_DURATION no `expiry()`: it is in neither the expiry queue nor a segment, and the TTL pass has already taken it from the arrival queue.

## Plan

Keeping it past the memory TTL is intended: a FETCH of a group read back from disk still ends with it (`tests/disk_cache.rs:99`).
Found by reading, not measured. Add the test first: a persisted group with an End of Group, advanced past `RETENTION_LIMIT`, leaves the cache empty.
Open: also drop it when the byte cap deletes the group's segment.

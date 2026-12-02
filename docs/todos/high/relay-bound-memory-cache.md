# [M] Bound relay in-memory cache retention and byte usage

Next: decide the eviction rule for memory-only `expires_at.is_some()` objects in `TrackCache::evict` (`services/relay/src/modules/data_plane/cache/track_cache.rs:474`).

## Goal

A publisher setting a long `MAX_CACHE_DURATION` cannot exhaust relay RAM when no disk cache holds the payload.
Today `evict` (`track_cache.rs:474`) skips memory-TTL removal whenever `expires_at.is_some()`, retaining up to `RETENTION_LIMIT` (3600 s, `services/relay/src/modules/data_plane/cache/cached_object.rs:11,30`) in RAM with no memory byte cap (`RELAY_DISK_CACHE_BYTES` at `services/relay/src/config.rs:174` bounds disk only, and non-client ingest sets `persist = false` at `services/relay/src/modules/control_plane/sequences.rs:263`).
One 5 Mbps track with `MAX_CACHE_DURATION=3600000` holds ~2.25 GB/h in RAM.

## Plan

Open decision: how to bound memory-only cached payloads when `MAX_CACHE_DURATION` exceeds `RELAY_CACHE_TTL_SECS`.
Options: (1) cap memory-only objects at the relay memory TTL (`MAX_CACHE_DURATION` is a maximum per draft-14 §9.2.1.3 and §8.1), (2) enforce a store-wide memory byte cap in `TrackCacheStore` (`services/relay/src/modules/data_plane/cache/store.rs:13`) with oldest-first eviction, or (3) both.

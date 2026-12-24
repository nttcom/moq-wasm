# [S] Send the live datagram, not the fetched copy that came before it

Next: in `TrackCache::insert_copy` (`services/relay/src/modules/data_plane/cache/track_cache.rs:351`), let the first live datagram also supply its status, payload, `received_at`, `expires_at` and `persisted`.

## Goal

A fetched copy past its MAX_CACHE_DURATION but not evicted yet makes egress skip the live datagram, and one with another status (Does Not Exist, or any on draft-18) is sent in its place. Both drafts; the skip was reproduced in review, the status found by reading.

## Plan

Replacing the cached object also needs its payload bytes and `eviction_queues` entries replaced.

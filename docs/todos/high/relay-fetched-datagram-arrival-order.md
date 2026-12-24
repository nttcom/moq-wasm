# [S] Keep fetched datagrams out of the live arrival order

Next: in `TrackCache::insert_with_knowledge` (`services/relay/src/modules/data_plane/cache/track_cache.rs:371`), allocate a datagram arrival number only for a live copy, also when a fetched copy is already cached.

## Goal

Each live subscriber gets each datagram once, as `docs/architecture/relay/architecture.md` ("`GroupSender`") says. On draft-18 a fetched datagram also takes an arrival number, so a refetched object that the relay had evicted is sent again to live subscribers of its open group (reproduced with an in-process relay).
A fetched copy that arrives before the live one keeps the live one from being sent (reproduced on the cache).

## Plan

Test both orders on the cache, and the refetch through egress.

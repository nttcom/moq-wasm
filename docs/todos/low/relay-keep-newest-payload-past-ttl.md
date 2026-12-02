# [S] Keep a live track's newest payload object past the cache TTL, not only its End of Group status

Next: in `TrackCache::evict` (`services/relay/src/modules/data_plane/cache/track_cache.rs:422`), keep the newest object with a payload as well as `largest_location()`.

## Goal

A viewer joining a live track after `RELAY_CACHE_TTL_SECS` gets the newest object from the relay's cache, without a FETCH to the publisher.
Today a group written by `write_group` ends with an empty End of Group status object, so only that status survives the TTL; on 2026-12-02 a viewer joining 20 s after the catalog was written (TTL 5 s, catalog resend off) got it only after the relay forwarded the joining FETCH (`Cached track cannot serve full fetch range locally`).

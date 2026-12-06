# [S] Keep a live track's newest payload object when the retention limit or byte cap removes it

Next: in `TrackCache::evict`, skip `newest_of_live_track` in the `take_expired` loop (`services/relay/src/modules/data_plane/cache/track_cache.rs:445`) as the arrival loop and the emptied-group sweep already do.

## Goal

A live persisted track whose newest group stays open past `RETENTION_LIMIT` (or whose newest segment the byte cap deletes) keeps `largest_location()`, so TRACK_STATUS and SUBSCRIBE_OK still report it.
Today `take_expired` removes that object, so `largest_location()` moves back or becomes `None`. Found by reading on 2026-12-07; not reproduced.

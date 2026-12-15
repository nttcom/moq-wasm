# [M] Reset a Subgroup stream whose objects were evicted before they were sent

Next: write a failing test that evicts a Subgroup while its send task is behind; `next_subgroup_object_or_wait` (`services/relay/src/modules/data_plane/cache/track_cache/open_subgroup.rs:364`) then returns `Finished`.

## Goal

A subscriber that misses evicted objects gets a RESET_STREAM, never a FIN (draft-14 §10.4.3, "it MUST use a RESET_STREAM or RESET_STREAM_AT").
Found by reading the code, not reproduced. It needs a subscriber stalled past the cache TTL, or behind under the memory cap.

## Plan

FETCH already detects this with `eviction_generation` in `track_cache.rs`.
Open: how the ledger remembers up to which Object ID each Subgroup was evicted, and which reset code to send.

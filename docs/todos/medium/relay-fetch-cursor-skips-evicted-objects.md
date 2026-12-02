# [S] Check whether a FETCH served from the cache skips objects evicted mid-serve and still ends with FIN

Next: read `FetchCursor` (`services/relay/src/modules/data_plane/cache/track_cache/fetch_cursor.rs`) for what happens when the TTL evicts an object of the range after the cursor started.

## Goal

A FETCH whose range loses objects to eviction while the relay serves it ends with a reset, not a FIN, so the subscriber does not take a range with holes as complete.
Suspected from reading the code on 2026-12-02 while typing `client::Fetch::next` errors; not reproduced.

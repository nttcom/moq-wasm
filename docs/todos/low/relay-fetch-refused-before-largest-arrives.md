# [S] Wait for a reported Largest Object that is still on its way

Next: in `serves_after_in_flight_wait` (`services/relay/src/modules/data_plane/cache/track_cache.rs:902`), let the wait reach the reported Largest Object when it can still arrive live.

## Goal

A FETCH through the reported Largest Object is served when the object arrives. Today, with no publisher giving the range, it is refused while that object is past the last one held.
`docs/architecture/relay/architecture.md` lists this limit; found by reading.

## Plan

Open: which reported positions can still arrive; what was published before the subscription or during a pause never does.

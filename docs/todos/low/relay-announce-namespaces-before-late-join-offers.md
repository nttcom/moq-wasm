# [S] Announce a namespace to a late subscriber before offering its tracks

Next: add a test with two published namespaces next to `a_track_is_offered_after_the_namespace_announced_before_it` (`services/relay/src/modules/control_plane/session_workers.rs`), where the subscriber joins last.

## Goal

A draft-14 client that subscribes to `room` after `room/a` and `room/b` gets each PUBLISH_NAMESPACE before the PUBLISH of its tracks.
Today `forward_matching_publications` (`sequences/subscribe_namespace.rs:295`) starts every offer first, then queues one announcement at a time. A PUBLISH can overtake the announcement, and the SUBSCRIBE the client then sends is refused.

## Plan

Queue every announcement first, start the offers, then wait for the announcements. Starting the offers last would let a draining relay release a track that is about to be offered.

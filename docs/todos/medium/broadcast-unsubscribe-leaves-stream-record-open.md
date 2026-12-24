# [S] Finish the stream record of the broadcast an UNSUBSCRIBE releases

Next: decide whether `moqt` may add `OriginalPublisher::subscribed_track(&UnsubscribeHandler) -> Option<TrackKey>` (reads without releasing), then pass other namespaces on at `crates/broadcast/src/relay_connection.rs:669`.

## Goal

With several `Broadcast`s on one session, `streams()` of the broadcast whose subscription ended closes its record. Today the first handler releases every subscription (`original_publisher.rs:1011`), so that record stays open until the track's next group.

## Plan

Needs a new public API in a lower layer. The default keeps `release` unchanged; only `broadcast` would call the lookup.

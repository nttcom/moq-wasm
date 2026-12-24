# [S] Decide whether one client's MALFORMED_TRACK refusal ends a shared track

Next: decide, then change or document `services/relay/src/modules/control_plane/sequences/subscribe/pending_producer_task.rs:127`.

## Goal

A publisher that is not a relay, answering with REQUEST_ERROR or a reset of `MALFORMED_TRACK`, latches the track malformed for the cache TTL and gets healthy co-publishers unsubscribed.

## Plan

Open: trust it, or only fail that publisher. A client can already latch a shared track with conflicting objects, which draft-18 §2.4.2 asks the relay to treat as malformed.

# [S] Serve the subscribers of a SUBSCRIBE refused as a duplicate by the PUBLISH that follows

Next: write a scripted test in `services/relay/src/modules/control_plane/tests/message_sequences.rs` where the publisher answers the relay's SUBSCRIBE with `Rejected { code: DuplicateSubscription }` and only then PUBLISHes the track.

## Goal

On draft-18 the publisher refuses the relay's SUBSCRIBE with DUPLICATE_SUBSCRIPTION while its own PUBLISH of the track is pending (§5.1), and the SUBSCRIBE_ERROR can reach the relay before that PUBLISH, which travels on another stream.
The relay then forwards the error to the waiting subscribers (`pending_producer_task.rs:246`), although the PUBLISH serves the track a moment later. `gives_way_to_publish` (`pending_producer_task.rs:342`) handles only moqt's local `Withdrawn` and `DuplicateSubscription`.

## Plan

Open: the wait for that PUBLISH needs a bound, since the error code alone does not say whether a PUBLISH follows (another implementation may refuse a SUBSCRIBE it already holds the same way).

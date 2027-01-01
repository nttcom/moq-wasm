# [M] Answer a PUBLISH without waiting for a remote relay to be dialled

Next: choose how a publication ends without holding up the session worker (`services/relay/src/modules/control_plane/session_workers/session_worker.rs:359`), then move the dial off that worker and after `handler.ok` (`services/relay/src/modules/control_plane/sequences/publish.rs:94`).

## Goal

`Publish::handle` dials every remote subscriber relay before it sends PUBLISH_OK, and the session worker handles one PUBLISH at a time. With one unreachable relay, three PUBLISHes of a session were answered after 3, 6, and 9 s (measured).

## Plan

- Record the largest location before PUBLISH_OK and start the remote offer there, or the remote relay misses the first groups (reproduced with two relays).
- Dialling after PUBLISH_OK was tried and dropped: the end of a publication waits for the offer on the session worker, so against a relay that never answers the waits add up, 3 s per ended publication.
- Open: end publications off the session worker, or remember per relay that its last offer timed out. Test three short tracks back to back, and update `relay_handover.qnt` and `track_route.qnt`.

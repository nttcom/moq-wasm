# [M] Answer a PUBLISH without waiting for a remote relay to be dialled

Next: in `services/relay/src/modules/control_plane/sequences/publish.rs:95`, record the track's largest location before `handler.ok`, then pass it to `DownstreamPublishTask` as the start of the remote offer.

## Goal

`Publish::handle` dials every remote subscriber relay before it sends PUBLISH_OK, and the session worker handles one PUBLISH at a time. With one unreachable relay, three PUBLISHes of a session were answered after 3, 6, and 9 s (measured).

## Plan

- Sending PUBLISH_OK first is not enough: the publisher starts sending, and the remote offer starts after the largest location, so the remote relay misses the first groups (reproduced with two relays).
- The dial must also leave the session worker, or the second PUBLISH still waits for the first one's dial.
- Update `relay_handover.qnt` and `track_route.qnt`, which describe the PUBLISH order.

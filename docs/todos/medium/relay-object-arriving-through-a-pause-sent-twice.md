# [S] Send an object only once when a pause and a resume pass while it arrives

Next: add a `RelayHarness` test: object 0 is arriving, one update pauses and moves the start back, another resumes, then the object completes. The cause is in `send_stream` (`services/relay/src/modules/data_plane/egress/group_sender.rs`).

## Goal

The object completes on its first stream, that stream is reset, and the object goes out again whole on a new one (reproduced 2027-01-01).
The object write does not watch the control, so the task learns of both updates only after it.

## What was tried

Skipping the IDs the task had written whole (2027-01-01, dropped). Written is not received: a QUIC reset right after the write drops undelivered data,
so the subscriber lost an object, or got a FIN over one. A duplicate costs little: a draft-18 receiver can discard it by Group and Object ID.

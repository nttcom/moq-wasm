# [S] Stop waiting for a stream once the subscription is paused

Next: end the wait in `open_stream` when `interruption` would hold the group (`services/relay/src/modules/data_plane/egress/group_sender.rs`).

## Goal

An open that waits for stream credit gives up when its subscription goes to Forward State `0`, its group leaves the range, or its End Group passes.
Today it keeps its place in the queue, can reset a lower-priority stream (reproduced 2026-12-28), and resets its own stream with `CANCELLED` as soon as it opens.

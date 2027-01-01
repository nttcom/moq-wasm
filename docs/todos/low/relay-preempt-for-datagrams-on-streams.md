# [S] Let an open for a converted datagram preempt a lower-priority stream

Next: open through `open_stream` in `send_datagrams_on_streams` (`services/relay/src/modules/data_plane/egress/group_sender.rs`), which now asks the factory directly.

## Goal

A datagram sent on a stream at 64 that lacks stream credit resets a stream at 200, as a subgroup's open does.
Today nothing is reset (reproduced 2026-12-28). That open also has no credit timeout and does not end when the subscription pauses (found by reading).

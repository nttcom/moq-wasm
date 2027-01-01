# [S] Let an open for a converted datagram preempt a lower-priority stream

Next: open through `open_stream` in `send_datagrams_on_streams` (`services/relay/src/modules/data_plane/egress/group_sender.rs`), which now asks the factory directly.

## Goal

A datagram sent on a stream at 64 that lacks stream credit resets a stream at 200, as a subgroup's open does.
Today nothing is reset (reproduced 2026-12-28). That open also has no credit timeout and does not end when the subscription pauses (found by reading).

## Tried

Preempting from the datagram's open alone (2027-01-01): that open has no delivery deadline and does not watch its datagram, so one past its DELIVERY TIMEOUT, or evicted while it waited, reset a live video stream of another subscription.
Bound the open by the deadline and end it once the datagram left the cache before it may preempt.

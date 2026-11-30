# [L] Make a raised Subscriber Priority reach a stream whose data is already queued in quinn

Next: decide between a quinn change and relay-side scheduling, starting from quinn-rs/quinn#3003 and `GroupSender::reprioritize` (`services/relay/src/modules/data_plane/egress/group_sender.rs`).

## Goal

Raising the Subscriber Priority of a starved subscription moves its open streams ahead of the lower-ranked ones at once.
Today quinn-proto 0.11.19 `set_priority` only stores the value: a stream with unsent data keeps its old place in the send queue until it is picked once, which a starved stream never is.

## Plan

Measured (quinn over a 4 Mbps, 20 ms throttled loopback, 100 KB writes): with the higher stream at or above the link rate, the raised stream got 0 bytes for 5 s, also when `set_priority` ran at once beside the pending write; at 75 % the raise waited one write (1.0 s) behind the send lock, then applied.
So the send lock of `moqt::StreamSender` costs at most one object's send time; setting the priority without it fixes nothing while quinn keeps the queue entry.
Options: quinn moves the queue entry (patch in #3003; the maintainers prefer the application holding the data and writing about a congestion window at a time), or the relay writes only as much as the link drains and picks the stream itself; smaller client stream receive windows only shrink what is queued.

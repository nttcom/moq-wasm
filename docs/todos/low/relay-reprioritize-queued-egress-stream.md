# [M] Make a raised Subscriber Priority overtake data queued in quinn once quinn supports it

Next: frozen until quinn moves a stream's send-queue entry on `set_priority` (quinn-rs/quinn#3003); when a release does, upgrade quinn-proto and rerun the throttled loopback test below.

## Goal

Over QUIC and WebTransport, raising the Subscriber Priority of a starved subscription moves its open streams ahead of lower-ranked ones within about one RTT; QMux already picks the highest current priority per frame (`qmux_send_task.rs:467`).
Today quinn's `set_priority` only stores the value, so a stream with unsent data keeps its queue place until picked once: on a 4 Mbps, 20 ms throttled loopback a raised stream got 0 bytes for 5 s.
No upgrade fixes it (checked 2026-12-02): quinn-proto 0.11.19 is the newest release and `main` (46867b3) still only stores the value; quinn-rs/quinn#3003 is open with no PR, and the maintainers prefer the application holding the data.

## Plan

Decided 2026-12-02: wait for quinn instead of working around it in `moqt`. Not pursued, kept for reference: a `StreamWriteQueue` modeled on `StreamOpenQueue` lets one write per connection run at a time, highest current rank first (`set_priority` re-ranks a waiting writer without the send lock); `send` writes chunks of a few packets; each quinn connection keeps `set_send_window` near 2 × `stats().path.cwnd`, so quinn holds about one window and the rest stays in the relay cache.
The window cap alone does not fix it: quinn wakes every blocked writer and the first poll takes the freed space, so a still-higher stream refills it and the raised stream's old entry is never picked; the queue hands freed space out by rank.
About 400 lines, nearly all in `moqt` (queue with proptest, `stream_sender.rs`, `connection.rs`, `quic_connection.rs`, `wt_session.rs`); egress keeps `GroupSender::reprioritize` and only gains a `data_plane/tests` case; open: throughput cost of the capped window, measured on moq-test.

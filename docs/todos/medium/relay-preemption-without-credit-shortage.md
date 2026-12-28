# [S] Reset a stream only when an open really lacks stream credit

Next: tell an open that waits behind another open from one that waits for credit (`RankedOpen::poll`, `crates/moqt/src/modules/moqt/data_plane/stream/stream_open_queue.rs`).

## Goal

An open resets a lower-priority stream only while the peer grants no credit. Today it does on its first pending poll (`services/relay/src/modules/data_plane/egress/group_sender.rs`, `open_stream`), which also happens while another open of the session is at the head of the queue.
With free credit, 11,846 of 160,000 first polls were pending when 8 opens started at once, 559 of 80,000 with 4 (queue alone, measured 2026-12-28).
A viewer's video can then stop for up to 2 s: the publisher holds the viewer's NEW_GROUP_REQUEST until the cut group is `MIN_GROUP_DURATION` old. This likely failed `media_e2e` once (run 52257398569, attempt 1): a video group about 0.1 s old was reset with DELIVERY_TIMEOUT after an unmute, then no video for 1.6 s; the relay's debug log was off, so the preemption itself was not seen.

## Plan

Open: how the queue tells the relay, such as a second future that resolves once the connection has no credit.

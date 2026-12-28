# [S] Reset a stream only when an open really lacks stream credit

Next: tell an open that waits behind another open from one that waits for credit (`RankedOpen::poll`, `crates/moqt/src/modules/moqt/data_plane/stream/stream_open_queue.rs`).

## Goal

An open resets a lower-priority stream only while the peer grants no credit. Today it does on its first pending poll (`services/relay/src/modules/data_plane/egress/group_sender.rs`, `open_stream`), which also happens while another open of the session is at the head of the queue.
With free credit, 11,846 of 160,000 first polls were pending when 8 opens started at once, 559 of 80,000 with 4 (queue alone, measured 2026-12-28).

## Plan

Open: how the queue tells the relay, such as a second future that resolves once the connection has no credit.

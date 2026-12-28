# [M] Free stream credit for a waiting open when the subscriber runs quinn

Next: decide between the options in the plan; the open that preempts is `services/relay/src/modules/data_plane/egress/group_sender.rs` (`open_stream`).

## Goal

A higher-priority open that resets one stream gets that stream's credit from a quinn subscriber (native, Python, and Rust SDKs) too.
Today quinn sends `MAX_STREAMS` only after more than 1/8 of its limit closed (`queue_max_stream_id` in quinn-proto 0.11.19): with our limit of 1000, an open over loopback QUIC and WebTransport went on only after 126 idle streams were reset (measured 2026-12-28).

## Plan

Open: ask quinn for a lower threshold, or let the relay keep some credit back for higher priorities instead of resetting one stream per open.
Not checked: when browsers return the credit.

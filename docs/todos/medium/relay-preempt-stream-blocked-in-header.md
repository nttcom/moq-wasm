# [S] Let a stream blocked in its subgroup header write be preempted

Next: list the stream in `PreemptibleStreams` before `open_stream` writes the header (`services/relay/src/modules/data_plane/egress/group_sender.rs`).

## Goal

A stream at 200 whose header write is blocked is reset by an open at 64 that lacks stream credit.
Today it is listed only once the header is written, so nothing is reset (reproduced 2026-12-28).
A pause does not end the blocked write either (reproduced 2026-12-31). `StreamSender::send_object` takes the header sender before it writes, so a cancelled write leaves nothing to reset.

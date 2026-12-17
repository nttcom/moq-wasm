# [S] Route direct `open_uni` callers through `StreamOpenQueue`

Next: open the FETCH response stream (`crates/moqt/src/modules/moqt/domains/publisher.rs:320`) and the draft-18 control stream (`crates/moqt/src/modules/moqt/version/draft18/setup.rs:50` and `:96`) with `Connection::open_uni` instead of `TransportConnection::open_uni`.

## Goal

Every unidirectional stream on a connection takes its stream credit in `StreamOpenQueue` priority order. Today those callers bypass the queue and can take credit ahead of higher-ranked waiting streams.

## Plan

Make the draft-18 control stream outrank media streams (or open it before data waiters exist); give FETCH responses a rank consistent with `StreamPriority`. If any direct open remains, note it in the `stream_open_queue.qnt` header.

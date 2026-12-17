# [S] Route FETCH response streams through `StreamOpenQueue`

Next: open the FETCH response stream (`crates/moqt/src/modules/moqt/domains/publisher.rs:320`) with `Connection::open_uni` instead of `TransportConnection::open_uni`.

## Goal

Every unidirectional data stream on a connection takes its stream credit in `StreamOpenQueue` priority order. Today FETCH responses bypass the queue and can take credit ahead of higher-ranked waiting streams.

## Plan

Give FETCH responses a rank consistent with `StreamPriority` and open them through the queue.

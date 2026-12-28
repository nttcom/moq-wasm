# [S] Set the duplicate-check limit directly, not from the stream limit

Next: decide with the user whether `max_ledger_objects` (`crates/moqt/src/modules/transport.rs:48`) becomes a public field of `ServerConfig` and `ClientConfig`.

## Goal

Raising `max_concurrent_bidi_streams` from 1,000 to 1,001 no longer lets one connection's duplicate checkers record 8,000,000 objects (about 520 MB) instead of 1,000,000 (about 65 MB).

## Plan

The relay keeps 8,000,000 on both ends of inter-relay connections: the inner port and `InterRelayConnectionManager`.
A new `ServerConfig` field breaks every struct literal of it; `ClientConfig` has `Default`.

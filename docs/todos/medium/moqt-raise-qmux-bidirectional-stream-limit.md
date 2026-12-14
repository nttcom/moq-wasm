# [XS] Raise QMux's concurrent bidirectional stream limit to match QUIC for draft-18

Next: raise `MAX_BIDIRECTIONAL_STREAMS` in `crates/moqt/src/modules/transport/qmux/qmux_connection.rs:37` from `100` to `1000` (matching `MAX_CONCURRENT_BIDI_STREAMS` at `crates/moqt/src/modules/transport/server_transport_config.rs:16`), update its stale draft-14 comment, and add a concurrency test.

## Goal

A draft-18 session over WebSocket (QMux) allows up to 1000 concurrent in-flight requests, matching QUIC and WebTransport (`server_transport_config.rs:23`, `client_crypto.rs:73`).
Today QMux still advertises `initial_max_streams_bidi = 100`, so the 101st concurrent draft-18 request over WebSocket blocks in `allocate_stream_id` waiting for `MAX_STREAMS`.

## Plan

`server_transport_config.rs` is `#[cfg(not(target_arch = "wasm32"))]` (`crates/moqt/src/modules/transport.rs:18`) while `qmux` also compiles on `wasm32`, so move the shared constant to a target-independent transport module if sharing it directly.

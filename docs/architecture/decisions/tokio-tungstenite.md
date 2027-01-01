# `tokio-tungstenite` for WebSocket Connections

**Status:** Accepted (2026-10-06)

## What

`tokio-tungstenite` is the WebSocket implementation of the workspace. `moqt` runs QMux over WebSocket on it, and `live-translate` connects to the Gemini Live API with it. TLS always comes from `rustls` with the `aws-lc-rs` provider ([aws-lc-rs.md](aws-lc-rs.md)).

## Context

- QMux over WebSocket (`draft-lcurley-qmux-websocket-00`) is the fallback for clients that cannot use QUIC. The relay accepts TLS WebSocket upgrades on TCP, negotiates the QMux subprotocol through `Sec-WebSocket-Protocol`, and exchanges binary, Ping, Pong, and Close frames. The native client needs the counterpart for `wss://` URLs and tests. `moqt` already handles TLS through `rustls` and `tokio-rustls`, so the WebSocket crate only needs to run over an `AsyncRead + AsyncWrite` stream.
- Gemini Live Translate (`gemini-4-live-translate`) is available only over the bidirectional JSON-over-WebSocket Live API (`setup`, `realtimeInput` with 16 kHz PCM, and `serverContent` with 24 kHz translated PCM). `reqwest` does request and response HTTP only, and Google has no official Rust SDK.

## Alternatives

- **`async-tungstenite`:** Viable, but `tokio-tungstenite` is the standard Tokio binding and needs no extra executor glue.
- **`fastwebsockets`:** Lower framing overhead, but its handshake helpers assume `hyper`, and the crate is less widely adopted.
- **`hyper` with `hyper-tungstenite`** (`moqt`): `hyper` was in the dependency tree only as a client, through `reqwest`. Serving upgrades adds the `hyper` server, `hyper-util`, and a second framing crate, although the relay serves no other HTTP.
- **A hand-written RFC 6455** (`moqt`): Masking, fragmentation, control frames, and client and server handshakes match the crate's scope, without its use in production.
- **Blocking `tungstenite` on a dedicated thread per language** (`live-translate`): Duplicates thread and channel plumbing inside a Tokio service.
- **A separate Python or Node process with an official SDK and an IPC audio bridge** (`live-translate`): Adds a second language runtime and an extra inter-process audio hop only to forward PCM.

## Decision

Use `tokio-tungstenite`, with only the features that each package needs.

## Usage

- **`live-translate`**: Features `connect` and `rustls-tls-native-roots`. Its `rustls` configuration names the `aws-lc-rs` provider explicitly, so the process uses one TLS provider regardless of connection order.
- **`moqt`**: Native only, feature `handshake`. `connect` and the TLS features stay off, because `moqt` opens TCP and wraps TLS itself through `tokio-rustls` ([tokio-rustls.md](tokio-rustls.md)). The WebSocket message size limit is above `max_record_size`, so an oversized record triggers the QMux `FRAME_ENCODING_ERROR` instead of a socket error.

## Consequences

- The Live API client in `live-translate` is about 100 lines of typed `serde` messages in the same process and Tokio runtime as MoQT, with no native TLS library and no second language runtime in the container.
- `live-translate` maintains session resumption, `goAway` handling, and reconnects in-house, because no official SDK does it.

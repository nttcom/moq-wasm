# [S] Keep the close code of a WebTransport session closed from a runtime that ends at once

Next: make `close` spawn on the runtime the connection was made on, also when the caller is in another one (`crates/moqt/src/modules/transport/webtransport/wt_connection.rs:88`).

## Goal

The peer gets the close code whatever runtime the caller of `close_with_error` is in. `web-transport-quinn` sends it from a task spawned on the caller's runtime, which is cancelled if that runtime is dropped right after.
Found by reading.

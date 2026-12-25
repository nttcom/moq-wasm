# [S] Wait after a failed accept and drain requests in live-translate

Next: add a short wait after the failed accept in `examples/rust/live-translate/src/session_server.rs:40`.

## Goal

With no file descriptor left, the accept loop no longer spins on a whole core, and on `SIGTERM` a request in progress gets its response.

## Plan

`http-server` has both fixes (`accept_next`, `HttpServer::drain`), but live-translate uses only the public SDK, not workspace-internal crates, so it needs its own small version.

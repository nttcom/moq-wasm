# [S] Stop the Rust SDK test relay from probing a port before binding

Next: in `sdk/rust/src/test_support.rs:302`, pass port 0 to `spawn_client_transport` and read the bound port back instead of calling `free_udp_port()`.

## Goal

`a_viewer_joining_an_on_demand_video_mid_group_gets_a_keyframe_at_once` panicked at `sdk/rust/src/test_support.rs:322` on the 2026-12-21 CI run (job 156715099983): `failed to bind TCP port 59876 for WebSocket: Address already in use (os error 98)`.

`LocalRelay::spawn` picks the port with `free_udp_port()` (`test_support.rs:341`), which binds `127.0.0.1:0` and drops the socket; `spawn_client_transport::<NATIVE>(port)` later binds UDP and TCP on that fixed port, so a parallel test can take it between the probe and the bind, and a fixed port is not retried.

## Plan

Pass port 0 and read the port from `Endpoint::local_port()` (`crates/moqt/src/modules/moqt/domains/endpoint.rs:258`); `moqt` already retries the TCP bind on port 0 up to `EPHEMERAL_PORT_ATTEMPTS` (`crates/moqt/src/modules/transport/native/native_connection_creator.rs:111`).

`relay` must expose the bound port: `SessionHandler::local_port` is currently `#[cfg(test)] pub(crate)` (`services/relay/src/relay_server/session_handler.rs:139`), so make it public or return the port from `spawn_client_transport`.

`RelayConfig.public_host` is fixed at construction (`services/relay/src/relay_server/server.rs:92`), so update it after binding or keep it unused in `LocalRelay`; no `moqt` API change is needed.

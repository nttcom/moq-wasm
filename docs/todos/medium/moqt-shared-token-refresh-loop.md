# [M] Share one token refresh loop for sessions that are not a `RelayConnection`

Next: compare `services/ingest-gateway/src/token_renewal.rs` (`SessionTokenRefreshTask::run`) with `crates/broadcast/src/relay_connection/token_refresh_task.rs:23`.

## Goal

One loop polls a renew closure, sends a changed token with `refresh_authorization_token`, and updates the shared `AuthorizationTokenSource` token.
Today `broadcast`, `recorder` (`token_refresh_task.rs`), `ingest-gateway` (`pull`), `sdk/rust` and `sdk/python` each carry their own copy.

## Plan

A home that every caller already depends on is `moqt` (a `Session` + `Arc<Mutex<String>>` task) or `broadcast` (accept a session and shared token in `RelayConnection::with_client_session`).

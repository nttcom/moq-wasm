# [M] Decide in-session token refresh API for the JS SDK

Next: design the JS token-refresh option in `MoqConnectOptions` (`sdk/js/js/src/core/session.ts:72-77`). The wasm crate can call `client::Session::keep_token_fresh` / `refresh_token` (`crates/moqt/src/modules/client/session.rs`), whose `moqt::TokenKeeper` builds for wasm32, as the Rust SDK does (`sdk/rust/src/session.rs`).

## Goal

Long-lived browser sessions renew expiring tokens in-session via `TRACK_STATUS` without dropping the connection at every `exp`.
Today `token_source` (`sdk/js/src/session.rs:789-819`) only calls the `token` function before `CLIENT_SETUP`, so the relay closes the session with `EXPIRED_AUTH_TOKEN` (`services/relay/src/modules/auth/session_expiry_task.rs:25`) and `MigrationTask` reconnects (`crates/moqt/src/modules/moqt/domains/session/migration_task.rs:357`), causing a media gap on each expiry.
Rust (`moqt::TokenKeeper`) and Python (`sdk/python/python/moq_wasm/_token.py:19`) already refresh 5 min before `exp` over `TRACK_STATUS`.
`refresh_token` fails for a session whose token comes from `AuthorizationTokenSource::provider`, which `token_source` builds, so JS refresh also means choosing between that provider and a stored token.

## Plan

Open decision: public JS API shape and wasm task ownership, plus failure behaviour when refresh fails past `exp` (close with a token-expired error vs let the relay close and reconnect).
Options: (1) add a `refreshToken?: (current: string) => Promise<string>` option mirroring Rust/Python and run `client::Session::keep_token_fresh` in wasm, (2) reuse the existing `token: () => Promise<string>` provider on a 5-min-before-`exp` timer inside wasm without a new option, or (3) expose `client::Session::refresh_token` as `session.refreshToken(token)` for callers that already run their own timer (like `examples/browser/utils/access.ts:47`).

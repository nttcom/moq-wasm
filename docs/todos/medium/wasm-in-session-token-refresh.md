# [M] Decide in-session token refresh API for the JS SDK

Next: design the JS token-refresh option in `MoqConnectOptions` (`sdk/js/js/src/core/session.ts:72-77`) and compare `token_source` (`sdk/js/src/session.rs:789-819`) with Rust's `TokenRefreshTask` (`sdk/rust/src/session/token_refresh_task.rs:16-55`).

## Goal

Long-lived browser sessions renew expiring tokens in-session via `TRACK_STATUS` without dropping the connection at every `exp`.
Today `token_source` (`sdk/js/src/session.rs:789-819`) only calls the `token` function before `CLIENT_SETUP`, so the relay closes the session with `EXPIRED_AUTH_TOKEN` (`services/relay/src/modules/auth/session_expiry_task.rs:25`) and `MigrationTask` reconnects (`crates/moqt/src/modules/moqt/domains/session/migration_task.rs:357`), causing a media gap on each expiry.
Rust (`sdk/rust/src/token.rs:13`) and Python (`sdk/python/python/moq_wasm/_token.py:19`) already refresh 5 min before `exp` over `TRACK_STATUS`.

## Plan

Open decision: public JS API shape and wasm task ownership, plus failure behaviour when refresh fails past `exp` (close with a token-expired error vs let the relay close and reconnect).
Options: (1) add a `refreshToken?: (current: string) => Promise<string>` option mirroring Rust/Python and run a wasm task calling `refresh_authorization_token`, (2) reuse the existing `token: () => Promise<string>` provider on a 5-min-before-`exp` timer inside wasm without a new option, or (3) expose an explicit `session.refreshToken(token)` method for callers that already run their own timer (like `examples/browser/utils/access.ts:47`).

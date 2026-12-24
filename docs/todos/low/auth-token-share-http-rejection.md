# [XS] Share the HTTP rejection of a VTS authorization between services

Next: approve the `auth_token` API below, then replace the copies at `services/bot-dispatcher/src/launch_auth.rs:12` and `services/sip-gateway/src/call_auth.rs:13`.

## Goal

`Rejection { status, error }`, `rejected()`, and the mapping from `AuthorizeError` exist once, not in both services.

## Plan

Proposed, needs approval as a lower-layer API: `pub struct auth_token::Rejection { pub status: StatusCode, pub error: &'static str }`
with `From<AuthorizeError>` built on `AuthorizeError::http_error` (`crates/auth-token/src/vts_client.rs:36`), so callers use `?`; `rejected()` becomes a struct literal.

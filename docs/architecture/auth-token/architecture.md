# `auth-token` Architecture

## Status
Living document. Update alongside any change to design intent, module boundaries, runtime flow, or invariants.

## Scope
`auth-token` defines the workspace's client JWT payload, HS256 signing/verification, post-VTS claim checks, a VTS verification client, digest-checked random keys, a signing CLI, and an optional `moqt::TokenClaimsReader` factory.

```mermaid
flowchart LR
    CLI["auth-token CLI / console"] -->|sign_token| JWT["HS256 JWT"]
    JWT -->|POST /verify| VTS["services/vts"]
    VTS -->|"SignedToken"| Caller["relay / recorder / bot-dispatcher / sip-gateway / observability"]
    Caller -->|"SignedToken::check(ClaimPolicy)"| AuthZ["Authorized request"]
```

## Modules

| Module | Key types / items | Responsibility |
| --- | --- | --- |
| `lib.rs` | `Claims`, `Claims::issued`, `unix_now`, `unix_now_ms`, `limited_app`, `AppLimit`, `app_of`, `TEMPORARY_APP_ID_PREFIX`, `ANONYMOUS_APP_ID` | Claim schema, lifetime helper (`iat`/`exp` in Unix seconds), the app a per-app limit counts an `appId` as, a limit on how many run in total and per app, the app of a namespace path, temporary app `appId` prefix (see [`vts/architecture.md`](../vts/architecture.md)), and anonymous session `appId`. |
| `temporary_app.rs` | `temporary_app_id`, `TemporaryAppTokenError` | Reads `appId` from an unexpired temporary app token without verifying its signature (`temporary-apps` verifies first; `live-translate` leaves verification to the relay). |
| `jwt.rs` | `sign_token`, `decode_unverified_payload`, `decode_unverified_claims`, `verify_signature`, `SignatureError` | Compact JWS over `aws-lc-rs` HMAC-SHA256. Header is fixed to `{"alg":"HS256"}`. Signing and verification need the default `hmac` feature; the unverified readers do not, so the SDKs and services read `appId`/`exp` for token refresh (including on `wasm32`) without it. |
| `moqt.rs` | `token_claims_reader` | Optional (`moqt` feature). Builds the `moqt::TokenClaimsReader` that maps unverified `appId` and `exp` claims for `moqt` token refresh; `moqt` does not depend on `auth-token`. |
| `random_key.rs` | `random_hex`, `key_digest`, `key_matches` | Random keys a service gives to one holder and stores only as a SHA-256 digest (`bot-dispatcher` bot keys, `recorder` recording keys), compared in constant time. `random_hex` also makes the services' random IDs (bot IDs, temporary `appId`s, stream key IDs, SIP call IDs). Needs the default `hmac` feature. |
| `signed_token.rs` | `SignedToken`, `ClaimPolicy`, `ClaimError`, `Access` | VTS `/verify` response (`appId`, `isRelay`, `claims`). `check` enforces `ClaimPolicy` (default: 24 h max client TTL, 60 s clock leeway; `SHORT_LIVED`: 5 min, for tokens that ask `bot-dispatcher` or `sip-gateway` to act), `iat`/`exp`, and namespace format; `covers` checks element-by-element namespace coverage; `permits` is `covers` for a non-relay token. |
| `vts_client.rs` | `VtsClient`, `VtsVerifyError`, `AuthorizeError`, `Rejection` | Optional (`vts-client` feature). `verify` calls VTS `POST /verify` with a 3 s timeout and W3C trace context; returns `SignedToken` or `Unauthorized` / `Unavailable`. `authenticate` verifies a bearer token and runs `SignedToken::check`; `authorize` adds `SignedToken::permits` for an `Access` on a namespace prefix, so a service that must look up the namespace first can authenticate before the lookup; `AuthorizeError` separates missing token, VTS rejection, VTS unavailable, invalid claims, and forbidden so HTTP services map each to a status; `Rejection` is that status and `error` code, built from an `AuthorizeError` by `From`. |
| `temporary_apps_client.rs` | `renew_temporary_app_token` | Optional (`temporary-apps-client` feature). Calls `POST /tokens/refresh` on [`temporary-apps`](../temporary-apps/architecture.md) (10 s timeout); `moqt::TokenKeeper` decides when. Used by `recorder` replays and `ingest-gateway` streams that outlive the token they started with. |
| `bin/auth-token/` | `auth-token` CLI (`lifetime.rs`) | Optional (`cli` feature). Signs tokens using `AUTH_TOKEN_SECRET`. Flags: `--app-id`, `--publish`, `--subscribe`, `--bots`, `--calls`, `--ttl` (`15s`/`30m`/`12h`/`365d`), `--relay-id`. |

## Payload Claims

| Claim | Meaning |
| --- | --- |
| `appId` | Registered app whose secret signed the token; also the namespace root. |
| `publish` / `subscribe` | Relative namespace path allowed for publishing/subscribing (`""` = whole app root; absent = denied). |
| `bots` | Relative namespace path for starting/stopping/listing bots ([`bot-dispatcher`](../bot-dispatcher/architecture.md)); `""` = app root; absent on client tokens. |
| `calls` | Relative namespace path for phone calls ([`sip-gateway`](../sip-gateway/architecture.md)); `""` = app root; absent on client tokens. |
| `iat` / `exp` | Unix seconds. Checked by `SignedToken::check` under the caller's `ClaimPolicy`, never by VTS. |
| `relayId` | `RELAY_ID` of a relay peer (recorded as `peer_relay_id` by the accepting relay). Absent on client tokens. |

## Producers and Consumers

- **Signers**: `services/console` (`apps.rs`), `services/temporary-apps` (`issuer.rs`), `services/bot-dispatcher` (`signer.rs`), `services/sip-gateway` (`calls.rs`, `webhook.rs`), and the `auth-token` CLI build `Claims::issued` and sign via `sign_token`.
- **Signature verifier**: `services/vts` (`verify.rs`) calls `decode_unverified_payload` then `verify_signature`.
- **Token consumers**: `services/relay` (`modules/auth/vts_token_verifier.rs`), `services/recorder` (`api_auth.rs`), and `services/observability` (`app_verifier.rs`) call `VtsClient::verify` and run `SignedToken::check` with their own `ClaimPolicy` and authorization rules (`recorder` also checks `covers`); `services/bot-dispatcher` (`launch_auth.rs`, `bots`) and `services/sip-gateway` (`call_auth.rs`, `calls`) call `VtsClient::authorize` and answer an `AuthorizeError` as the `Rejection` it converts into. They hold no secret and never sign or verify locally.
- **Token refresh readers**: `sdk/js`, `sdk/python`, `sdk/rust`, `services/recorder`, `services/ingest-gateway`, `services/relay` tests, and `tests/auth-e2e` call `auth_token::token_claims_reader()` (feature `moqt`) and pass its `moqt::TokenClaimsReader` to `moqt` for token refresh; `auth-token` optionally depends on `moqt`, and `moqt` does not depend on `auth-token`.

## Invariants

**Security**
- **Signature before trust**: `decode_unverified_payload` does not verify the signature; authorization requires `verify_signature` with the app's secret.
- **HS256 only**: Any header `alg` other than `HS256` fails with `InvalidSignature`.
- **Secret isolation**: The crate stores no secrets; callers supply them. The CLI reads `AUTH_TOKEN_SECRET` from the environment only (never CLI args) and does not depend on `app-registry` or storage clients.

**Compatibility & packaging**
- **Feature-gated dependencies**: `clap` is behind `cli`; `moqt` behind `moqt`; `reqwest`, `telemetry-otlp`, and `tracing` behind `vts-client`; `reqwest` alone behind `temporary-apps-client`. Library-only consumers never build unused dependencies.
- **Forward-compatible claims**: Unknown claims are ignored on read and omitted on write, so VTS passes signed payloads through unchanged while readers inspect only known fields.
- **Consistent time/path checks**: Every VTS consumer validates timestamps and namespace paths through `SignedToken::check`.

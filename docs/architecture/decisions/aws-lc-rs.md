# `aws-lc-rs` for TLS and Cryptography

**Status:** Accepted (2026-11-10)

## What

`aws-lc-rs` is the only crypto library in the workspace. Every `rustls` connection (QUIC, WebSocket, and HTTPS) uses it as the crypto provider, and packages call it directly for HMAC, signatures, digests, and random bytes.

- `quinn`, `web-transport-quinn`, and `tokio-rustls` enable their `aws-lc-rs` feature.
- `default_crypto_provider` installs `rustls::crypto::aws_lc_rs` and returns the process default provider, and `rcgen` signs self-signed certificates with it.
- `moqt` adds `rustls` as a direct dependency only to enable `prefer-post-quantum`. `telemetry-otlp` does the same for services that do not link `moqt`.

## Context

Recorded TLS 1.3 handshakes can be decrypted later, once quantum computers break X25519 key exchange. Hybrid `X25519MLKEM768` closes that gap, and browsers and major servers already negotiate it. `ring` does not implement ML-KEM.

Before 2026-11-10 the workspace compiled two crypto libraries: `ring` (QUIC, WebSocket, and tokens) and `aws-lc-rs` (through `reqwest`, `object_store`, and `opentelemetry-otlp`).

A `rustls` server selects the key share in client preference order, so the client must list `X25519MLKEM768` first. The `aws-lc-rs` provider of `rustls` does so only with `prefer-post-quantum`. That feature is a `rustls` default, and it is off because workspace crates disable the `rustls` defaults.

## Alternatives

- **Standardize on `ring` and remove `aws-lc-rs` from HTTP clients:** Saves about 70 s of a 3 min 16 s clean build, because `aws-lc-sys` is on the critical path. Loses post-quantum key exchange everywhere, and `reqwest` panics if a client is built before a provider is installed.
- **Keep both libraries:** Still no post-quantum MoQT, and two crypto libraries to build.
- **`jsonwebtoken`** (`auth-token`, `google-cloud`): Validates `exp` by default, which needs an opt-out because VTS passes time claims through untouched. Adds a new crate family and still needs custom JWKS refresh throttling.
- **`josekit` or `jwt-simple`** (`auth-token`): Oversized new dependencies for a single algorithm.
- **RustCrypto `hmac` and `sha2`** (`auth-token`): The lock holds only the older `sha2` 0.9 and `hmac` 0.10 to 0.12. Adds two crates and a new compile unit.
- **`sha2`, `rand`, or `getrandom`** (`bot-dispatcher`, `console`, `recorder`, `temporary-apps`): Read the OS CSPRNG or hash equally well, but add crates for primitives that `aws-lc-rs` already provides. A second SHA-256 implementation would sit beside the linked one.
- **A UUID crate** (`temporary-apps`): Adds a dependency only to hex-format bytes that the service already formats.
- **Storage ETags** (`recorder`): Provider-dependent, and not guaranteed to match raw content hashes.
- **A hand-written SHA-256** (`recorder`): Adds hand-maintained cryptographic code.
- **Separate JWT verification in `console` and `bot-dispatcher`** (`google-cloud`): Duplicates JWS parsing and JWKS caching. `bot-dispatcher` drifted without request timeouts or refresh throttling.

## Decision

Use `aws-lc-rs` across the workspace with `prefer-post-quantum` enabled. MoQT over QUIC and WebSocket, and `reqwest` HTTPS connections, offer and accept `X25519MLKEM768`, and fall back to `X25519` for peers without it. Accept the `aws-lc-sys` build cost. A test in `crypto_provider.rs` fails if `prefer-post-quantum` is dropped.

A package that needs HMAC, signatures, digests, or random bytes calls `aws-lc-rs` directly instead of adding another crypto crate.

## Usage

- **`moqt`** (2026-11-10): The TLS crypto provider of `quinn`, `web-transport-quinn`, `tokio-rustls` ([tokio-rustls.md](tokio-rustls.md)), and `rcgen`. Native builds only. On `wasm32`, the browser's `WebTransport` does TLS.
- **`auth-token`** (2026-11-10): `jwt.rs` signs and verifies HS256 JWTs with `aws_lc_rs::hmac` (`HMAC_SHA256`, constant-time `verify`), with `base64` for the header and payload ([base64.md](base64.md)). The `auth-token` CLI and `console` sign, and VTS verifies, so signing and verification live beside `Claims` instead of inside VTS. Only HMAC-SHA256 and base64url are needed, because the relay owns all claim policy. The code is about 12 lines, and `relay` gets no new crate because `rustls` and `quinn` already compile `aws-lc-rs`. The default `hmac` feature gates the dependency. The unverified claim readers need no `hmac`, so clients read `appId` and `exp` for token refresh on `wasm32` without `aws-lc-rs` ([auth-token/architecture.md](../auth-token/architecture.md)).
- **`console`** (2026-11-10): `apps.rs` generates the signing secret of an app with `SystemRandom` when the app is registered or rotated.
- **`temporary-apps`** (2026-11-10): `issuer.rs` fills the 16 random bytes of every temporary `appId` with `aws_lc_rs::rand::SystemRandom` in one call. The ID is the namespace root of the app and must be unguessable. Otherwise any client could subscribe under an app without holding its token. This matches the app ID and secret generation in `console`.
- **`bot-dispatcher`** (2026-11-18): `bots.rs` generates bot IDs and per-bot keys (alone or bound to an ID token) with `SystemRandom`, hashes keys with SHA-256, and compares the hashes in constant time. Locally launched bots authenticate with this random key instead of a Google service-account ID token.
- **`google-cloud`** (2026-11-21): `jwt.rs` verifies ES256 IAP assertions (`ECDSA_P256_SHA256_FIXED`) through `google_cloud::IapVerifier` for `console`, and RS256 Google ID tokens (`RSA_PKCS1_2048_8192_SHA256`) from Cloud Run Job metadata servers through `google_cloud::IdTokenVerifier` for `bot-dispatcher`. Both services fetch Google JWKS sets and share one timeout-bounded, refresh-throttled JWKS cache. The unconditional `reqwest` (`rustls`) dependency of `google-cloud` already builds `aws-lc-rs`, so it adds no crypto stack.
- **`recorder`**: `archive_chunks.rs` hashes archive payload and index chunks with `aws_lc_rs::digest` (SHA-256) and records each digest beside its chunk in the archive manifest. The archive reader detects a corrupted chunk before it replays it.

## Consequences

- Building `aws-lc-sys` needs a C compiler, or a cross toolchain for cross builds. The Rust SDK lists it as a platform requirement ([moq-wasm/sdk.md](../moq-wasm/sdk.md)). Linux Python wheels build on the `manylinux_2_28` image, so GCC builds `aws-lc-sys` without zig ([python/sdk.md](../python/sdk.md)).

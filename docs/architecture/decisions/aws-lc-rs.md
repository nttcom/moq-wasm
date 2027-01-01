# `aws-lc-rs` for TLS and Cryptography

**Status:** Accepted (2026-11-10)

## What

`aws-lc-rs` is the only crypto library in the workspace. Every `rustls` connection (QUIC, WebSocket, and HTTPS) uses it as the crypto provider, and packages call it directly for HMAC, signatures, digests, and random bytes.

- `quinn`, `web-transport-quinn`, and `tokio-rustls` enable their `aws-lc-rs` feature.
- `default_crypto_provider` installs `rustls::crypto::aws_lc_rs` and returns the process default provider, and `rcgen` signs self-signed certificates with it.
- `moqt` adds `rustls` as a direct dependency only to enable `prefer-post-quantum`. `telemetry-otlp` does the same for services that do not link `moqt`.

## Context

Recorded TLS 1.3 handshakes can be decrypted later, once quantum computers break X25519 key exchange. Hybrid `X25519MLKEM768` closes that gap, and browsers and major servers already negotiate it. `ring` does not implement ML-KEM.

A `rustls` server selects the key share in client preference order, so the client must list `X25519MLKEM768` first. The `aws-lc-rs` provider of `rustls` does so only with `prefer-post-quantum`. That feature is a `rustls` default, and it is off because workspace crates disable the `rustls` defaults.

## Alternatives

- **Standardize on `ring` and remove `aws-lc-rs` from HTTP clients:** Saves about 70 s of a 3 min 16 s clean build, because `aws-lc-sys` is on the critical path. Loses post-quantum key exchange everywhere, and `reqwest` panics if a client is built before a provider is installed.
- **Keep both libraries:** Still no post-quantum MoQT, and two crypto libraries to build.
- **`jsonwebtoken`** (`auth-token`, `google-cloud`): Validates `exp` by default, which needs an opt-out because VTS passes time claims through untouched. Adds a new crate family and still needs custom JWKS refresh throttling.
- **`josekit` or `jwt-simple`** (`auth-token`): Oversized new dependencies for a single algorithm.
- **RustCrypto `hmac` and `sha2`** (`auth-token`): The lock holds only the older `sha2` 0.9 and `hmac` 0.10 to 0.12. Adds two crates and a new compile unit.
- **`sha2`, `rand`, or `getrandom`** (`bot-dispatcher`, `console`, `recorder`, `temporary-apps`): Read the OS CSPRNG or hash equally well, but add crates for primitives that `aws-lc-rs` already provides. A second SHA-256 implementation would sit beside the linked one.
- **A UUID crate** (`temporary-apps`): Adds a dependency only to hex-format bytes that `auth_token::random_hex` already formats.
- **Storage ETags** (`recorder`): Provider-dependent, and not guaranteed to match raw content hashes.
- **A hand-written SHA-256** (`recorder`): Adds hand-maintained cryptographic code.
- **Separate JWT verification in `console` and `bot-dispatcher`** (`google-cloud`): Duplicates JWS parsing and JWKS caching. `bot-dispatcher` drifted without request timeouts or refresh throttling.

## Decision

Use `aws-lc-rs` across the workspace with `prefer-post-quantum` enabled. MoQT over QUIC and WebSocket, and `reqwest` HTTPS connections, offer and accept `X25519MLKEM768`, and fall back to `X25519` for peers without it. Accept the `aws-lc-sys` build cost. A test in `crypto_provider.rs` fails if `prefer-post-quantum` is dropped.

A package that needs HMAC, signatures, digests, or random bytes calls `aws-lc-rs` directly instead of adding another crypto crate.

## Usage

- **`moqt`**: Native builds only. On `wasm32`, the browser's `WebTransport` does TLS.
- **`auth-token`**: HMAC-SHA256 for HS256 JWTs, behind the default `hmac` feature. The browser and Python SDKs only read `appId` and `exp`, so they turn it off; the browser SDK needs that to build on `wasm32` ([auth-token/architecture.md](../auth-token/architecture.md)). Random temporary `appId`s also come from `aws-lc-rs`: the ID is the namespace root of the app, so a client that guesses it could subscribe without holding the app's token.
- **`google-cloud`**: ES256 (`ECDSA_P256_SHA256_FIXED`) for IAP assertions and RS256 (`RSA_PKCS1_2048_8192_SHA256`) for Google ID tokens.

## Consequences

- Building `aws-lc-sys` needs a C compiler, or a cross toolchain for cross builds. The Rust SDK lists it as a platform requirement ([moq-wasm/sdk.md](../moq-wasm/sdk.md)). Linux Python wheels build on the `manylinux_2_28` image, so GCC builds `aws-lc-sys` without zig ([python/sdk.md](../python/sdk.md)).

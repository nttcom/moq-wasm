# `reqwest` as the HTTP Client

**Status:** Accepted (2026-09-09)

## What

`reqwest` with `default-features = false` and the `rustls` feature is the HTTP client of every workspace package. A package that sends or reads JSON bodies also enables `json`. Shared libraries (`google-cloud`, `job-launcher`) take a caller-owned `reqwest::Client`.

## Context

Services make a few outbound HTTP calls each: JWT verification at VTS, Google Cloud APIs, ClickHouse, and calls between services. Each call needs TLS, connection pooling, timeouts, and URL encoding. The `rustls` feature matches the TLS stack of the relay's QUIC connections ([aws-lc-rs.md](aws-lc-rs.md)).

## Alternatives

- **`hyper` as a client:** Already in the workspace for servers ([hyper.md](hyper.md)), but TLS, connection pooling, timeouts, URL encoding, and basic auth would be hand-written. `hyper` with `hyper-rustls` also needs the legacy client of `hyper-util` and hand-built JSON bodies.
- **`ureq` (blocking):** Needs `spawn_blocking` inside Tokio, also on the relay's async accept path, and adds a new crate.
- **Local `jsonwebtoken` verification** (`auth-token`): Every relay would need the secret of every app, distributed and rotated.
- **`google-cloud-storage`, `google-cloud-run`, and `google-cloud-auth`** (`google-cloud`, `recorder`): Typed requests, auth, and token caching, but large generated clients with their own error and runtime types for a handful of REST calls.
- **`object_store`** (`google-cloud`): One API over Cloud Storage, S3, and local files with conditional puts ([object_store.md](object_store.md)), but no conditional delete.
- **The `clickhouse` crate** (`observability`): Typed RowBinary rows over HTTP with less JSON overhead, but adds a crate and a derive macro. A few hundred rows per second is far from a JSON bottleneck.
- **`gcloud run jobs execute` as a subprocess** (`recorder`): Bundles the Cloud SDK and a shell into the image, and errors must be parsed from CLI output.
- **`telemetry-otlp`** (`moq-wasm`, `moq-cli`): Works only where the OTLP collector is reachable (Docker Compose or inside the VPC), not from a laptop that targets deployed relays.

## Decision

Use `reqwest`. It is already in the workspace lock (`ingest-gateway pull` also uses it), so a package that adopts it adds no crate to the dependency tree.

## Usage

- **`auth-token`** (2026-09-09): Optional, behind the `vts-client` feature, so sign-only and check-only crates link no HTTP client. `VtsClient` (`vts_client.rs`) POSTs client JWTs to VTS and parses the verified claims for `relay`, `bot-dispatcher`, `sip-gateway`, `observability`, and `recorder`. Relays and services hold no app signing secrets, and they verify a client JWT with one VTS call per session. Behind `temporary-apps-client`, `renew_temporary_app_token` (`temporary_apps_client.rs`) POSTs a temporary app token to `temporary-apps` for renewal.
- **`observability`** (2026-10-06): `rustls` only. `src/clickhouse.rs` runs DDL and queries and reads `FORMAT JSONEachRow` results over the ClickHouse HTTP interface, which accepts the same SQL as the native TCP protocol. `observability` writes one snapshot per relay per second to ClickHouse and reads time ranges for charts.
- **`recorder`** (2026-10-19): `bot_job::composite_launcher` passes its client to `JobLauncher::CloudRun` (`job-launcher`), which calls `POST https://run.googleapis.com/v2/<job>:run` with an access token from `MetadataToken` in `google-cloud`. `recorder bot` runs each composite as a separate job, so each composite gets dedicated CPU. Tokens are fetched per launch instead of cached, because launches are rare (one per recording or composite). `bot_dispatcher_client` calls `bot-dispatcher` for bot tokens and heartbeats, and `token_renewal` renews temporary-app replay tokens at `temporary-apps` for `recorder serve`. `reqwest` 0.13 was already in the lock through the `gcp` feature of `object_store`.
- **`google-cloud`** (2026-10-20): `src/cloud_storage.rs` downloads objects with their generation and uploads or deletes objects conditionally with `ifGenerationMatch`. `src/metadata_token.rs` fetches access tokens from the GCE metadata server. `src/jwt.rs` fetches Google's JWKS. In production the app registry is one Cloud Storage JSON object that VTS reads and `console` writes, and `recorder` releases a room lock only if no other request took it in the meantime. These workflows need four Cloud Storage requests and one metadata-server request. The decision started in `app-registry` and moved to `google-cloud` when `recorder` needed the same calls.
- **`console`** (2026-10-20): `main.rs` and `identity.rs` pass the IAP key URL as `reqwest::Url` to `google_cloud::IapVerifier`, which fetches and caches the key set that IAP rotates. `usage.rs` (`ObservabilityClient`) and `recordings.rs` (`RecorderClient`) proxy usage and recording requests to `observability` and `recorder`. Server tests send requests with `reqwest::Client`.
- **`moq-wasm`** (2026-11-02): `telemetry::Reporter` POSTs client logs and spans to the `/api/client-telemetry` endpoint of the observability server every 10 s and on flush; `examples/rust/moq-cli` uses this layer. The OTLP collector listens only inside the VPC, and clients such as `moq-cli` usually run on a developer laptop, so they post to the public HTTP endpoint like browser clients do.
- **`bot-dispatcher`** (2026-11-18): Builds the `reqwest::Client` that it passes to `google_cloud::MetadataToken` and `job-launcher`. VTS calls use `auth_token::VtsClient`, and JWKS fetches use `google_cloud::IdTokenVerifier`.
- **`temporary-apps`** (2026-11-18): Moved from a dev-dependency to a regular dependency. `temporary-apps` is the app server of temporary apps and calls `bot-dispatcher` over HTTPS for them.

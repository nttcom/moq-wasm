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
- **The `clickhouse` crate** (`observability`): Typed RowBinary rows over HTTP with less JSON overhead, but adds a crate and a derive macro. A few hundred rows per second is far from a JSON bottleneck.
- **`gcloud run jobs execute` as a subprocess** (`recorder`): Bundles the Cloud SDK and a shell into the image, and errors must be parsed from CLI output.
- **`telemetry-otlp`** (`moq-wasm`, `moq-cli`): Works only where the OTLP collector is reachable (Docker Compose or inside the VPC), not from a laptop that targets deployed relays.

## Decision

Use `reqwest`.

## Usage

- **`auth-token`**: Optional, behind the `vts-client` and `temporary-apps-client` features, so crates that only sign or check tokens link no HTTP client.
- **`google-cloud`**: The `form` feature, because the Security Token Service takes the token exchange request as `application/x-www-form-urlencoded`.

# `hyper` and `hyper-util` for HTTP Servers

**Status:** Accepted (2026-10-05)

## What

Services serve HTTP/1 with `hyper` 1.x (`http1`, `server`) and a `match` on method and path. Since 2026-11-10 the `http-server` crate owns the accept loop on `hyper-util` (`tokio`) and the `Full<Bytes>` JSON response helpers ([http-body-util.md](http-body-util.md)). Each service passes its handler to `http_server::HttpServer`.

## Context

Each service has a small, flat set of JSON routes with no middleware. VTS has two routes, `console` has a handful behind IAP on Cloud Run, and `bot-dispatcher` has seven plus `/healthz`. Some routes need CORS preflight handling and a 16 KiB body cap. `hyper` was already in the workspace through `reqwest` and `tonic`.

## Alternatives

- **`axum`:** Shorter route syntax, but pulls in `axum`, `axum-core`, `tower`, `tower-layer`, `tower-service`, and `matchit` for routes that need no router and no middleware.
- **`actix-web`, `warp`, or `rocket`:** Full frameworks with custom runtimes or filter DSLs, which is excessive for a few endpoints.
- **Hand-written HTTP/1 on `tokio::net::TcpStream`:** Reimplements request parsing, keep-alive, and framing.
- **A copy of the accept loop in each service** (`http-server`): Every change to the accept loop or its logging must be repeated six times.
- **Query the ClickHouse HTTP interface from the browser** (`observability`): Exposes SQL and ClickHouse credentials to clients, and cannot serve the live view from in-memory snapshots.
- **`recorder` CLI subprocesses spawned by a separate service** (`recorder`): Duplicates room tracking, and progress must be parsed from logs.

## Decision

Use `hyper` directly with a `match` on method and path, on the shared accept loop of `http-server`. Every service already compiles `hyper`, `hyper-util`, and `http-body-util`, so no crate enters the dependency tree.

## Usage

- **`vts`** (2026-10-05): `server.rs` serves `GET /healthz` and `POST /verify` with a 16 KiB body limit. The server replaced a Node.js (`node:http`) server when VTS was rewritten in Rust.
- **`observability`** (2026-10-06): `src/api_server.rs` serves `GET /api/snapshots` (the latest snapshot per relay, or history through `?at=` and `&previous=`), `GET /api/series` (one metric family over a time range), `GET /api/namespaces`, `GET /api/usage`, and `POST /api/client-telemetry`. The topology UI polls the live state once per second and queries history when a node or link is selected.
- **`recorder`** (2026-10-16): `src/api_server.rs` serves the `recorder serve` API, which lists room recordings, signs file URLs, and publishes replays. Requests have small bodies and need CORS headers. JSON uses `serde` and `serde_json`.
- **`console`** (2026-10-20): `server.rs` serves the console HTTP/1 API with the same `service_fn` and method and path `match` pattern as VTS.
- **`temporary-apps`** (2026-11-05): `server.rs` serves `POST /tokens`, `POST /tokens/refresh`, the `/bots` routes, and `GET /healthz`, with CORS preflight handling and a 16 KiB body cap.
- **`http-server`** (2026-11-10): Owns the shared HTTP/1 accept loop and the JSON response helpers. Before, `console`, `vts`, `temporary-apps`, `observability`, `live-translate`, and `recorder` each had a copy built on the same three crates ([http-server/architecture.md](../http-server/architecture.md)).
- **`bot-dispatcher`** (2026-11-18): `server.rs` takes `hyper::Request<Incoming>` from `http_server::HttpServer` and returns `http_server::JsonResponse`.

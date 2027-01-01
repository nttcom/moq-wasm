# `hyper` and `hyper-util` for HTTP Servers

**Status:** Accepted (2026-10-05)

## What

Services serve HTTP/1 with `hyper` 1.x (`http1`, `server`) and a `match` on method and path. The `http-server` crate owns the accept loop on `hyper-util` (`tokio`) and the JSON response helpers. The bodies come from `http-body-util`, because `hyper` 1.x has no body type for a complete response. Each service passes its handler to `http_server::HttpServer` ([http-server/architecture.md](../http-server/architecture.md)).

## Context

Each service has a small, flat set of JSON routes with no middleware. VTS has two routes, `console` has a handful behind IAP on Cloud Run, and `bot-dispatcher` has seven plus `/healthz`. Some routes need CORS preflight handling and a 16 KiB body cap.

## Alternatives

- **`axum`:** Shorter route syntax, but pulls in `axum`, `axum-core`, `tower`, `tower-layer`, `tower-service`, and `matchit` for routes that need no router and no middleware.
- **`actix-web`, `warp`, or `rocket`:** Full frameworks with custom runtimes or filter DSLs, which is excessive for a few endpoints.
- **Hand-written HTTP/1 on `tokio::net::TcpStream`:** Reimplements request parsing, keep-alive, and framing.
- **A copy of the accept loop in each service** (`http-server`): Every change to the accept loop or its logging must be repeated six times.
- **Query the ClickHouse HTTP interface from the browser** (`observability`): Exposes SQL and ClickHouse credentials to clients, and cannot serve the live view from in-memory snapshots.
- **`recorder` CLI subprocesses spawned by a separate service** (`recorder`): Duplicates room tracking, and progress must be parsed from logs.

## Decision

Use `hyper` directly with a `match` on method and path, on the shared accept loop of `http-server`.

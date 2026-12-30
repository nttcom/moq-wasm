# http-server

Shared HTTP/1 accept loop, JSON body/response helpers, CORS, per-client limit keys behind trusted proxies, bearer token header parsing, and graceful shutdown signal helper.

> **Workspace crate**: Internal library shared by HTTP services (`vts`, `console`, `temporary-apps`, `observability`, `recorder`, `bot-dispatcher`, `sip-gateway`) and test stubs in `auth-token` / `google-cloud`. Routing and state stay in each service. Native-only.

## Usage

Inside an `async fn` returning `anyhow::Result<()>`:

```rust
use std::net::SocketAddr;
use http_server::{
    HttpServer, empty_response, error_response, healthz_response, read_json, shutdown_signal,
};
use hyper::{Method, Request, StatusCode, body::Incoming};
use tokio::net::TcpListener;

let listener = TcpListener::bind("0.0.0.0:8080").await?;
let server = HttpServer::run(listener, |req: Request<Incoming>, _peer: SocketAddr| async move {
    match (req.method(), req.uri().path()) {
        (&Method::GET, "/healthz") => healthz_response(),
        (&Method::POST, "/items") => {
            let Some(_payload): Option<serde_json::Value> = read_json(req.into_body()).await else {
                return error_response(StatusCode::BAD_REQUEST, "invalid_body");
            };
            empty_response(StatusCode::NO_CONTENT)
        }
        _ => error_response(StatusCode::NOT_FOUND, "not_found"),
    }
});

shutdown_signal().await?;
server.drain().await;
```

## Public API

| Item | Role |
| --- | --- |
| `HttpServer::run(listener, handler)` | Spawns the HTTP/1 accept loop; stops accepting when dropped |
| `HttpServer::drain()` | Stops accepting and waits up to 8 s for the requests in progress |
| `json_response`, `raw_json_response`, `healthz_response`, `error_response`, `empty_response` | Standard `JsonResponse` builders (`healthz_response` returns `200 {"status":"ok"}`) |
| `read_json<T>(body)`, `MAX_JSON_BODY_BYTES` | Reads and deserializes a JSON request body capped at 16 KiB |
| `bearer_token`, `query_params`, `client_key`, `allow_any_origin` | Helpers for extracting `Authorization: Bearer <token>` (parsing only—verify separately), query strings, the per-client limit key, and CORS headers |
| `shutdown_signal()` | Resolves on `SIGINT` or (on Unix) `SIGTERM` |

Optional Cargo feature: `testing` exposes `testing::{StubServer, RecordedRequest, REFUSED_URL}` for HTTP client tests (enable in `[dev-dependencies]` only).

## Behavior & caveats

- **Shutdown**: After `shutdown_signal()`, call `drain()`: requests in progress are answered, idle connections close, and what still runs after 8 s is cut. Dropping `HttpServer` only aborts the accept task.
- **JSON limits**: `read_json` caps bodies at 16 KiB (`MAX_JSON_BODY_BYTES`) and returns `None` on overflow, I/O error, or malformed JSON. `json_response` falls back to `null` if serialization fails.
- **Trusted proxy hops**: `client_key(headers, peer, trusted_proxy_hops)` indexes `len - trusted_proxy_hops` in `X-Forwarded-For` and falls back to `peer` when `trusted_proxy_hops == 0`, too few entries exist, or the IP is invalid; it returns the IPv4 address or the IPv6 /64, not the full address.
- **Header parsing**: `bearer_token` only extracts a non-empty UTF-8 token after the exact `"Bearer "` prefix—callers must verify it (e.g. via [`auth-token`](../auth-token/README.md)). `query_params` keeps the last value per key; `allow_any_origin` panics if `methods` or `headers` is not a valid static header value.
- **Header read timeout**: Each connection gets 620 s to send a complete request head, counting from when the connection waits for the next request (including an idle keep-alive connection). Request bodies and responses are not limited.

## Further reading

- Architecture: [docs/architecture/http-server/architecture.md](../../docs/architecture/http-server/architecture.md)

# `http-server` Architecture

## Status
Living document. Update alongside any change to design intent, module boundaries, runtime flow, or invariants.

## Scope
Shared HTTP/1 server primitives used by every HTTP service (`console`, `vts`, `temporary-apps`, `observability`, `recorder`, `bot-dispatcher`, `sip-gateway`). Services own routing and state; this crate handles connection acceptance, request parsing, and response helpers.

## API

### Server & Lifecycle
| Item | Responsibility |
| --- | --- |
| `HttpServer::run(listener, handler)` | Spawns the accept loop and owns its `JoinHandle`. Runs hyper HTTP/1 per connection on its own task, invoking `handler(request, peer)` per request. |
| `HttpServer::drain()` | Ends the server on shutdown: stops accepting, closes idle connections, and waits up to 8 s for requests in progress. Each service calls it after `shutdown_signal()`. |
| `shutdown_signal()` | Waits for `SIGINT` or (on Unix) `SIGTERM` so services exit cleanly and flush telemetry. |
| `testing::StubServer` | Loopback test HTTP server recording requests (behind the `testing` feature). |

### Request Parsing
| Item | Responsibility |
| --- | --- |
| `read_json(body)` | Parses JSON up to `MAX_JSON_BODY_BYTES` (16 KiB); returns `None` on oversize, read error, or invalid JSON. |
| `bearer_token(headers)` | Extracts `<token>` from `Authorization: Bearer <token>`, or `None` if missing/empty. |
| `client_ip(headers, peer, trusted_proxy_hops)` | Reads the client IP from `X-Forwarded-For` (`trusted_proxy_hops` from the right across all header lines), falling back to `peer`. |
| `client_network(client)` | The key of a per-client limit: an IPv4 address (also when IPv4-mapped), or the /64 of an IPv6 address, which one client usually holds. |
| `query_params(query)` | Decodes URI query pairs into a map (duplicate keys keep the last value). |

### Response Builders
| Item | Responsibility |
| --- | --- |
| `JsonResponse` | `Response<Full<Bytes>>` alias. |
| `json_response(status, body)` | Serializes `body` as `application/json`. |
| `raw_json_response(status, body)` | Wraps pre-serialized JSON bytes with `application/json`. |
| `healthz_response()` | `200 {"status":"ok"}`. |
| `error_response(status, error)` | `{"error": error}` as JSON. |
| `empty_response(status)` | Empty body with no extra headers. |
| `allow_any_origin(response, methods, headers)` | Adds `Access-Control-Allow-Origin: *` plus allowed methods/headers (used by `temporary-apps`, `observability`). |

## Runtime Flow

```mermaid
sequenceDiagram
    participant L as Accept loop
    participant C as Connection task
    participant H as Service handler
    L->>L: listener.accept()
    L->>C: tokio::spawn per connection
    C->>H: handler(request, peer)
    H-->>C: Response<B>
```

## Invariants

- **Error logging**: A failed `accept` logs at `WARN` (`accept failed`) and is retried after 100 ms, because an accept that finds no free file descriptor fails again at once. `ConnectionAborted` and `ConnectionReset` concern one connection only and are retried without the wait. Connection errors log at `DEBUG` with the peer address.
- **Infallible handlers**: `handler` always returns a response so each service controls error statuses.
- **Service-owned body types**: Services choose their body type (`Full<Bytes>` for JSON, `Either` for streamed replay in `recorder` and `console`). Services using non-`Full<Bytes>` bodies map the JSON helpers.
- **Drain on shutdown**: `drain` aborts the accept loop, then signals every connection through a `watch` channel. A connection finishes its current request, answers it, and closes; an idle one closes at once. `drain` returns when every connection task has dropped its receiver.
- **Drain limit**: A connection still busy after 8 s is dropped with its handler and logged at `WARN` (`request cut by the shutdown`), so no handler runs after `drain` returns. This also cuts long streamed responses. The limit is 8 s because Cloud Run kills the process 10 s after `SIGTERM` and telemetry still has to flush. Work that must outlive its request runs on a task of its own, which the service waits for after the drain (`recorder`).
- **Drop stops accept only**: Dropping `HttpServer` aborts the accept loop and leaves open connections serving until they close or the runtime ends. `hyper_util::server::graceful` is not used because dropping its `GracefulShutdown` also shuts the connections down.
- **Service-specific headers stay out**: Headers such as `Cache-Control: no-store` (`console`), allow-listed CORS (`recorder`), and `Access-Control-Max-Age` (`observability`) are set by each service.
- **Header read timeout**: hyper's `TokioTimer` is installed and `header_read_timeout` is fixed at 620 s, above the load balancer's 600 s keep-alive. The timer runs only while waiting for a request head, from when a connection becomes idle, so a stalled header is closed in bounded time while an idle keep-alive connection survives past the load balancer's idle limit. Request bodies and responses, including long streamed responses, are not timed.

## Dependencies
- `hyper`, `hyper-util`, `http-body-util`: [hyper.md](../decisions/hyper.md)
- `url` (for `query_params`): [url.md](../decisions/url.md)

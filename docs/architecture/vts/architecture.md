# `vts` Architecture

## Status
Living document. Update alongside any change to design intent, module boundaries, runtime flow, or invariants.

## Scope
Verify Token Service (VTS): an HTTP service called once per session by the relay (and other services) to verify a client JWT's HS256 signature against a registered or temporary app secret, and to report whether the app is a relay.

- **Signature check only**: Token lifetimes (`iat`, `exp`, max TTL, clock leeway) and `publish`/`subscribe` semantics stay in the caller (e.g., `services/relay/src/modules/auth/`), so one clock and policy govern both acceptance and expiry.
- **Temporary apps**: Any `appId` prefixed with `auth_token::TEMPORARY_APP_ID_PREFIX` (`temp-`) is verified with one shared secret (`VTS_TEMPORARY_APP_SECRET`) when configured; without one it is rejected as `unknown_app` and never looked up in the registry.
- **Signing lives elsewhere**: Token signing is in `auth-token` / `console` / `temporary-apps`.

## Modules

| Module | Key types | Responsibility |
| --- | --- | --- |
| `registry.rs` | `Registry` | Keeps `app_registry::Apps` in memory. `apps()` returns it without I/O. `refresh()` reads it again via `crates/app-registry`, and keeps the last list when the read fails (with a `WARN` log). `Registry::load` fails hard on initial startup failure. |
| `registry_refresh_task.rs` | `RegistryRefreshTask` | Calls `Registry::refresh` 5 s after the previous call finished. Dropping it stops the task. |
| `verify.rs` | `verify_token`, `VerifiedToken`, `RejectReason` | Decodes unverified `appId`, resolves the secret and relay flag via `app_registry::Apps::signing_secret` (mapping failures to `unknown_app`), calls `auth_token::verify_signature`, and maps `SignatureError` to `malformed_token` or `invalid_signature`. |
| `server.rs` | `run`, `Secrets` | Serves HTTP/1 via `http_server::HttpServer`: `GET /healthz`, `POST /verify`; everything else returns `404`. |
| `main.rs` | — | Reads `VTS_APPS_FILE` or `VTS_REGISTRY_BUCKET` (mutually exclusive) and `VTS_TEMPORARY_APP_SECRET`, loads `Registry`, starts `RegistryRefreshTask`, and binds `0.0.0.0:<port>`. |

## Request Flow

```mermaid
sequenceDiagram
    participant R as Caller (relay)
    participant S as server.rs
    participant V as verify.rs
    R->>S: POST /verify {token}
    S->>S: Read body (≤ 16 KiB) & parse JSON
    alt invalid body
        S-->>R: 400 {error: invalid_request}
    end
    S->>S: Registry::apps (in memory)
    S->>V: verify_token(token, apps)
    V->>V: decode_unverified_payload → appId
    V->>V: apps.signing_secret(appId, VTS_TEMPORARY_APP_SECRET)
    alt temp-* without temporary secret or unknown app
        V-->>V: unknown_app
    else resolved
        V->>V: verify_signature(token, secret)
    end
    opt unknown_app or invalid_signature
        S->>S: Registry::refresh (read, or keep the last list)
        S->>V: verify_token(token, apps) once more
    end
    alt rejected
        S-->>R: 401 {error: malformed_token | unknown_app | invalid_signature}
    else verified
        S-->>R: 200 {appId, isRelay, claims}
    end
```

## Invariants

**Token & claim rules**
- **Pass-through claims**: `200` returns the signed payload unchanged in `claims`; VTS never modifies or interprets claims.
- **Temporary app precedence**: Temporary apps are never relays. When `VTS_TEMPORARY_APP_SECRET` is set, it shadows any registered `temp-` app; when unset, `temp-` IDs are rejected as `unknown_app` and never looked up in the registry, even if the registry has that ID.
- **Secret containment**: Signing secrets live only in the registry and `VTS_TEMPORARY_APP_SECRET`; the relay never receives them.

**Deterministic rejection order**
1. `malformed_token` — not 3 JWT segments, non-object payload, or missing/empty string `appId`.
2. `unknown_app` — `temp-` ID without a configured temporary secret, or `appId` not found in the registry.
3. Signature check — `malformed_token` for non-object header, missing string `alg`, or invalid base64url signature; `invalid_signature` for non-`HS256` `alg` or MAC mismatch.

**Registry & fallback**
- **Memory first**: A valid token is verified without reading the registry. Invalid bodies and `malformed_token` never read it.
- **New apps and secrets**: `unknown_app` and `invalid_signature` cause one refresh and a second verification, so a new app or a rotated-in secret works on its first request.
- **Revocation delay**: A deleted app or a replaced secret stops being accepted within about 5 s plus one read. It takes longer while reads fail. A changed `isRelay` applies with the same delay.
- **One read at a time**: Reads never overlap. Requests that wait share a read that started after they asked. A read is a task of its own and ends even when its request gives up, so steady bad tokens cannot keep a slow registry from being refreshed.
- **Fallback semantics**: When a read fails or a request has waited 2.5 s for it, `/verify` uses the last loaded list, so a rejected token gets its answer within the caller's 3 s limit. New instances still refuse to start without a registry.

## Operational Notes

- **Logging**: `telemetry-otlp` logs `verify ok` / `verify rejected` at `INFO` and HTTP connection errors at `DEBUG` (only when the filter names `http_server=debug`). Filters: `VTS_STDOUT_FILTER`, `VTS_OTEL_FILTER`, `VTS_LOG_FILTER` (each falling back to `RUST_LOG`).
- **Tracing**: Requests run in `vts.request`, continuing `x-original-traceparent` (else `traceparent`) under the relay's `relay.vts.verify` span. Records `outcome` (`verified` + `app_id`/`is_relay`, or rejection reason); never records tokens or secrets.
- **Packaging**: `docker/rust-service.Dockerfile` (`PACKAGE=vts`) uses `cargo-chef` → `distroless/cc` (same base as relay).

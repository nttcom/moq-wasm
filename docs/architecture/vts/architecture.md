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
| `registry.rs` | `Registry` | Loads `app_registry::Apps` via `crates/app-registry` on every `current()` call, caching the last good snapshot as a read-failure fallback (with a `WARN` log). `Registry::load` fails hard on initial startup failure. |
| `verify.rs` | `verify_token`, `VerifiedToken`, `RejectReason` | Decodes unverified `appId`, resolves `temp-` IDs via `app_registry::temporary_signing_secret` without reading the registry, otherwise reads `Registry::current` and resolves via `app_registry::Apps::signing_secret` (mapping failures to `unknown_app`), calls `auth_token::verify_signature`, and maps `SignatureError` to `malformed_token` or `invalid_signature`. |
| `server.rs` | `run`, `Secrets` | Serves HTTP/1 via `http_server::HttpServer`: `GET /healthz`, `POST /verify`; everything else returns `404`. |
| `main.rs` | — | Reads `VTS_APPS_FILE` or `VTS_REGISTRY_BUCKET` (mutually exclusive) and `VTS_TEMPORARY_APP_SECRET`, loads `Registry`, and binds `0.0.0.0:<port>`. |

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
    S->>V: verify_token(token, registry)
    V->>V: decode_unverified_payload → appId
    alt temp-* appId
        V->>V: temporary_signing_secret(appId, VTS_TEMPORARY_APP_SECRET)
        alt temporary secret unset
            V-->>V: unknown_app
        end
    else registered appId
        V->>V: Registry::current (live read, or cached fallback)
        V->>V: apps.signing_secret(appId)
    end
    alt resolved
        V->>V: verify_signature(token, secret)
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
- **Fresh registry for registered apps**: Every `/verify` of a registered app reads the registry so rotated secrets and deleted apps take effect immediately; malformed tokens and temporary apps resolve before any registry read.
- **Fallback semantics**: During a registry outage, `/verify` of a registered app falls back to the last loaded snapshot (revocations wait until reads recover), while new instances refuse to start. Only registered-app requests refresh the snapshot, so on an instance that served only temporary apps it can be as old as the instance's start. Overlapping reads overwrite the fallback in completion order.

## Operational Notes

- **Logging**: `telemetry-otlp` logs `verify ok` / `verify rejected` at `INFO` and HTTP connection errors at `DEBUG` (only when the filter names `http_server=debug`). Filters: `VTS_STDOUT_FILTER`, `VTS_OTEL_FILTER`, `VTS_LOG_FILTER` (each falling back to `RUST_LOG`).
- **Tracing**: Requests run in `vts.request`, continuing `x-original-traceparent` (else `traceparent`) under the relay's `relay.vts.verify` span. Records `outcome` (`verified` + `app_id`/`is_relay`, or rejection reason); never records tokens or secrets.
- **Packaging**: `docker/rust-service.Dockerfile` (`PACKAGE=vts`) uses `cargo-chef` → `distroless/cc` (same base as relay).

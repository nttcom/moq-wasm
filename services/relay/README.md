# relay

MoQT relay accepting QUIC, WebTransport, and WebSocket on one port, with object caching (`FETCH`), cascading relay forwarding, and [VTS](../vts/README.md) session auth. Design: [architecture.md](../../docs/architecture/relay/architecture.md).

## Run

```shell
make relay
```

Starts a local VTS, mints a relay token, and runs the relay at `https://127.0.0.1:4433` with a self-signed certificate in `services/relay/keys/`. For a two-relay setup, run `make relay-certs && docker compose build relay-common && docker compose up -d` (ports 4433 and 4434). The default stack starts Redis, VTS, and both relays; `docker compose --profile observability up -d` also starts the observability stack.

For production, build with `cargo build --profile dist -p relay` (fat LTO; binary at `target/dist/relay`), which the published image uses.

## Run the prebuilt image

```shell
docker run --rm --platform linux/amd64 -p 4433:4433 -p 4433:4433/udp \
  -v "$PWD/services/relay/keys:/certs:ro" -e RELAY_CERT_DIR=/certs \
  -e RELAY_AUTH_DISABLED=true \
  ghcr.io/nttcom/moq-wasm/relay:master
```

The published image is `linux/amd64` only; an arm64 machine needs emulation, which Docker Desktop provides. The published image ships no certificate. Mount a directory holding `cert.pem` and `key.pem` at `/certs`, or at `/workspace/services/relay/keys` (the image's default `RELAY_CERT_DIR`). `make relay-certs` generates a self-signed pair in `services/relay/keys`. `RELAY_AUTH_DISABLED=true` runs a standalone relay without authentication. For authenticated operation, set `AUTH_VTS_URL` and `AUTH_RELAY_TOKEN`.

## Configuration

Empty values are treated as unset.

On a Linux host, set `net.core.rmem_max` to at least `8388608` (`sysctl -w net.core.rmem_max=8388608`; containers share the host's value). The relay asks for an 8 MiB UDP receive buffer, and a smaller limit caps it, so datagrams drop under load.

| Variable | Default | Meaning |
| --- | --- | --- |
| `RELAY_PORT` | `4433` | Client port (QUIC/WebTransport on UDP, WebSocket on TCP) |
| `RELAY_INNER_PORT` | `RELAY_PORT + 1` | Inter-relay QUIC port |
| `RELAY_ID` | `relay-local` | Relay name in logs and route registry |
| `RELAY_ADVERTISE_HOST` | `localhost` | Hostname peers use to reach this relay (must match TLS cert) |
| `RELAY_INNER_CA_FILE` | OS roots | PEM CA bundle trusted for inter-relay connections |
| `RELAY_PUBLIC_HOST` | `localhost:RELAY_PORT` | Client-facing `host[:port]` advertised in `GOAWAY` |
| `RELAY_CERT_DIR` | `services/relay/keys` | Directory containing `cert.pem` and `key.pem` |
| `RELAY_INNER_CERT_DIR` | `RELAY_CERT_DIR` | Directory containing the `cert.pem` and `key.pem` the inner port serves (must name `RELAY_ADVERTISE_HOST`) |
| `REDIS_URL` | unset | Shared route registry for cascading relays (unset = standalone) |
| `RELAY_DRAIN_TIMEOUT_SECS` | `30` | Grace period after `GOAWAY` on Ctrl+C / SIGTERM |
| `AUTH_VTS_URL` | required unless `RELAY_AUTH_DISABLED=true` | VTS `/verify` endpoint (e.g. `http://vts:8081/verify`) |
| `AUTH_RELAY_TOKEN` | required unless `RELAY_AUTH_DISABLED=true` | Inter-relay JWT signed with `--relay-id <RELAY_ID>` |
| `RELAY_AUTH_DISABLED` | `false` | `true` turns authentication off for a dedicated test relay (e.g. moq-interop-runner): every client may publish and subscribe to every namespace, client tokens are ignored, and the inter-relay port admits no relay. Refuses to start with `REDIS_URL` |
| `AUTH_MAX_TOKEN_TTL_SECONDS` | `86400` | Maximum accepted client token lifetime |
| `AUTH_CLOCK_LEEWAY_SECONDS` | `60` | Clock skew tolerance for `iat`/`exp` |
| `RELAY_CACHE_TTL_SECS` | `60` | In-memory object cache TTL |
| `RELAY_MEMORY_CACHE_BYTES` | `2147483648` (2 GiB) | Memory cap across all tracks, counting payloads, extension headers and 256 bytes per object (evicts oldest first) |
| `RELAY_DISK_CACHE_DIR` | unset | Disk cache directory (retains client payloads up to 1 h; unset = memory only) |
| `RELAY_DISK_CACHE_BYTES` | `10737418240` (10 GiB) | Disk cache size cap (evicts oldest segments first) |
| `RELAY_CACHE_EVICT_INTERVAL_SECS` | `5` | Expired-object eviction interval |
| `RELAY_MOQT_VERSIONS` | `draft-18,draft-14` | Accepted drafts in preference order (cross-version relaying supported) |
| `MOQT_FETCH_FILL_TIMEOUT_SECS` | `20` | Timeout waiting for an upstream `FETCH` |
| `RELAY_RENDEZVOUS_TIMEOUT_SECS` | `10` | Longest wait for a publisher when a `SUBSCRIBE` asks to rendezvous |
| `RELAY_STDOUT_FILTER`, `RELAY_OTEL_FILTER`, `RELAY_LOG_FILTER` | `relay=info,moqt=info` | `tracing` filters for stdout, OTLP traces, and OTLP logs |
| `RELAY_HOSTNAME` | `$HOSTNAME` | Host name in OpenTelemetry resource attributes |

## OpenTelemetry

OTLP trace and log exporters enable automatically when `OTEL_EXPORTER_OTLP_ENDPOINT` is set:

```shell
OTEL_SERVICE_NAME=moqt-relay
OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
OTEL_EXPORTER_OTLP_ENDPOINT=https://api.honeycomb.io
OTEL_EXPORTER_OTLP_HEADERS=x-honeycomb-team=your-api-key,x-honeycomb-dataset=moqt-relay
```

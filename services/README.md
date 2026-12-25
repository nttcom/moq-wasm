# Services

Standalone processes under `services/`. Each service in the first table has its own README and architecture doc and a container image where needed: `vts`, `temporary-apps`, `bot-dispatcher`, and `observability` share [`docker/rust-service.Dockerfile`](../docker/rust-service.Dockerfile), while `relay`, `console`, `recorder`, and `ingest-gateway` have their own `Dockerfile`. The [Helm chart](../deploy/helm/moq-wasm/README.md) deploys the relay, VTS, and optional services on Kubernetes; [docker-compose.yml](../docker-compose.yml) runs a local two-relay stack (the observability stack starts with `--profile observability`).

## Roles and dependencies

| Service | Role | Depends on |
| --- | --- | --- |
| [`relay`](relay/README.md) | MoQT relay on QUIC, WebTransport, and QMux over WebSocket; `FETCH` cache, cascading, draft-14/18 | [`vts`](vts/README.md) (`AUTH_VTS_URL`) and a relay JWT (`AUTH_RELAY_TOKEN`) unless `RELAY_AUTH_DISABLED=true`; Redis (`REDIS_URL`) for cascading; optional OTLP endpoint |
| [`vts`](vts/README.md) | Verifies client and relay JWTs on behalf of the relay | App registry file or Cloud Storage bucket; `VTS_TEMPORARY_APP_SECRET` to accept `temp-*` apps |
| [`console`](console/README.md) | Internal app and token console behind IAP, backed by the shared app registry | Shared app registry; optional [observability](observability/README.md) and [recorder](recorder/README.md) URLs |
| [`temporary-apps`](temporary-apps/README.md) | Issues `temp-*` app tokens and proxies bot launches | Secret shared with [`vts`](vts/README.md); optional [`bot-dispatcher`](bot-dispatcher/README.md) for `/bots/{type}` |
| [`bot-dispatcher`](bot-dispatcher/README.md) | Starts, tracks, and stops room bots on behalf of an app server | App registry, [`vts`](vts/README.md), a job launcher (local process, Cloud Run Jobs, or Kubernetes Jobs), and an object store for bot records; bots connect to [`relay`](relay/README.md) |
| [`observability`](observability/README.md) | Relay topology, stats, and usage HTTP API; forwards client telemetry to OTLP/HTTP | ClickHouse; [`vts`](vts/README.md) for bearer-token queries; OTLP endpoints for forwarding |
| [`recorder`](recorder/README.md) | Records MSF broadcasts as fMP4 or replayable MoQ archives; serves the recording API and runs recorder bots | [`relay`](relay/README.md), object store (`file://` or `gs://`), [`vts`](vts/README.md) for `serve` auth, GStreamer for compositing, optional [`temporary-apps`](temporary-apps/README.md) for token renewal |
| [`ingest-gateway`](ingest-gateway/README.md) | Bridges RTMP, SRT, RTP, RTSP, and ONVIF cameras (with PTZ) into MSF broadcasts | [`relay`](relay/README.md); GStreamer for `pull` (RTSP/ONVIF) and transcoding |
| [`egress-gateway`](egress-gateway/README.md) | Subscribes to an MSF broadcast and outputs RTP, RTCP sender reports, and an SDP file | [`relay`](relay/README.md) |
| [`sip-gateway`](sip-gateway/README.md) | Bridges SIP/TLS + SDES-SRTP calls to a MoQT room as Opus audio | [`relay`](relay/README.md), [`vts`](vts/README.md), shared app registry, SIP trunk credentials and certificates, GStreamer audio plugins |

Core protocol and media libraries live in [`crates/`](../crates/README.md); deployment manifests are in [`deploy/`](../deploy/helm/moq-wasm/README.md). For local E2E stacks, see [tests/README.md](../tests/README.md).

## Model servers

[`model-servers/`](model-servers/) holds the servers that host a model. Each builds its own image; the ASR guide also covers models that run on a stock vLLM image.

| Server | Model | Called by |
| --- | --- | --- |
| [`haas-asr-server`](model-servers/haas-asr-server/README.md) | Haas-ja speech recognition | Meeting transcriber bot |
| [`cohere-asr-server`](model-servers/cohere-asr-server/README.md) | Cohere Transcribe speech recognition | Meeting transcriber bot |
| [`system-one-server`](model-servers/system-one-server/README.md) | d1-2B vision/LLM decisions | Chat moderation, camera detection, and PTZ tracking bots |
| [`embedding-server`](model-servers/embedding-server/README.md) | EmbeddingGemma embeddings | [`recorder`](recorder/README.md) recording search |

Deployment guides: [ASR on Cloud Run](model-servers/asr-on-cloud-run.md), [System One on Cloud Run](model-servers/system-one-on-cloud-run.md).

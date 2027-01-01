# `observability` Architecture

## Status
Living document (PoC). Update alongside any change to design intent, module boundaries, runtime flow, or invariants.

## Scope
Live and historical visibility into an app's relay-mesh traffic: per-session transport stats, per-track/per-subscription delivery counters, and pub/sub topology. Readers see only the app named by their token (`anon` without one), except that the console reads the combined usage of the public demos (`anon` and `temp-*`); operators view all apps and relay-wide metrics in HyperDX.

Target scale: 3 relays, up to 100 clients.

## Data Flow

```mermaid
flowchart LR
  subgraph Relay
    C["StatsCollector"] --> E["telemetry_otlp::EventLogger (1 Hz)"]
    C --> G["ProcessGauges (10 s OTLP metrics)"]
  end
  E -->|"OTLP gRPC log (relay.stats.snapshot)"| K["ClickStack Collector"]
  G -->|"OTLP metrics"| K
  K -->|INSERT| L[("otel.otel_logs / otel_metrics_*")]
  L -->|"Materialized views"| T[("observability.*")]
  B["Browser Page / Console"] -->|"GET /api/snapshots, /series, /usage, /demo-usage"| O["observability server"]
  O -->|SELECT| T
  Clients["Browser / Python / Rust SDK / moq-cli"] -->|"POST /api/client-telemetry"| O
  O -->|"OTLP/JSON logs, traces, metrics"| K
```

## Snapshot Record & Payload

Relays emit a `telemetry::relay_stats::RelaySnapshot` every second as an OTLP log record:
- `ServiceName`: `relay` (resource `relay.id` = `RELAY_ID`)
- `EventName` & body: `relay.stats.snapshot`
- `LogAttributes['snapshot']`: JSON payload (stored as attribute rather than body so ClickStack does not expand keys twice; see [`telemetry/architecture.md`](../telemetry/architecture.md))
- `Timestamp`: `timestamp_ms`

Topology is derived directly from snapshots (which link publisher and subscriber sessions per track). Relays appear automatically upon logging and drop from the live view after 10 s of silence (`RELAY_SILENCE`). The collector is `services/relay/src/modules/observability/stats_collector.rs`.

*Why OTLP instead of MoQT loopback tracks or cascading*: avoids a static relay list, keeps observer sessions out of relay metrics/traces, shares the existing log pipeline, and stays visible even if inter-relay routing breaks.

### What the Relay Can Observe
Browser wasm `stats()` only counts bytes, and QUIC endpoints know loss/cwnd only for traffic they send (quinn 0.11 exposes no min-RTT, and draft-14 §11.3 Prior Object ID Gap makes object ID gaps ambiguous):

| Direction | Observable on relay | Not observable |
| --- | --- | --- |
| Downlink (relay → client / relay) | Bitrate, loss, lost bytes, cwnd, congestion events, client flow-control blocks, `STOP_SENDING`, relay stream resets, per-subscription delivery lag | — |
| Uplink (client → relay) | Bitrate, relay flow-control blocks, client stream resets, aborted subgroups, max object arrival gap per track | Packet loss, cwnd |
| Both | RTT, path MTU, remote address | — |

### Payload Schema & Field Semantics
Counters are cumulative since start (rates derive from deltas, so dropped snapshots lose no traffic). `…_since_last_snapshot_…`, `lag_…`, `client_sessions`, and `draining_since_ms` are gauges.

```json
{
  "relay_id": "relay-a",
  "timestamp_ms": 1791262800000,
  "process": { "rss_bytes": 123456789, "cache_tracks": 12, "cache_objects": 3456, "cache_payload_bytes": 98765432, "disk_cache_bytes": 1234567890, "disk_cache_max_bytes": 5368709120, "client_sessions": 3, "draining_since_ms": null },
  "sessions": [{ "session_id": 7, "peer": "client", "app_id": "ac8adbc8-...", "moqt_version": "draft-18", "implementation": "moq-wasm-js/0.15.1", "remote_address": "203.0.113.5:50123", "local_ip": "10.0.0.2", "dialed_relay_id": null, "rtt_us": 12000, "current_mtu": 1452, "sent_bytes": 52428800, "sent_packets": 40000, "lost_packets": 120, "cwnd": 120000, "congestion_events": 3, "sent_stream_data_blocked": 0, "sent_data_blocked": 0, "received_stop_sending": 0, "received_bytes": 1048576, "received_stream_data_blocked": 0, "received_data_blocked": 0, "received_reset_stream": 0 }],
  "tracks": [{ "namespace": "ac8adbc8-.../live/ch1", "name": "video", "publisher_session_id": 7, "bytes_received": 1234567, "max_arrival_gap_since_last_snapshot_us": 34000 }],
  "subscriptions": [{ "namespace": "ac8adbc8-.../live/ch1", "name": "video", "publisher_session_id": 7, "subscriber_session_id": 9, "request_id": 2, "bytes_sent": 1200000, "streams_reset": 0, "datagrams_dropped": 0, "lag_behind_newest_received_us": 40000 }]
}
```

- **`peer`**: `client` or `relay` from the accepting endpoint.
- **`moqt_version` / `implementation`**: the negotiated draft and the peer's `MOQT_IMPLEMENTATION` (peer-chosen, at most 64 characters). `implementation` is `null` for sessions the relay dialed, and both are `null` from older relays.
- **Identifying relay peers (`dialed_relay_id` / `local_ip`)**: Dialed inter-relay sessions set `dialed_relay_id` (`local_ip` is empty on `0.0.0.0`-bound quinn client sockets). Accepted relay sessions match remote IP against each relay's non-loopback `local_ip`s and dialed addresses (requires distinct relay IPs, true on GCP/Docker Compose).
- **Delivery metrics**: `datagrams_dropped` counts datagrams exceeding peer max size (draft-14 §10.3 / draft-18 §11.3, defaulted `0`); `max_arrival_gap_since_last_snapshot_us` surfaces uplink loss via stream retransmission gaps; `lag_behind_newest_received_us` uses relay receive times (group IDs can be wall-clock with gaps).
- **Process metrics**: `rss_bytes` (`VmRSS` on Linux; cache counters separate live cache growth from memory the allocator retains); `disk_cache_bytes` / `disk_cache_max_bytes` (`#[serde(default)]`, charted as `disk_cache_mb` / `disk_cache_max_mb`); `client_sessions` and `draining_since_ms` (drain progress, defaulted `0` / `null`).

## Observability Server & Access Control

### Configuration
| Variable | Default | Meaning |
| --- | --- | --- |
| `CLICKHOUSE_URL` | `http://127.0.0.1:8123` | ClickHouse HTTP endpoint |
| `CLICKHOUSE_DATABASE` | `observability` | Auto-created at startup (`schema::apply`) |
| `CLICKHOUSE_USER` / `CLICKHOUSE_PASSWORD` | none | Basic auth |
| `OBSERVABILITY_HTTP_PORT` | `8095` | HTTP API port |
| `OBSERVABILITY_TRUSTED_PROXY_HOPS` | `2` | Trusted proxies appending to `X-Forwarded-For`, for the rate limit; `2` is the Google Cloud load balancer, `0` uses the TCP peer |
| `OTEL_EXPORTER_OTLP_{METRICS,LOGS,TRACES}_ENDPOINT` | none | OTLP/HTTP endpoints for client telemetry |
| `AUTH_VTS_URL` | none | VTS `/verify` URL; if unset, reports default to `anon` and tokenized stats queries return `503` |

### HTTP API (`api_server::run` on `http_server::HttpServer`, CORS `*` + `Authorization`)
| Route | Behavior |
| --- | --- |
| `POST /api/client-telemetry` | Accepts `ClientReport` (`404` if no OTLP endpoint configured) |
| `GET /api/snapshots` | Newest snapshot per relay logged within `RELAY_SILENCE` (10 s; trails live by ~6 s due to 1 s relay + 5 s collector batches) |
| `GET /api/snapshots?at=<ms>&previous=<ms>` | `{snapshots, previous}` within 10 s window before `at`/`previous` (`400` if `at - previous > 10 s`); used for rate calculation |
| `GET /api/namespaces?from=&to=` | Up to 1,000 namespaces in range (tracks, relays, first/last seen, distinct client subscriptions + range totals) |
| `GET /api/series?relay_id=&target=relay\|session\|track\|subscription&from=&to=&points=` | Bucketed (≥ 1 s) rates from consecutive bucket-end samples (restarts emit no point; ratios denominator-weighted). Scoped to caller's app; typed ClickHouse params. |
| `GET /api/usage?from=&to=[&points=]` | Console usage summary over client sessions only (excludes relay sessions to avoid double-counting): `traffic` (`SeriesTarget::App`), per-relay totals, top 20 `namespaces`, top 1,000 `sessions`. (New sessions miss ≤ 1 s before first snapshot.) |
| `GET /api/demo-usage?from=&to=[&points=]` | The same summary over `anon` and every `temp-*` app together (`AppScope::Demos`). Relay app token only |

Ranges exceeding 7 days or `points > 300` return `400`. A bad query parameter answers `400` with its reason; a ClickHouse failure answers `503 stats_unavailable` and its detail goes to the log only.
The authorized `GET /api/*` reads of all clients together are capped at 10 per second (burst 100); past that they return `429` `rate_limited`.

Statistics requests of apps anyone can read as (`anon`, `temp-*`) share 16 permits, wait up to 5 s for one, and then answer `503 stats_busy`; registered and relay apps take no permit. ClickHouse runs every `SELECT` read-only, stops it after 20 s, and cancels it when the server's connection closes.

### Access & Privacy (`viewer::viewer_app`, `app_verifier::AppVerifier`)
- **Auth**: No `Authorization` → `anon`. With Bearer token → VTS verify + `SignedToken::check` + require `subscribe == ""` (prevents room-scoped tokens reading whole app; wrong claim `403 forbidden`, malformed header `401 unauthorized`, rejected token `401 invalid_token`, claims that fail `check` `401 invalid_token_lifetime`, missing/down VTS `503 vts_unavailable`). Verified tokens cache in memory (cleared at 1,024 entries) for up to 60 s, or until `check` fails, so a rotated secret or deleted app takes effect within a minute.
- **Demo usage**: `/api/demo-usage` requires a relay app's token (`viewer_demos`: none `401`, a client app's `403`), because its namespaces reveal temporary `appId`s, which are meant to be unguessable.
- **Snapshot scoping**: Keeps only the app's client sessions, tracks, and subscriptions. Inter-relay sessions stay only when referenced, stripped of counters (leaving only ID, peer, addresses); relay `process` figures are omitted.
- **IP masking**: Client IPs are masked before leaving the server (`203.0.113.x:50123`, IPv6 keeps first 3 groups, port kept); relay IPs remain unmasked for link resolution; ClickHouse keeps raw IPs.

## Storage (ClickHouse) & Relay Gauges

### Tables & Materialized Views (`schema.rs`)
`otel.otel_logs` (7-day TTL) is ordered by time/service with 8,192-row granules, unsuitable for per-relay queries. `schema::apply` creates four MergeTree tables in `observability` (keyed by `relay_id, timestamp_ms` with `ts DateTime64(3, 'UTC')`, daily `PARTITION BY toYYYYMMDD(ts)`, 7-day `ttl_only_drop_parts = 1`) fed by materialized views `<table>_from_otel` (`EventName = 'relay.stats.snapshot'`):

| Table | Rows / snapshot | Extra key | Notes |
| --- | --- | --- | --- |
| `snapshots` | 1 (raw JSON) | — | `index_granularity = 64` (keeps `?at=` seek lookups fast) |
| `session_stats` | 1 per session | `session_id` | — |
| `track_stats` | 1 per track | `publisher_session_id, namespace, name` | — |
| `subscription_stats` | 1 per subscription | `subscriber_session_id, request_id` | — |

- Views are generated from the table column list (missing fields default to `0`/`NULL`; unknown fields ignored). Collector inserts ≤ 1×/5 s.
- Startup drops views, runs `CREATE TABLE IF NOT EXISTS` + `ALTER TABLE ADD COLUMN IF NOT EXISTS`, rebuilds tables whose settings changed (via `<table>_rebuild` + `EXCHANGE TABLES`, requiring free space for a second copy), waits for `otel.otel_logs`, and recreates views (a few seconds of snapshots remain in `otel.otel_logs` only). Removed/retyped columns require manual `ALTER TABLE`.
- ClickStack + HyperDX (port 8080) run via `docker-compose.yml` with `docker compose --profile observability up -d`; relays export only when `OTEL_SDK_DISABLED=false`.

### Relay Gauges (`relay::ProcessGauges`)
Exported as OTLP metrics every 10 s (`service.name=relay`, `relay.id`) for HyperDX dashboards/alerts (per-session/track stats are excluded to avoid high cardinality):

| Metric | Unit | Source field |
| --- | --- | --- |
| `relay.process.rss` | `By` | `rss_bytes` (omitted if unknown) |
| `relay.cache.tracks` / `.objects` / `.payload` | `{track}` / `{object}` / `By` | `cache_tracks` / `cache_objects` / `cache_payload_bytes` |
| `relay.disk_cache.payload` / `.max` | `By` | `disk_cache_bytes` / `disk_cache_max_bytes` |
| `relay.client_sessions` | `{session}` | `client_sessions` |
| `relay.draining` | `1` | `1` when `draining_since_ms` is set, else `0` |
| `relay.token.expires_in` | `s` | Seconds until `AUTH_RELAY_TOKEN` expires, negative once it has (relays with `REDIS_URL` only) |

## Client Telemetry

VPC-isolated collectors cannot be reached directly by browsers, Python bots, Rust SDK apps, or `moq-cli`, so they `POST /api/client-telemetry` (`telemetry::client_report::ClientReport`) to `observability`, which forwards OTLP/JSON (`502 collector_unavailable` on collector error, `503 vts_unavailable` on VTS error).

### Request, Limits & Rate Limiting
- **Body**: `{ token?, service?, clientId, page, logs, stats, publisherStats, spans }`. `service` must be `browser` (default), `moq-cli`, `python`, or `rust` (`400` otherwise). Ignores `Content-Type` so browsers can use `text/plain` with `navigator.sendBeacon` (no CORS preflight).
- **Limits**: Max body **64 KiB** (`413`); max **100** items per array; max **16** renditions per publisher stats sample; trace IDs = 32 hex, span IDs = 16 hex; `clientId`/`page`/`trackNamespace`/`mediaSource` ≤ 128 chars (`400`).
- **Rate limit**: Token bucket of **10 reports, 1/s refill** (`429`) per client IPv4 address or IPv6 /64, taken from the `X-Forwarded-For` entry `OBSERVABILITY_TRUSTED_PROXY_HOPS` from the end (GCLB client IP), or the TCP peer with `0` or fewer entries.
- **App attribution**: Tokenized reports verify via VTS + `SignedToken::check` (`401` on reject; clients retry future reports for a 401'd token without it so they land as `anon`); untokenized reports map to `anon`. Server stamps `app_id` and `client_id` on every record.

### Exported Signals
- **Logs** (`OTEL_EXPORTER_OTLP_LOGS_ENDPOINT`): Resource `service.name`, `page`; attributes `app_id`, `client_id`, `target`, fields; preserves `traceId`/`spanId`. A message containing `{` gets a line break before every `}`, so the collector does not parse it into attributes.
- **Spans** (`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`): Closed `INFO` spans from `moqt` (`moqt.session.connect`, `moqt.subscriber.subscribe`, …; see [`moqt/architecture.md`](../moqt/architecture.md) "Request spans"), kind `INTERNAL`; `outcome` maps `ok` → OK, `rejected`/`failed` → ERROR. Propagates `TRACE_CONTEXT` so relay spans attach as children.
- **Player stats** (`OTEL_EXPORTER_OTLP_METRICS_ENDPOINT`, one sample per player (browser `LivePlayer` or Rust SDK registration), attributes `app_id`, `client_id`, `track_namespace`, `media_source`; unknown keys dropped):

| Metric | Unit | Kind | `LiveStats` field |
| --- | --- | --- | --- |
| `client.player.viewer_delay` / `.buffer` / `.arrival_spread` / `.av_sync_offset` | `ms` | gauge (`av_sync_offset` > 0 when video leads audio) | `viewerDelayMs`, `bufferMs`, `arrivalSpreadMs`, `syncOffsetMs` |
| `client.player.received` / `.max_arrival_gap` / `.arrival_delay` | `kbit/s` / `ms` / `ms` | gauge (`media_kind` attr) | `receivedKbps`, `maxArrivalGapMs`, `arrivalDelayMs` |
| `client.player.audio_breaks` / `.audio_concealed` / `.shed` | `{break}` / `ms` / `ms` | cumulative sum | `audioBreaks`, `audioConcealedMs`, `shedMs` |
| `client.player.video_dropped` / `.video_late` | `{frame}` | cumulative sum | `videoDroppedFrames`, `videoLateFrames` |

- **Publisher stats** (`publisherStats`, one sample per source publishing audio or video (browser `LocalBroadcast` or Rust SDK registration), trailing 1 s window except latest format and cumulative counts):

| Metric | Unit | Kind | Field |
| --- | --- | --- | --- |
| `client.publisher.audio_input_frames` | `{frame}/s` | gauge | `audio.input.framesPerSecond` |
| `client.publisher.audio_input_sample_rate` / `.channels` | `Hz` / `{channel}` | gauge | `audio.input.sampleRate`, `audio.input.numberOfChannels` |
| `client.publisher.audio_input_level_min` / `.mean` | `dBov` | gauge (`-127` = silence) | `audio.input.minLevelDbov`, `audio.input.meanLevelDbov` |
| `client.publisher.audio_encoded` | `kbit/s` | gauge | `audio.encodedKbps` |
| `client.publisher.video_encoded` | `kbit/s` | gauge | `video.encodedKbps` |
| `client.publisher.video_encoded_frames` | `{frame}/s` | gauge | `video.encodedFramesPerSecond` |
| `client.publisher.video_width` / `.video_height` | `pixel` | gauge | `video.frameSize.width`, `video.frameSize.height` |
| `client.publisher.video_dropped` / `.video_encoder_errors` | `{frame}` / `{error}` | cumulative sum | `video.droppedFrames`, `video.encoderErrors` |

The four video rate and size metrics are also exported for each rendition, with a `rendition` attribute naming it; points of the source's main video carry no `rendition`.

## Browser Topology Page (`examples/browser/examples/observability`)

React + SVG dark full-width topology view with a resizable bottom chart drawer (default 45% height). Uses `localhost:8095` on localhost, else `https://observability.moqt.research.skyway.io`, authenticated via `utils/access.ts` `bearerToken()`.

- **Header**: Shows app, element-wise Track Namespace prefix filter (client-side), shared time range (`1m`–`7d`, default `1h`) + 1 s scrubber (`±10 s`, `←`/`→`, `Shift` = 10 s; stepping past now returns to live), and searchable Namespaces panel (`GET /api/namespaces`).
- **Topology**: Relays sit inside the hosting circle; clients sit on an outer ring aligned to their relay. Per-hop animated dashed links (one per hop, scaling with sessions not pub×sub pairs): dash speed = bitrate; downlink colored by loss, uplink/inter-relay grey. Auto-fits selection (max ~1.7× overview zoom); pan/zoom/double-click reset supported. Routes trace backwards up to 4 relays deep.
- **Selection & Chart Drawer**:
  - Click "Relays" (whole mesh), a relay, a client, or a link (traces full pub→sub route); clicking narrows the namespace filter to the longest common prefix, clicking empty space clears selection and widens the filter by one element.
  - Drawer tabs persist across selections and fetch lazily (`GET /api/series`): `Network`/`Sessions` (relay/mesh), `Media`/`Transport`/`Streams` (client/uplink/downlink), `Media`/`Streams` (inter-relay). Shared crosshair across cards; clicking a chart scrubs the page to that instant. Namespace filters narrow media/track counters while QUIC transport metrics stay whole-session.

## Dependencies
See [reqwest.md](../decisions/reqwest.md) and [hyper.md](../decisions/hyper.md).

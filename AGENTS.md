# AGENTS.md

## 1. Language
- Reply concisely and politely in the user's language.
- Write documentation and code comments in English unless noted otherwise below.

## 2. Project Scope
This repository implements Media over QUIC Transport (MoQT), a low-latency QUIC-based transport protocol.

### Workspace Layout
- `services/` — standalone deployed processes (servers and bridges: `relay`, `vts`, `ingest-gateway`).
- `crates/` — libraries linked by other crates and SDKs (`moqt`, `broadcast`), including libraries with an optional CLI (`auth-token`).
- `sdk/` — SDKs and plugins released to external users:
  - `sdk/js`: crate `wasm`, npm package under `js/`.
  - `sdk/python`: crate `python` and Python package.
  - `sdk/rust`: crate `moq-wasm` (matches the other SDKs' install name for git dependencies).
  - `sdk/gstreamer`: crate `gst-plugin-moqt` (GStreamer `moqtsink` plugin).
- `deploy/` — deployment manifests for `services/` (`deploy/helm/moq-wasm`: Helm chart for the relays, the VTS, and the optional services).
- `moqt` is the central crate; all other crates depend on it, so changes there affect the entire workspace.

### Crate Naming
- Omit any `moqt-` prefix (the workspace is the namespace). Binaries take the package name.
- Pick a name in order:
  1. Implements a spec → spec name (`moqt`, `msf`).
  2. External ecosystem convention → follow it (`gst-plugin-moqt`).
  3. Otherwise → 1–2 kebab-case role words (`relay`, `broadcast`, `ingest-gateway`, `egress-gateway`).
- Abbreviate only if already used in code, flags, or env vars (`msf`, `vts`); otherwise spell out (`auth-token`).

### Draft-Governed Components

| Component | Description | Related Draft |
| --- | --- | --- |
| `moqt` | Core MoQT protocol | `docs/spec/draft-ietf-moq-transport-14.txt`; `docs/spec/draft-ietf-moq-transport-18.txt` (`modules/moqt/version/draft18`) |
| `relay` | MoQT relay server extending `moqt` | `docs/spec/draft-ietf-moq-transport-14.txt`, `docs/spec/draft-ietf-moq-transport-18.txt` (relay sections) |
| `crates/msf` | Object and catalog format over MoQT | `docs/spec/draft-ietf-moq-msf-02.txt`, `docs/spec/draft-ietf-moq-cmsf-01.txt` |
| `crates/mediapack` | Container mux/demux (MPEG-TS, FLV, fMP4, LOC), progressive MP4 index, H.264/AAC helpers; `moqt` feature maps LOC properties to MoQT extension headers | `docs/spec/draft-ietf-moq-loc-04.txt` (`loc` module only) |
| `crates/broadcast` | MSF broadcast writer/reader (`mediapack` ↔ catalog, LOC/CMAF tracks, media timeline, publish policy, track selection) for gateways, `recorder`, `robotics`, and SDKs; extends `msf` and `moqt` with original-publisher logic | `docs/spec/draft-ietf-moq-msf-02.txt` (§5 Catalog, §7 Media timeline, §11 Workflow), `docs/spec/draft-ietf-moq-cmsf-01.txt` (§3.2 switching sets) |
| `crates/robotics` | Robot teleoperation, cloud policies, and data collection (`state`, `control`, `episode`, `action` tracks; `Robot`/`Arbiter` dead-man arbitration; `Driver` writer); extends `broadcast` and `moqt` | `docs/spec/draft-ietf-moq-msf-02.txt` (§8 Event Timeline) |

All other crates under `services/`, `crates/`, `sdk/`, and `examples/` are application/integration components (see each crate's `Cargo.toml` `description` and `docs/architecture/<package_name>/`); draft lookup is normally not required.

### Architecture Documents
- Located at `docs/architecture/<package_name>/` (`<package_name>` = `Cargo.toml` `name`). Main file: `architecture.md` (`sdk.md` for SDKs, `browser-sdk.md` for `wasm`). ADR-only directories have no main doc.
- Read the architecture doc before structural changes (module layout, layering, task/channel topology).
- Update it in the same change when altering design intent, module boundaries, runtime flow, or key invariants.

## 3. Specifications
- For draft-governed components, treat **only** the listed `Related Draft` as authoritative unless explicitly asked otherwise.
- For other components, skip draft lookup unless spec alignment is explicitly requested.
- Search drafts by section heading or keyword; do not read entire drafts.
- Consult the draft before answering or coding when protocol details are unclear.
- Ask the user how far to implement RFC 2119 requirements (`MUST`, `SHOULD`, `MAY`) before proceeding.
- If still ambiguous after consulting the draft and this file, ask the user rather than guessing.

## 4. Coding Style
Read `.agents/rules/coding-style.md` before your first code edit if not already in context.

@.agents/rules/coding-style.md

## 5. Commands
- Build: `cargo build`
- Test: `cargo test` (run `cargo test -p <package_name>` after changes to verify no regressions)
- Lint (Rust): `cargo clippy --workspace --all-targets --all-features -- -D warnings && cargo fmt --all -- --check`
- Lint (Rust, wasm32): `cargo clippy -p wasm -p moqt -p broadcast -p telemetry -p telemetry-report -p mediapack -p msf -p noise-suppressor --target wasm32-unknown-unknown -- -D warnings`
- Lint (JavaScript): `npx --prefix examples/browser prettier --check "examples/browser/**/*.{js,jsx,ts,tsx,json,css,md}" "sdk/js/js/**/*.{js,ts,json,css,md}" --ignore-path .gitignore --ignore-path examples/browser/.prettierignore --ignore-path sdk/js/js/.prettierignore`
- Test (browser unit): `npm test --workspaces`
- Test (Python): `cd sdk/python && uv run pyright && uv run pytest` (and `uv run pytest` in `examples/python/<project>`)
- Wasm / JS SDK: `npm run wasm -w moq-wasm && npm run build -w moq-wasm`
- Console web: `npm --prefix services/console/web run format:check && npm --prefix services/console/web run lint && npm --prefix services/console/web run build`
- Relay: `cargo run --bin relay`
- Helm chart: `helm lint --strict deploy/helm/moq-wasm --set image.registry=registry.example/moq-wasm,image.tag=ci && helm lint --strict deploy/helm/moq-wasm --values deploy/helm/moq-wasm/ci/all-values.yaml`, then pipe `helm template` of each into `kubeconform -strict -` as the `helm` job in `.github/workflows/lint.yml` does
- Mutation test (branch diff): `git diff origin/master... > /tmp/pr.diff && cargo mutants --in-diff /tmp/pr.diff -p <package_name>`
- E2E tests: see `tests/README.md` (`./tests/<suite>/run.sh` for relay/service suites, `node tests/browser-e2e/run-*-e2e.mjs` for browser suites)

## 6. Testing Guidelines
Read `.agents/rules/testing.md` before your first code edit if not already in context.

@.agents/rules/testing.md

## 7. Logging
Always use `tracing` (`tracing::info!`, `tracing::debug!`, etc.).

| Level | Role | Examples |
| --- | --- | --- |
| TRACE | Raw network data (disabled in normal operation) | Raw stream bytes, QUIC frame events |
| DEBUG | Detailed state transitions for debugging | Parsed MoQT messages, stream open/close, state transitions |
| INFO | Production milestones | Connection open/close, subscribe/publish start/end, session lifecycle |
| WARN | Recoverable issues | Transient retry, unexpected non-fatal message, early peer stream close |
| ERROR | Fatal failures | Connection failed after retries, malformed/unknown MoQT message, auth/TLS failure |

### OTLP Rules (`INFO` and above)
Logs export over OTLP without inheriting span fields:
- **One event = one `INFO` line**: writing a request (`SUBSCRIBE`, `FETCH`, `PUBLISH`, …) and writing its response (`*_OK`, `*_ERROR`) are separate events. Intermediate steps, cleanup, and `Drop` are `DEBUG`.
- **Fixed message string**: pass every value as a structured field (`tracing::info!(%error, request_id, "SUBSCRIBE_ERROR received")`, never `"... {}"`).
- **Self-contained fields**: include the fields identifying the entity so the log is searchable without its span.

### Spans
- Long-lived spans (track, session) root their own trace and link to the starting request's span (child spans block parent trace export until closed).
- Relay request spans continue the client's trace when the request carries `TRACE_CONTEXT`.

### Field Vocabulary
Use only field names from this table; add new names here before using them:

| Field | Meaning |
| --- | --- |
| `session_id` | Session the event is about |
| `publisher_session_id` / `subscriber_session_id` | Both sessions of a track when both are involved |
| `session_peer` | `client` or `relay` |
| `app_id` | Application of the session's token |
| `expires_at` | Unix time a token expires |
| `client_id` | Browser page load ID sent with telemetry |
| `request_id` | Draft Request ID (not `subscribe_id`) |
| `message_type` | Control message type when not named in the message |
| `track_namespace` / `track_name` | Track identifier (not `track_key` or `namespace`) |
| `video_track_name` / `audio_track_name` | Video and audio track names of one source when both are logged |
| `track_namespace_prefix` | `SUBSCRIBE_NAMESPACE` prefix |
| `media_source` | Broadcast source in a browser, named by video track (`camera`, `screen`, …) |
| `ready_state` | `MediaStreamTrack.readyState` (`live` or `ended`) |
| `call_id` / `direction` / `call_end_reason` | SIP gateway call ID, `outbound`/`inbound`, and end reason (`hangup`, `timeout`, `limit`, `gateway`, or SIP status) |
| `sip_call_id` / `sip_status` | SIP dialog Call-ID and response status |
| `bot_id` / `bot_type` / `bot_state` | Bot ID, type (`recorder`, …), and reported state (`running`, `finished`, …) |
| `recording_id` / `stop_reason` | Recorder recording ID and why it stopped (`SIGTERM`, `bot-dispatcher`, a limit) |
| `file_path` / `object_key` | Local file path and object storage key |
| `track_alias` | Track alias on the session |
| `group_id` / `subgroup_id` / `object_id` | Object Group ID, Subgroup ID, and Object ID |
| `forward` | Forward State set by a message or held by a subscription |
| `new_group_request` | `NEW_GROUP_REQUEST` value: largest known Group ID + 1, or `0` |
| `supported_versions` / `selected_version` | Versions offered by `CLIENT_SETUP` and picked by `SERVER_SETUP` |
| `error` | Failure, formatted as `%error` or `?error` |
| `dropped_records` | Telemetry records evicted before they were reported |
| `memory_cache_bytes` | Summed in-memory payload bytes across cached tracks after an eviction pass |
| `is_relay` | Whether the token's app is a relay |
| `outcome` | Request result (`ok`, `rejected`, `timeout`, `failed`) or service call result (`relay.vts.verify`: `verified`/`unauthorized`/`unavailable`; `vts.request`: `verified`/`malformed_token`/`unknown_app`/`invalid_signature`) |
| `relay_hostname` | Relay host on every root span (carried on each stdout line) |
| `url` / `fallback_url` | Connection URL and `wss://` fallback URL |
| `retry_delay_ms` | Milliseconds before the next reconnect attempt |
| `http_status` | HTTP response status from a service the process calls |
| `encoding` | RTP encoding name of an RTSP or RTP stream (`H264`, `MPEG4-GENERIC`, …) |
| `profile_token` / `profile_name` | ONVIF media profile token and name |
| `soap_operation` / `ptz_command` | ONVIF SOAP operation and received PTZ command |
| `transport` | Opened transport: `QUIC`, `WebTransport`, or `WebSocket` |
| `remote_address` / `previous_remote_address` | Peer address (or SIP trunk TLS address) and the address replaced on migration |
| `duration_ms` | Milliseconds from writing a request to receiving its response |
| `timeout_ms` | Milliseconds the relay holds a `SUBSCRIBE` for a publisher: the requested `RENDEZVOUS_TIMEOUT` capped by the relay (draft-18 §10.2.6) |
| `wasm_load_wait_ms` | Milliseconds `MoqSession.connect` waited for wasm to load |
| `driver` | Namespace driving a robot relative to its room (`operators/<id>`, `bots/policy`); omitted when idle |
| `hold_reason` | Why a robot holds still: `stale` (no driver or no fresh action) or `session` (relay session ended) |
| `control_reason` | Robot `control` record reason: `action`, `left`, `stale`, or `episode` |
| `episode_id` | Robot's open episode ID |
| `loop_latency_ms` | `now − basis` of an applied robot action (ms from observation to arrival on robot clock) |
| `listen_address` | Bound address a listener listens on (`host:port`) |
| `listen_port` / `inner_listen_port` | Bound listening port, and the relay's inner QUIC listening port |
| `relay_id` | This relay's ID |
| `peer_relay_id` / `peer_relay_host` / `peer_relay_port` | Another relay's ID, host, and port (a session peer, an upstream relay, or a dialed relay) |
| `token_relay_id` | Relay ID named by `AUTH_RELAY_TOKEN` |
| `app_count` | Number of apps in the loaded registry |
| `rtmp_app` | RTMP application name |
| `publish_mode` | RTMP publish mode (`Live`, `Record`, `Append`) |
| `rtmp_message_type_id` / `payload_bytes` | RTMP message type ID and payload size in bytes of an unhandled message |
| `recording_content` | Broadcast content a recording selects (`Camera`, `ScreenShare`) |
| `file_paths` | Local file paths of a recording's segments |
| `video_codec` | Video codec identifier of a catalog track or RTMP stream |
| `width` / `height` | Video frame width and height in pixels of an ingested source |
| `rendition` / `renditions` | Rendition name, or every rendition name, of an ingested video source |
| `media_kind` | RTP media kind (`Video` or `Audio`) |
| `packet_count` / `discontinuity_count` | Transport packets received on a stream, and discontinuities observed |
| `rx_loss` / `rx_dropped` / `rx_retransmit` | SRT receiver packet counts: lost, dropped, and retransmitted |
| `sender_restarted` | Whether an RTP sender restarted with a new SSRC |
| `capture_origin_us` | Capture origin timestamp in microseconds of a recorded file |
| `subscription_expires` | `Expires` value from an upstream `SUBSCRIBE_OK` (`0` when absent) |
| `malformed_track` | Whether the upstream refusal was `MALFORMED_TRACK` |
| `unsubscribe_reason` | Why an upstream `UNSUBSCRIBE` was sent |
| `subscription_request_id` | Request ID of the subscription a `SUBSCRIBE_UPDATE` or joining `FETCH` targets |
| `upstream_request_id` | Request ID a publisher assigned to the relay's upstream `SUBSCRIBE` or `FETCH` |
| `upstream_relay_id` | Relay ID of the upstream publisher of a forwarded request |
| `current_delivery_control` / `requested_delivery_control` | Subscription delivery control before an update, and the one the update requests |
| `event_type` | `MoqtSessionEvent` kind of a `relay.session.event` span |
| `session_event` | Session event the relay does not handle, formatted as `?event` |
| `content_exists` | `Content Exists` parameter of a `PUBLISH` |
| `group_order` | `Group Order` of a `PUBLISH` or `SUBSCRIBE` |
| `filter_type` | `FilterType` of a `SUBSCRIBE` or `SUBSCRIBE_UPDATE` (`None` when unchanged) |
| `subscriber_priority` | `Subscriber Priority` of a `SUBSCRIBE` or `SUBSCRIBE_UPDATE` |
| `fetch_params` | `FetchParams` of a `FETCH` |
| `new_session_uri` | New Session URI sent in `GOAWAY` |
| `new_track_namespace_prefix` | New prefix requested by a `SUBSCRIBE_NAMESPACE` update |
| `interest` | `NamespaceInterest` of a `SUBSCRIBE_NAMESPACE` or update |
| `namespace_subscription` | `SUBSCRIBE_NAMESPACE` subscription state (interest, peer, forward) |
| `released_upstream_subscriptions` | Upstream subscriptions released when a downstream subscription ended |
| `stream_count` | `PUBLISH_DONE` Stream Count (streams opened, or 2^62-1 when unknown) |
| `route_key` | Route registry key of a namespace or track route |
| `table_name` | ClickHouse table name being created or rebuilt |
| `elapsed_ms` | Milliseconds an operation took |
| `otlp_metrics` / `otlp_logs` / `otlp_traces` | Whether OTLP metrics, logs, and traces export is configured |
| `token_verification` | Whether VTS token verification is configured |
| `client_sessions` / `relay_sessions` | Client and relay-peer session counts (at drain start) |
| `remaining_client_sessions` | Client sessions still connected when the drain timeout expired |
| `migration_target` | Migration target host in a drain (`""` when none) |
| `drain_timeout_secs` | Shutdown drain timeout in seconds |
| `track_count` | Number of tracks a departing upstream relay fed |
| `disk_cache_dir` / `disk_cache_max_bytes` | Disk cache directory and byte limit |
| `dropped_objects` | Objects left in memory because the disk cache write queue was full |
| `lagged_messages` | Broadcast messages skipped by a lagging receiver |
| `error_code` | MoQT request or termination error code |
| `error_reason` | Reason phrase sent with a MoQT error or rejection |
| `publish_done_status_code` | `PUBLISH_DONE` status code |
| `last_location` | Last `Location` of a range a `FETCH` reports as unknown |
| `http.request.method` / `url.path` / `http.response.status_code` | HTTP request method, path, and response status of a request span (OpenTelemetry semantic conventions) |

## 8. Git Conventions
- **Commits**: English, Conventional Commits `type(scope): description`.
  - Types: `feat`, `fix`, `refactor`, `test`, `docs`, `chore`, `ci`.
  - Scope: crate or component name (`moqt`, `relay`, `wasm`, `python`, `moq-wasm`, `broadcast`, `ingest-gateway`, `egress-gateway`, `msf`, `mediapack`, etc.).
  - One logical change per commit (if the message needs "and", split it).
  - Squash-merged commits on `master` take the Japanese PR title; branch commits stay English.
- **PRs**: Japanese title and body, following `.github/pull_request_template.md` and `.agents/skills/create-pull-request/SKILL.md`.
- **Public repo**: never reference private repos or internal trackers (URLs, repo names, issue/PR numbers) in code, docs, commits, or PRs. Link only from private to public.
- **SDK releases**:
  - Browser (`moq-wasm`): `.agents/skills/release-sdk/SKILL.md`
  - Python (`sdk/python`): `.agents/skills/release-python-sdk/SKILL.md`
  - Rust (`sdk/rust`): `.agents/skills/release-rust-sdk/SKILL.md`

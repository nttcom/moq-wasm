# Design: the Rust SDK `moq-wasm`

## Status
Accepted (2026-11-20)

## Scope
Single-dependency Rust SDK (`sdk/rust`, package `moq-wasm`, imported as `moq_wasm`) for external Rust applications (starting with remote-operated robots), released like the Python SDK ([`python/sdk.md`](../python/sdk.md)). Workspace services continue using `moqt` and `broadcast` directly.

Revises two decisions from [`moqt/sdk.md`](../moqt/sdk.md): the Rust entry point is `moq-wasm` (not `moqt`), and its release tag is `rust-sdk-v*` (not `rust-v*`).

## Context
[`moqt/sdk.md`](../moqt/sdk.md) exposed `moqt::client` as the core client, leaving media to `broadcast`. External Rust apps had to reimplement helpers already built into the Python SDK:

| Pattern | Python SDK | Rust without `moq-wasm` |
| --- | --- | --- |
| Token refresh | `connect(refresh_token=)` | Per-service or missing |
| End classification | `ConnectionLost`, `TokenExpired`, `SessionClosed` | `TransportClose` only |
| Namespace lifecycle | `AnnexBSplitter` | Splits an H.264/H.265 Annex B byte stream read in arbitrary chunks (an encoder's stdout) into the access units `push_video` takes; wraps `mediapack::elementary_stream::ElementaryStreamDemuxer` and leaves timing to the caller. |
| `watch_broadcasts` | Custom loops in `ingest-gateway` / `live-translate` |
| Catalog & track follow | `RemoteBroadcast.catalogs`, `Catalog.select`, `follow` | `CatalogReader` / `CommandSubscriber` per service |
| Media & event publishing | `add_media_source`, `EventTimeline` | Manual `BroadcastWriter` + `mediapack` events |

This media layer depends on `moqt`, `broadcast`, and `msf`, so it cannot live inside `moqt` (`broadcast` depends on `moqt`).

## Decision

### Crate Design & Layers
- **Package & naming**: `sdk/rust` is package `moq-wasm` (imported as `moq_wasm`), matching the repo and the browser/Python SDKs (no `-client`/`-rust` suffix; does not use WebAssembly). Native targets on Tokio only.
- **Single dependency**: Re-exports `moqt::client` plus the `moqt` types named in its signatures (`CertificateVerification`, `Version`, `FilterType`, `GroupOrder`, `Location`, `ExtensionHeaders`, `TransportClose`, `RequestErrorCode`, …) and nothing else from `moqt`, preventing version mismatches. `sdk/python` keeps `[lib] name = "moq_wasm"` with `doc = false` so workspace `cargo doc` produces one `moq_wasm`.

```toml
[dependencies]
moq-wasm = { git = "https://github.com/nttcom/moq-wasm", tag = "rust-sdk-v0.3.1" }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

```mermaid
flowchart TB
    subgraph moq_wasm["moq-wasm (sdk/rust)"]
        media["moq_wasm::media (create_broadcast, MediaSource, EventTimeline, watch_broadcasts, RemoteBroadcast, Catalog)"]
        e2ee["moq_wasm::e2ee (NamespaceKeys, KeyId, TrackBaseKey, KeyRotationNeeded)"]
        robotics["moq_wasm::robotics (run_robot, offer_actions)"]
        core["moq_wasm (connect, Session, moqt::client re-exports)"]
        telemetry["moq_wasm::telemetry (layer, Telemetry)"]
    end
    media --> core
    media --> e2ee
    e2ee --> broadcast["broadcast"]
    e2ee --> secure["secure-objects"]
    media --> broadcast["broadcast"]
    media --> msf["msf"]
    robotics --> core
    robotics --> rlib["robotics"]
    core --> moqt["moqt::client"]
    core --> telemetry
    telemetry --> report["telemetry-report"]
    broadcast --> moqt
```

Naming mirrors the Python SDK (`snake_case`).

### Core: `moq_wasm`

```rust
use moq_wasm::{ConnectOptions, RefreshToken, SessionEnd};

let session = moq_wasm::connect(
    "https://relay.example:4433",
    ConnectOptions {
        token: Some(jwt),
        refresh_token: Some(RefreshToken::new(|current| async move {
            my_app_server.later_token(&current).await
        })),
        ..Default::default()
    },
).await?;

let status = session.publish_track(&["anon", "robot-1"], "status", Default::default()).await?;
tokio::select! {
    result = work(&session, status) => result?,
    end = session.closed() => match end {
        SessionEnd::ConnectionLost(close) => tracing::warn!(?close, "relay lost"),
        SessionEnd::TokenExpired => tracing::warn!("token expired"),
        SessionEnd::Closed => {}
    },
}
```

**Connection & session**
- **`connect(url, ConnectOptions)`**: Accepts `token`, `refresh_token`, `certificate_verification`, and `versions` (default: draft-18, then draft-14).
- **`Session`**: Owns `moqt::client::Session` (via `Deref`, keeping all request methods without copying signatures) plus the token-refresh task. Provides its own `closed()` and `close()`. Refused requests return `RequestError` / `FetchError` (`publish_track`: `PublishTrackError`), and a FETCH response that cannot be read on returns `FetchReadError`, which names the reset code of a reset stream; other failures return `anyhow::Error`.
- **Range Filters** (draft-23 §3.3.2): the `moqt` types are re-exported as they are. `SubscribeOptions` / `GroupStartOptions::range_filters` and `Session::fetch_filtered` ask for them, `Subscription::update_range_filters` replaces the whole list, and a peer that allows none fails with `RequestFailure::RangeFiltersUnsupported`.
- **Raw tracks**: `publish_track` returns `TrackWriter`. With `PublishTrackOptions::on_demand`, `demand_change()` reports whether a subscription is in Forward State 1 (draft-18 §10.10; latest value, changes coalesced) so the app produces only while wanted; `end()` sends `PUBLISH_DONE` to every subscriber and a later `publish_track` of the same name makes the track subscribable again.
- **Reconnection & GOAWAY**: Handled by `moqt` up to 60 s ([`moqt/session-migration.md`](../moqt/session-migration.md)); SDK does not re-dial afterward.

**Lifecycle & logging**
- **Token refresh**: `moqt::client::Session::keep_token_fresh` with the caller's `RefreshToken` (`moqt::RefreshToken`, re-exported); the policy lives in `moqt::TokenKeeper` ([`moqt/architecture.md`](../moqt/architecture.md) "Token refresh"). The SDK session ends with `TokenExpired` once the keeper reports the token expired. New connections use the latest token.
- **`closed()`**: Resolves once with `ConnectionLost(TransportClose)`, `TokenExpired`, or `Closed`. Callers race their work against `closed()` with `tokio::select!`.
- **Logs**: Emits `tracing` events using `AGENTS.md` fields without installing a subscriber (no `init`/`on_log`/`on_span`); `moq_wasm::telemetry` forwards them to client telemetry (below).

### Client Telemetry: `moq_wasm::telemetry`

```rust
use tracing_subscriber::{Layer, filter::LevelFilter, layer::SubscriberExt, util::SubscriberInitExt};

let (telemetry_layer, telemetry) = moq_wasm::telemetry::layer(moq_wasm::telemetry::TelemetryOptions {
    url: "https://observability.example".to_string(),
    page: "my-robot".to_string(),
});
tracing_subscriber::registry()
    .with(tracing_subscriber::fmt::layer())
    .with(telemetry_layer.with_filter(LevelFilter::INFO))
    .init();
let session = moq_wasm::connect(url, options).await?;
session.scoped(work(&session)).await?;
telemetry.flush().await;
```

The Rust counterpart of the Python SDK's `init(telemetry=)` ([`python/sdk.md`](../python/sdk.md) "Logs and Spans"), posting to `observability`'s `/api/client-telemetry` ([`observability/architecture.md`](../observability/architecture.md) "Client Telemetry") with `service: "rust"`.
- **A layer, not `init`**: Rust apps install their own subscriber, so `layer(options)` returns a `tracing_subscriber::Layer` (events → logs at the levels the app filters it to; closed `INFO`+ spans via `telemetry-report`'s `SpanRecordLayer`) and a `Telemetry` owning the flush task. It also sets `moqt`'s spawn wrapper and trace-context provider/joiner (process-wide, first call wins), so requests carry `TRACE_CONTEXT`.
- **Session scopes**: Each `Session` binds a `telemetry_report` scope to its current token (followed across refreshes); `connect` runs in it, so the session's `moqt` tasks carry it, and `Session::scoped(future)` puts app work (and the `moqt` tasks it spawns) under it. Requests called directly on `Session` outside `scoped` and records outside any session go untokenized, e.g. an HTTP server's logs in a service holding one session per app token.
- **Stats**: `Telemetry::report_player_stats` and `report_publisher_stats` register a sampling closure with its session, `track_namespace` (joined with `/`) and `media_source`; each flush calls it once outside the registry lock and queues `PlayerStats` or `PublisherStats` under the session's latest token. Dropping the returned `StatsReport` unregisters it. A panicking closure is logged at `WARN` and unregistered without stopping the other samples. The registry is per `Telemetry`, not process-global, so separate instances and tests do not see each other's stats.
- **Reports**: Newest 100 logs + 100 stats + 100 publisher stats + 100 spans per token (max 64 tokens, the oldest evicted and counted), posted every 10 s and on `Telemetry::flush` (5 s timeout, failures dropped). Remembers up to 64 `401`-rejected tokens by SHA-256 digest and sends their later records untokenized. Dropping `Telemetry` stops the task without a final report (a spawned report would not outlive the runtime), so apps await `flush()` before exit. No `redact`.
- **Dependencies**: `telemetry-report` and `telemetry` (shared with the other SDKs), `tracing-subscriber`, `reqwest` (rustls), and `aws-lc-rs` (SHA-256), all already workspace dependencies.

### Media: `moq_wasm::media`

```rust
use moq_wasm::{Retention, media::{self, MediaSourceOptions, TrackQuery, WatchOptions}};

let builder = media::create_broadcast(&session, &["anon", "robot-1"]);
let status = builder.publish_track("status", Default::default()).await?;
let events = builder.event_timeline("events", Retention::For(Duration::from_secs(3600))).await?;
let broadcast = builder.announce().await?;
let camera = broadcast.add_media_source(MediaSourceOptions::new("camera"));

camera.configure_video("avc1.42e01f")?;
camera.push_video(annexb_access_unit, timestamp_micros)?;

media::watch_broadcasts(&session, &["anon", "operators"], WatchOptions::default(), |remote| async move {
    let mut catalogs = remote.catalogs().await?;
    while let Some(catalog) = catalogs.next().await? {
        let _track = catalog.select(&TrackQuery { role: Some("audio"), ..Default::default() });
    }
    Ok(())
}).await?;
broadcast.close().await?;
```

| Type / Function | Behavior |
| --- | --- |
| `create_broadcast` → `BroadcastBuilder` | Registers tracks (`publish_track`, `event_timeline`; rejects `publish: true`) **before** `announce()` returns `LocalBroadcast`, guaranteeing immediate `SUBSCRIBE`s find them. `with_keys(keys)` (call before registering tracks; returns `E2eeError::TracksRegistered` otherwise) encrypts every object and requires MoQT draft-18. `publish_track` returns `BroadcastTrackWriter`, routed through `broadcast::Broadcast::publish_track`. |
| `LocalBroadcast` | Adds later tracks and `MediaSource`s (`add_media_source`). `close()` (or `Drop` via spawned task) is `broadcast::Broadcast::close`: stops sources/renditions, sends the media they queued, ends their tracks and the catalog (`PUBLISH_DONE`), then withdraws the namespace (`PUBLISH_NAMESPACE_DONE`). `publish_track` returns `BroadcastTrackWriter` and encrypts when the broadcast has keys. |
| `EventTimeline` | Single-group MSF §8 incremental timeline backed by `Retention` (1-record-per-group robot tracks live in `robotics`), written through `Broadcast::publish_track` so timelines are encrypted with the broadcast's keys. |
| `MediaSource` | Shared `broadcast::MediaSource` wrapper (H.264/H.265/VP8/VP9/AV1, AAC/Opus, µs capture timestamps, renditions, `keyframe_request()`, `demand_change()`, `on_demand`, required `label` via `MediaSourceOptions::new`, `audio: None` for a video-only source without the catalog's `audio` placeholder, `audio_delivery: AudioDelivery::Datagram` for audio in datagrams that the catalog marks). `subscribed(kind)` / `unsubscribed(kind)` resolve once the relay holds a subscription to the video or audio, in either Forward State, or holds none, so an app can tell a track the relay dropped from one nobody wants. |
| `watch_broadcasts` | Spawns a Tokio task per matching broadcast under `prefix`, aborts on withdraw, restarts on re-announce only after the old handler has ended, logs `Err`, optional `empty_timeout`. Skips self-published namespaces via `client::Session::announces`, and namespaces with a field outside UTF-8 (logged at `DEBUG`). |
| `RemoteBroadcast` | Wraps `broadcast::following`: `catalogs()` (joining FETCH, skips older groups, fails on a catalog `Catalog::parse` refuses), `follow(name, FollowOptions)` (plain `SUBSCRIBE` from largest object to avoid `SUBSCRIBE_NAMESPACE` overlap draft-14 §9.28; 2 s default `delivery_timeout`, 1 s resubscribe), `event_timeline(name, EventTimelineOptions)` (joining FETCH, no default timeout, deduplicates on resubscribe). `with_keys(keys)` decrypts every object and requires MoQT draft-18 (`catalogs`, `follow` and `event_timeline` return `Result<_, E2eeError>`). `FollowedTrack` and `RemoteEventTimeline` are aliases of `broadcast::following::TrackFollower` and `EventTimelineFollower`. Dropping unsubscribes. |
| `loc_timestamp_micros` / `loc_timestamp_headers` | Read and write the LOC Timestamp property (draft-ietf-moq-loc-04 §2.3.1.1) as wall-clock µs since the Unix epoch, in the `ExtensionHeaders` of `follow` objects and `TrackWriter::write`; thin wrappers over `mediapack::loc`. A Timestamp in media time (with Timescale, §2.3.1.2) reads as `None`. |
| `NoiseSuppressor` | Re-exported `noise_suppressor::NoiseSuppressor` (RNNoise, [ADR](../decisions/nnnoiseless.md)) for the app's 48 kHz PCM before its own encoder; denoising is not a codec, so the no-codec policy holds. |
| `AudioFramer` / `AudioFrame` / `AudioFormat` | Cuts interleaved PCM pushed with its capture time into fixed-length frames timed from an anchor and the sample count, dropping the incomplete leftover and re-anchoring after a gap, slewing the anchor back at most 1% per push when capture runs early, with each frame's RMS LOC audio level; for apps that encode Opus themselves. |
| `Catalog` | `msf` catalog parsed with `parse` or built with `new(tracks)` (no `generatedAt`) and written with `to_bytes()` (e.g. a catalog listing another broadcast's tracks by `namespace`, MSF §5.2.2); `select(&TrackQuery)` (`role`, `packaging`, `codec` prefix, `BitratePreference::{Lowest, Highest}`), delegated to `broadcast::selection::select_track` with `TrackQuery`/`BitratePreference` re-exported from `broadcast::selection`; tracks re-exported as `CatalogTrack`. |

Deferred until requested: `BroadcastReader`, CMAF copies, server API, and codecs.

### End-to-End Encryption: `moq_wasm::e2ee`
Re-exports the key and error types apps need without depending on `broadcast` or `secure-objects`: `NamespaceKeys`, `KeyId`, `TrackBaseKey`, `CipherSuite`, `KeyError`, `FullTrackName`, `KeyRotationNeeded` and `E2eeError` (`BroadcastTrackWriter` is re-exported from `moq_wasm::media`). Keys are shared by cloning `NamespaceKeys`; rotate by calling `add_key` on every endpoint and then `set_send_key` on the sender. `NamespaceKeys::key_rotation_needed()` returns a `tokio::sync::broadcast::Receiver<KeyRotationNeeded>` that fires once per `(track, key_id)` at 75% of the AEAD encryption limit; `KeyRotationNeeded::namespace_fields()` and `track_name()` return its namespace fields and track name as text, replacing invalid UTF-8. E2EE requires MoQT draft-18: `with_keys` fails immediately with `E2eeError::UnsupportedMoqtVersion` on draft-14, and `BroadcastBuilder::with_keys` returns `E2eeError::TracksRegistered` once a track is registered. Undecryptable objects are discarded without resetting streams.

### Robotics & No-Codec Policy
- **No codec**: Packs encoded frames into LOC without encoding/decoding to avoid H.264 patent/license obligations ([`python/sdk.md`](../python/sdk.md) "No codec in the wheel"). Robots encode via hardware/GStreamer/FFmpeg (`gst-plugin-moqt` for GStreamer).
- **`moq_wasm::robotics`** (always compiled, not feature-gated): Wraps `crates/robotics` ([`robotics/architecture.md`](../robotics/architecture.md)):
  - Robot: `run_robot(session, broadcast, config)` on `<room>/robot` + re-exported `Robot`, `Command`, `HoldReason`, `ArbiterConfig`.
  - Policy driver: `offer_actions(broadcast)` + `Driver`, `State`, `decode_object`.
  - Uses core `PublishTrackOptions::priority` and `EventTimeline` / `RemoteBroadcast::event_timeline`.

### Release
No build artifacts; users depend directly on the git tag:
1. PRs add user-visible entries under `## リリースノート（Rust）` (never editing `sdk/rust/CHANGELOG.md` directly). A release PR collects them and bumps `sdk/rust/Cargo.toml` (`.agents/skills/release-rust-sdk/SKILL.md`).
2. Push tag `rust-sdk-v<version>` on the merge commit.
3. `.github/workflows/rust-sdk-release.yml` validates tag vs. version/changelog, runs `cargo update && cargo test -p moq-wasm` (uncommitted, simulating external git dependency resolution) on Linux x86_64, Linux aarch64, and macOS arm64.
4. Creates GitHub Release with the changelog section (not marked Latest).

Versions are `0.x` independent of other SDKs; minor versions may break API. See [`moqt/sdk.md`](../moqt/sdk.md) for why crates.io is deferred.

### Platforms, Docs & Consequences
- **Platforms & toolchain**: Linux x86_64, Linux aarch64 (Jetson / Raspberry Pi 64-bit), macOS arm64. Requires Rust ≥ 1.85 (edition 2024) and a C compiler/cross-toolchain for `aws-lc-sys` ([`decisions/aws-lc-rs.md`](../decisions/aws-lc-rs.md)).
- **Docs & examples**: `sdk/rust/README.md` is `#![doc = include_str!(...)]`; `examples/browser` `npm run docs` publishes `cargo doc -p moq-wasm --no-deps` to `examples/browser/public/docs/rust`; `examples/rust/moq-broadcast` and `examples/rust/moq-cli` build on this crate, with `moq-cli` also using `moq_wasm::telemetry`.
- **Consequences**: One dependency with full core/media/robotics helpers; trade-offs are maintaining `moqt::client` parity across Rust/Python, two `moq_wasm` targets in the workspace (`sdk/rust` lib vs `sdk/python` cdylib), and C toolchain requirement for `aws-lc-sys`.

### Alternatives Considered

| Alternative | Why rejected |
| --- | --- |
| `moqt` directly | Cannot depend on `broadcast`/`msf`; forces multi-crate tags and mismatched naming |
| Media layer inside `broadcast` | Still requires two crates and mixes session helpers into an original-publisher library |
| Wrap every `moqt::client` type | Duplicates an already SDK-shaped `0.x` surface |
| Role name (`client`) / suffix (`moq-wasm-rust`) | Forces dependency renaming or repeats Cargo context |
| `crates.io` | Locks name/versions pre-1.0 and forces publishing `moqt`, `broadcast`, `msf`, `mediapack` |

# Design: the Python SDK `moq-wasm`

## Status
Accepted (2026-11-13)

## Scope
Turns `sdk/python`'s native bindings ([`architecture.md`](architecture.md)) into a full bot SDK mirroring the browser SDK ([`wasm/browser-sdk.md`](../wasm/browser-sdk.md)):
- **Core** (`moq_wasm`): session lifecycle, token refresh, and typed request handles.
- **Media** (`moq_wasm.media`): MSF broadcast watching, catalog selection, publishing, and event timelines.
- **Codecs** (`moq_wasm.codecs`, `[codecs]` extra): PyAV Opus and video encoding/decoding.
- **Pipecat** (`moq_wasm.pipecat`, `[pipecat]` extra): `MoqWasmTransport` and `MoqWasmParticipantInput`.

## Context
Before the SDK, bots under `examples/python/` duplicated reconnection, token refresh, namespace watching, catalog joining FETCH, resubscription loops, event timelines, and pre-announce track registration. Pipecat's built-in `MOQTransport` uses `moq-rs`'s proprietary catalog and JSON formats, so it cannot interoperate with this relay or browser SDK.

**Jump to:** [Package](#package) · [Layers](#layers) · [Core](#core-moq_wasm) · [Logs & Spans](#logs-and-spans-moq_wasminit) · [Media](#media-moq_wasmmedia) · [Pipecat](#pipecat-moq_wasmpipecat) · [MediaBroadcast](#publishing-media-_nativemediabroadcast) · [No Codec](#no-codec-in-the-wheel) · [Alternatives](#consequences--alternatives)

## Decision

### Package
- **Distribution**: `moq-wasm` (imported as `moq_wasm`), matching the repository and browser/Rust SDKs (uses no WebAssembly; no `-python` suffix).
- **Layout**: Mixed maturin project—PyO3 module `moq_wasm._native` (`sdk/python/src`) plus pure Python (`sdk/python/python/moq_wasm/`) for asyncio cancellation, `async with`, and `TaskGroup`.
- **Extras**: Base package depends only on `_native`. `moq-wasm[codecs]` adds `av` (PyAV: Opus; H.264/VP8 encode; H.264/H.265/VP8/VP9/AV1 decode) + `numpy`. `moq-wasm[pipecat]` adds `pipecat-ai` + `[codecs]`.

**GitHub Release** (abi3 wheels for Python 3.11+ on Linux x86_64, Linux aarch64, macOS arm64, Windows x64; not marked Latest):
1. PRs add user-facing entries under `## リリースノート（Python）` (never editing `sdk/python/CHANGELOG.md` directly). The release PR collects them and bumps `[project] version` in `pyproject.toml` (`.agents/skills/release-sdk/SKILL.md`).
2. Push tag `python-sdk-v<version>` on the merge commit.
3. `.github/workflows/python-release.yml` validates tag vs. version/changelog and builds wheels natively per platform (`manylinux_2_28` image on Linux so GCC builds `aws-lc-sys` without zig; supports Debian 10 / Ubuntu 20.04+).
4. Runs binding tests against each wheel on Python 3.11 against a workspace relay + VTS, except on Windows where the tests' workspace binaries and Linux-container Redis are unavailable.
5. Publishes the GitHub Release with the four wheels (usable as a flat index by pip/uv). Workspace bots build from source by path.

### Layers

```mermaid
flowchart TB
    subgraph moq_wasm
        pipecat["moq_wasm.pipecat: MoqWasmTransport · MoqWasmParticipantInput"]
        codecs["moq_wasm.codecs: Opus/Video Encoder & Decoder · decode_pictures · follow_pictures (PyAV)"]
        media["moq_wasm.media: watch_broadcasts · RemoteBroadcast · create_broadcast · Catalog · EventTimeline · KeyRing"]
        core["moq_wasm: connect · Session · init"]
        native["moq_wasm._native (PyO3, sdk/python/src)"]
    end
    pipecat --> media --> core --> native
    pipecat --> codecs
```

Demo-specific helpers (`BotJob`, `BotDispatcher`, `serve_bot_job` in `moq-bot-job`, System One clients) stay in `examples/python/`.

### Core: `moq_wasm`

```python
async def work() -> None:
    async with asyncio.TaskGroup() as workers:
        workers.create_task(publish())
        workers.create_task(follow())

async with moq_wasm.connect(url, token=await dispatcher.token(), refresh_token=dispatcher.refresh) as session:
    await session.run(work())
```

#### Connection, Reconnection & Token Refresh
- **First connect**: Raises if transport or `CLIENT_SETUP` fails within `moqt`'s 30 s deadline (`SERVER_SETUP_TIMEOUT` / transport idle timeout).
- **Reconnection**: Owned by `moqt` ([`moqt/session-migration.md`](../moqt/session-migration.md)): follows GOAWAY and replaces unexpected drops (or `EXPIRED_AUTH_TOKEN` when `refresh_token` is supplied) with 0.5 s → 10 s backoff up to 60 s. Re-sends namespaces/subscriptions (resuming from next group start without gap fill) and preserves `OriginalPublisher`. After 60 s (or at `exp` without `refresh_token`), ends with `ConnectionLost`.
- **Token refresh (`refresh_token(current) -> new_token`)**:
  - Reads `app_id` and `exp`, triggers 5 min before `exp` (or halfway for shorter tokens), retries every 30 s (or half remaining time) until `exp`, and hands off via `_native.Session.refresh_token`.
  - Enforces a 30 s (or `exp`) deadline per call + handover in isolated tasks (cancelling slow cleanups without delaying retries or `TokenExpired`). Rejects mismatched `app_id`, non-increasing `exp`, or relay refusals (retaining last accepted token for retry while native session presents the latest token on reconnect). External cancellations of a shared future count as failed attempts and retry.

#### Session Lifetime, `run()` & Exceptions
- **Context management**: `async with connect(...)` closes on exit (re-entering an active result raises `RuntimeError`; awaiting twice opens independent sessions seeded with the latest token). `close()` cancels internal tasks (including in-flight refresh cleanups) and awaits native close; `close()` called from a refresh cleanup returns immediately to avoid deadlock.
- **`session.run(coro)`**: Cancels work on session end and raises `ConnectionLost` (with `CloseInfo`), `TokenExpired`, or `SessionClosed` (all subclass `SessionEnded`, not `RuntimeError`). Always awaits full work cleanup (even if the caller of `run()` is cancelled). Combine multiple workers inside `asyncio.TaskGroup` rather than `asyncio.gather` so all teardowns finish before `run()` returns.
- **Interpreter exit (`src/runtime.rs`)**: `_native`'s `atexit` hook waits for the running `while_attachable` calls and stops later ones, so no Tokio thread attaches to a finalized interpreter, which would crash the process. Native futures still pending never settle, and new async calls raise `RuntimeError`; this reaches daemon threads and the `atexit` hooks registered before `_native` was imported, which run after it. Every `Python::attach` on a Tokio thread goes through `while_attachable`.
- **Outcome preservation (`moq_wasm._ended.Ended`)**: Each session/writer/source records its first terminal outcome and re-raises a fresh copy per failed call (preventing unbounded traceback growth). Reads on `Subscription`, `Group`, and `Fetch` cancel pending native reads on session end (held weakly so dropped iterators collect cleanly).
- **Request errors**: Protocol refusals raise `RequestError` (subclass of `RuntimeError`, with `message_type`, draft-14 `code` / `RequestErrorCode`, or draft-18's `DUPLICATE_SUBSCRIPTION` 0x19, which draft-14 lacks; `reason`); `SUBSCRIBE_UPDATE`, `refresh_token`, and missing FETCH streams raise plain `RuntimeError`.
- **CPython 3.14 workaround (`moq_wasm._wait.wait`)**: Drops task references from pending futures on return/cancel (avoiding CPython 3.14.0–3.14.6 `asyncio.wait` leaks).

#### Requests, Ownership & Cancellation Safety
- **Request API** (snake_case mirror of `MoqSession`): `subscribe`, `subscribe_current_group`, `subscribe_group_start`, `fetch`, `track_status`, `watch_namespaces`, `publish_track` (`retention_seconds`, `publish`, `datagram`, `priority` default 128), `announce`, `transport_stats()`.
- **Track origin immutability**: Native `OriginalPublisher` pins a track's initial `retention_seconds` and refuses another, which the SDK raises as `ValueError`; `datagram` mode locks once any object is written. Media broadcasts verify compatible delivery/retention on `add_media_source`/`add_rendition` and enter, because the native origin reports a conflict only once the media broadcast registers the track.
- **Single owner per track & namespace**: `publish_track`, `announce`, and `LocalBroadcast` reject concurrent duplicate owners with `RuntimeError` until prior `close()`/withdrawal completes. Namespace lists are defensively copied (`name` is read-only).

**Cancellation-safe cleanup**
- Cancelled `subscribe*`, `watch_namespaces`, `publish_track`, or `announce` runs its native call to completion and immediately unsubscribes/ends/withdraws on accept (subsequent owners wait for cleanup).
- `TrackWriter`: serializes `write`/`write_group` (started sends finish even if caller is cancelled); `next_subscriber` accepts one waiter at a time (preserving arrivals on cancel); `registered()` surfaces registration failure; `close()` waits for pending send/registration and sends `PUBLISH_DONE`.
- `Subscription` / `Group` / `Fetch`: choose either object iteration or `groups()` (mixing or concurrent reads raise `RuntimeError`; `subscribe_current_group`/`subscribe_group_start` are object-only). Cancelled reads keep the native read pending so timeouts never drop objects. `close()` sends `UNSUBSCRIBE` in an independent future. `Object` exposes `group_id`, `subgroup_id`, `object_id`, `status`, `payload`, `extension_headers`, `timestamp_micros`.

### Logs and Spans: `moq_wasm.init`

```python
moq_wasm.init(
    log_level="info",
    on_log=on_log,
    on_span=on_span,
    telemetry=moq_wasm.TelemetryOptions(url="https://observability.example", page="my-bot"),
)
moq_wasm.report_log("warn", "my-bot", "room joined", room=room)
```

Process-wide (first `init` wins):
- **Python `logging`**: Native `tracing` events ≥ `log_level` emit under `moq_wasm.native.<module>` (with `TRACE = 5` and `record.moq_fields`).
- **GIL-free dispatch**: Tokio threads push to a 4,096-item ring queue (drops warn via `log records dropped`); a daemon thread drains to `logging`/`on_log`/`on_span` without holding the GIL while idle, stopping cleanly at interpreter exit.
- **Trace context & scopes**: `on_span` or `telemetry` enables `telemetry-report` spans and `TRACE_CONTEXT` propagation (`set_trace_context_provider`/`joiner`). Each session binds a `telemetry_report` scope (propagated across `executor::spawn`) mapping records to its latest token (records outside any session go untokenized).
- **`ClientTelemetry`**: Keeps newest 100 logs + 100 spans per token (max 64 tokens), flushes every 10 s via `urllib` on a background thread (`service: "python"`), drains ≤ 1.5 s + 2 s final POST at exit. Remembers up to 64 `401`-rejected tokens by SHA-256 digest (sending later records untokenized), deep-copies fields as JSON after `redact` (stringifying `NaN`/infinity/non-JSON keys). `report_log` bypasses `logging` and feeds `on_log`/`telemetry` only.

### Media: `moq_wasm.media`

| Primitive | Behavior |
| --- | --- |
| `create_broadcast(session, ns, *, keys=)` | `async with` registers synchronous pre-`await` `publish_track` / `event_timeline` declarations, then calls `announce()` (`PUBLISH_NAMESPACE`), withdrawing on exit. Refuses `publish=True`. If `announce()` fails, all tracks/sources raise that error on writes/waits and on normal block exit unless already raised. With `keys=key_ring`, encrypts every track (catalog, media, `publish_track`, `event_timeline`) through `broadcast::Broadcast` (`with_keys` / `publish_track`); requires MoQT draft-18. |
| `EventTimeline` | Single-group MSF §8 timeline: writes opening empty list on registration; `append` waits for registration + opening; failed/cancelled opening closes track cleanly. |
| `watch_broadcasts(session, prefix, handler, *, filter=, empty_timeout=, keys=)` | Spawns a task per accepted broadcast under `prefix`, cancels on withdraw, restarts after teardown finishes on re-announce, logs handler exceptions, awaits all handler teardowns on exit. Skips broadcasts published by the same session. `keys` is passed to each `RemoteBroadcast`. |
| `RemoteBroadcast` | `catalogs()` (joining FETCH, skips older groups persisted per instance, raises `RuntimeError` on a catalog `Catalog.parse` refuses); `follow(name)` (2 s default `delivery_timeout`, 1 s retry, `on_subscribed` errors abort and unsubscribe); `subscriptions(name)` (yields per-subscription owned iterators; `from_group_start=True` uses `subscribe_current_group`); `event_timeline(name)` (joining FETCH, no default timeout, deduplicates on retry). With `keys=key_ring`, subscriptions and FETCH decrypt in native Rust before yielding `Object`; requires MoQT draft-18. |
| `KeyRing` | End-to-end encryption key container over `broadcast::NamespaceKeys` (raw key bytes stay in Rust): `KeyRing.with_send_key(key_id, key)` / `KeyRing.receive_only()` (no public constructor), `add_key`, `set_send_key`, `remove_key`, and `on_key_rotation_needed(callback)` returning an unsubscribe callable; call it inside a running event loop (`RuntimeError` otherwise). Callbacks receive `KeyRotationNeeded(key_id, namespace, track_name)` once per track and key at 75% of the AEAD limit. Bad key length, unknown key ID, and removing the active send key raise `ValueError`. |
| `Following` (iterator type) | State-machine async iterator running in caller's task (no per-read task). Survives `asyncio.wait_for` timeouts without killing the iteration; rejects concurrent reads (`RuntimeError`); `aclose()` cancels active reader / waits for in-flight `SUBSCRIBE` + `UNSUBSCRIBE` (or schedules close if called from `on_subscribed`); GC finalizer unsubscribes unclosed iterators. |
| `Catalog` | Typed msf-02 catalog (`tracks: list[CatalogTrack]`, root `fields`); `select(...)` (codec prefix matching) calls `_native` (`broadcast::selection::select_track`); `init_data(track)` resolves a Base64 `inline` `initRef`. |

#### End-to-End Encryption: `moq_wasm.media.KeyRing`
`LocalBroadcast` / `create_broadcast` and `RemoteBroadcast` / `watch_broadcasts` take an optional `keys=KeyRing`; passing one on a non-draft-18 session fails immediately with `ValueError`. Rotate by calling `add_key(new_id, key)` on every endpoint before `set_send_key(new_id)` on the sender, then retire old keys with `remove_key(old_id)`. `on_key_rotation_needed(callback)` runs a background task over a native `KeyRotationWatch` inside the running event loop and returns a callable that cancels it; a callback that refers to the ring keeps it alive until that callable is called. Native subscriptions (`_native.Session.subscribe`, `subscribe_current_group`, `subscribe_group_start`, `fetch`) accept an optional native `KeyRing` and decrypt via `broadcast::TrackDecryption`, dropping undecryptable objects in the read loop and flattening decrypted LOC properties (`AUDIO_LEVEL`, `VIDEO_CONFIG`, `TIMESTAMP`) into `Object.extension_headers`; `codecs.py` reads the decrypted `VIDEO_CONFIG` unchanged. `TrackWriter.write(..., extension_headers=...)` accepts flat LOC properties so raw tracks can carry and encrypt them.

### Pipecat: `moq_wasm.pipecat`

`MoqWasmTransport(session, MoqWasmParams(...))` subclasses pipecat's `BaseTransport` (`input()`, `output()`, events `on_connected`, `on_disconnected`, `on_client_connected`, `on_client_disconnected`, `on_track_subscribed`, `on_error`, `on_room_empty`). Does not implement `MOQTransport`'s server mode or RTVI transcript stream. Params (and their dicts/lists) are defensively copied at init.

#### Lifecycle & Room Sharing
- Input and output share one room: first `StartFrame` opens broadcast + `watch_broadcasts`; last `EndFrame`/`CancelFrame`/`cleanup` tears down. Teardown waits for full namespace withdrawal before returning (and subsequent opens wait for prior teardown).
- **Single-run processors**: Each `input()`/`output()` serves one pipeline run (`cleanup` resets transport to allocate fresh processors; reusing a finished processor fails `setup` permanently). `StopFrame` pauses without cleanup (`StartFrame` resumes subscriptions and replaces media senders cleanly, restarting audio filters at the new sample rate).
- **Open failure**: Withdraws partial state, fires `on_error`, pushes permanent `ErrorFrame` (`force_treat_as_permanent`; build workers with `ProcessorUnusablePolicy.CANCEL` rather than pipecat's default `CONTINUE`). Failed tracks fire `on_error` and retry with 1 s → 30 s exponential backoff.
- **Peers**: Every broadcast 1 level under `room` is a participant (last element = `participant_id`). Transport's own broadcast (`[*room, participant_id]` or explicit `broadcast`, e.g., `[*room, "bots", "<type>"]`) is excluded. Room is watched even with no media inputs so presence and `empty_timeout` work.
- **Per-participant pipelines**: `MoqWasmParticipantInput(broadcast, MoqWasmInputParams(...))` runs an isolated input per speaker (required for single-speaker VAD and stateful `audio_in_filter`; `MoqWasmTransport` rejects `audio_in_filter` with `ValueError`). Reports failed tracks as non-fatal `ErrorFrame`s.
- **Finished tasks hold memory**: The traceback of a cancelled or failed `asyncio.Task` keeps the locals of its frames, such as a decoder, an encoder or the last picture. Code that has waited for a task drops its references to it at once, so a room, receiver or input the application still holds does not keep them alive.

#### Audio & Video Input
- **Audio in**: Picks lowest-bitrate Opus LOC track per participant, decodes in order (dropping older out-of-order groups, resetting decoder on gaps/resubscribe/sample-rate change), resamples to pipeline rate and `audio_in_channels` (mono default—Silero/Smart Turn require mono at pipeline sample rate), emits `UserAudioRawFrame(user_id=participant_id)`. Honors `audio_in_stream_on_start=False` until `InputTransportStartAudioStreamingFrame`.
- **Skipped silence**: a browser microphone with `skipSilence` sends a 1-byte Opus DTX packet every 400 ms of silence and nothing between ([`wasm/browser-sdk.md`](../wasm/browser-sdk.md) "無音の省略"). A voice activity detector ends a turn from the silence it is given, so `_receive_audio` passes zeros on in steps of 20 ms as the time is captured, never ahead of it, and what is left up to the next object's capture time once that arrives. It stops 1 s after the last DTX packet (microphone gone, or two packets lost). `codecs.OpusDecoder` itself fills nothing: a caller that reads objects directly handles the gaps by `timestamp_micros`.
- **Video in**: `"camera"` picks lowest-bitrate PyAV-decodable LOC video (or `video_in_track` callback); other source names match track name directly. Uses `follow_pictures` (`decode_pictures` per subscription, `from_group_start=True`, catalog `init_data` as fallback Video Config) emitting RGB `UserImageRawFrame` with `transport_source` and `metadata["location"]`. Samples at configured `framerate` (50 ms jitter tolerance, matching pipecat's sampler) or `on_request_only`; supports `capture_participant_video` and `release_participant_video` (awaits `UNSUBSCRIBE` completion; used by PTZ tracking).
- **Image requests (`UserImageRequestFrame`)**: Activates source on demand if inactive; answered only by a picture strictly newer than `SUBSCRIBE_OK`'s `largest` and all prior seen locations of that subscription (filtering replayed/delayed/B-frame-older frames). Unanswerable or > 5 s timed-out requests invoke `result_callback({"error": ...})` (serialized safely against releases and teardowns).
- **Multi-transport pipelines**: Inputs without video forward `UserImageRequestFrame` upstream; outputs act only on default `transport_destination`, forwarding frames/controls for other destinations untouched.

#### Data Tracks & Audio/Video Output
- **Data tracks**: `data_in_tracks` emit `InputTransportMessageFrame(MoqWasmTrackMessage)` (dropped while paused by `StopFrame`). `OutputTransportMessageFrame` carrying `MoqWasmTrackObject` (`data_out_tracks`) or `MoqWasmEventRecord` (`event_timelines_out`) writes immediately in frame order (bypassing audio/PTS pacing so untimed/timed records never reorder); unknown message types pass through normally.
- **Audio out**: Copies and resamples `OutputAudioRawFrame` (16-bit mono/stereo PCM; rejects >2 ch, stereo + `SoundfileMixer`, non-positive `audio_out_10ms_chunks`, rate < 100 Hz) into a continuous stream, encodes Opus (pacing ≤ 100 ms ahead of wall clock so interruptions cut off unsent speech). Interruptions drop interruptible buffered/queued audio while preserving uninterruptible speech (flushed padded before subsequent interruptible speech). `TTSStoppedFrame`, `BotStoppedSpeakingFrame`, `EndFrame`, `StopFrame`, and `PipelineFlushFrame` flush trailing samples padded with silence. `TTSStoppedFrame`, `BotStoppedSpeakingFrame`, `EndFrame`, `StopFrame`, `PipelineFlushFrame`, and interruptions also close the open audio-only group with an End of Group status object (`MediaSource.end_audio_group`), so the next speech starts a new group; audio groups still rotate every 1 s while speech continues. Every published audio object carries its LOC Audio Level (draft-ietf-moq-loc-04 §2.3.3.2): `level` from 0 to 127 (-dBov) and voice activity up to level 50, measured over all channels from the 20 ms of PCM the packet decodes to (the encoder's lookahead leads the first packet with silence, later packets start with the previous frame's last lookahead samples, and the flush packet ends with silence); the browser SDK instead reads channel 0 of each 10 ms chunk and keeps the louder level.

**Video out** (copies/validates `OutputImageRawFrame` and `SpriteFrame` before queueing; `H264` default or `VP8`, keyframe every 2 s + on `MediaSource.keyframe_request`):
- Live queue bounded at 2 s (drops oldest interruptible first on overflow, emitting non-fatal `ErrorFrame`).
- `sync_with_audio` pictures write off the audio task at the exact audio-clock end of preceding speech (bounded at 2 s; `EndFrame`/`StopFrame`/flush wait ≤ 3 s).
- `AssistantImageRawFrame` writes behind preceding audio and forwards to assistant context only once drawn (preserving still-frame ordering and interruption semantics).
- pipecat shows a sprite or a synchronized picture by making it the pictures its video sender cycles, which a live sender does not read. With live video, the output queues a sprite's pictures on the live queue one after the other, each as interruptible as the sprite; an assistant image inside a sprite stays out of the assistant's context, as pipecat passes on no picture of a sprite.
- A synchronized picture is queued behind the audio chunks as a `_SyncedPicture`, which notes how much earlier speech the resampler and pipecat's unfinished last chunk still hold. When pipecat's sender reaches it, `write_transport_frame` has it written at the timestamp where that speech ends.
- Non-fatal write errors emit `ErrorFrame` and continue; permanent media-source publish failure marks output unusable (unless data tracks remain active).

#### Codecs (`moq_wasm.codecs`)
- Software PyAV decoders (`dav1d` single-threaded for AV1 to avoid GIL deadlock on mid-group drop, falling back to `libaom`; FFmpeg HW-only AV1 excluded; other codecs keep multi-threading).
- `decode_pictures` / `follow_pictures`: Decodes in worker threads (surviving cancelled reads; `aclose()` returns once the step in flight finishes), tracks up to 4 concurrent interleaved groups (flushing B-frames on End of Group, eviction, or end; `follow_pictures` reads End of Group through `Subscription.with_end_of_group()`, as `end_of_group=True` on `follow()` / `subscriptions()` does), fails track after 3 consecutive refusals in a keyframe-joined group.
- **H.264/H.265 framing & LOC Video Config (§2.1.3–2.1.4, §2.3.2.1)**: Auto-detects Annex-B start codes vs. 4-byte length prefixes (rewriting in-band SPS `avc3`/`hev1` to start codes; skipping unreadable pre-config objects with warning). Inherits LOC Video Config across groups (holding out-of-order groups up to `MAX_HELD_OBJECTS`/`MAX_HELD_BYTES`, provisionally re-decoding if an open earlier group updates config, and carrying latest config across resubscriptions in `follow_pictures.config`).
- **LOC Audio Level (§2.3.3.2)**: `AudioLevel` holds the level (RMS in -dBov rounded to the nearest level, clamped to 0–127, voice activity up to level 50) measured over all channels of a 20 ms frame; `OpusEncoder.encode_with_level` / `finish_with_level` pair each packet, including the encoder-delay flush packet, with the level of the 20 ms of PCM it decodes to, while `encode` / `finish` return the packets alone.

#### Workspace Bots Built on `moq_wasm.pipecat`
- **Camera detection**: `MoqWasmTransport` reading `prompt` (`data_in_tracks`), issuing up to 8 concurrent `UserImageRequestFrame`s, writing verdicts to `event_timelines_out`.
- **Meeting transcriber**: Per-participant `MoqWasmParticipantInput` pipelines publishing `{root}/{room}/bots/transcriber`.
- **PTZ tracking**: Two transports in one pipeline (viewer room + `ingest-gateway pull` room), dynamically capturing/releasing profiles via `release_participant_video`.
- **Chat moderation**: Data-only `MoqWasmTransport` reading `chat` and appending verdicts to `event_timelines_out`.

### Publishing Media: `_native.MediaBroadcast`

```python
async with create_broadcast(session, [*room, "bot"]) as bot:
    status = bot.publish_track("status")
    media = bot.add_media_source(video="video", audio="audio", label="bot")
    media.configure_video("avc1.42e01f")
    media.configure_audio("opus", sample_rate=48000, channels=1)
    await bot.published()
    media.push_video(annexb, timestamp_micros)
    media.push_audio(packet, timestamp_micros)
    await media.keyframe_request()
```

- Shares `crates/broadcast` (`Broadcast::new` on the session, or `Broadcast::with_keys` when `keys` are passed, whose handler runs ahead of the shared `OriginalPublisher` in the event loop). Raw `publish_track`/`event_timeline` tracks remain unlisted in the catalog; all broadcast tracks (catalog, video, audio, `<video>_timeline`, renditions, `_cmaf` siblings, default `chat`, and the `audio` placeholder for a source whose audio is named `audio`) participate in single-owner enforcement (read-only names). `MediaBroadcast.publish_track` registers raw tracks on the same broadcast so they encrypt with its keys.
- Uses `MediaBroadcast.announce` (single namespace announcement). Leaving withdraws the broadcast's announcement through `Broadcast::close`, which ends the sources' tracks after queued media (`PUBLISH_DONE`), then the rest and the catalog, then withdraws the namespace and removes the broadcast's handler; dropping the last `Broadcast` clone stops `CatalogRefreshTask`. Invalid options raise `ValueError`/`TypeError` upfront before native construction.
- `push_video` / `push_audio` return `bool` (`False` if dropped pre-publish, post-close, non-picture AU, or bounded-queue overflow; raises `RuntimeError` permanently on live native publish failure).
- `end_audio_group()` queues an End of Group status object after the audio pushed before it (`bool`, as `push_audio`); the next audio starts a new group. It does nothing while the source follows video groups or has no audio track or open audio group, requires `configure_audio()` for a source with audio, and raises `RuntimeError` after publishing stops or broadcast close.
- `add_media_source(audio=None)` adds a video-only source: it claims no audio track, and `configure_audio` raises `ValueError`. A source whose `audio` has another name claims no `audio` placeholder either.
- `add_rendition(name, label, bitrate)` returns a `Rendition` object (supports multi-codec `altGroup` e.g. VP8 alongside H.264). `cmaf=True` enables `_cmaf` siblings; `on_demand=True` (default) exposes `await media.demand_change() -> Demand(track_name, wanted)` (coalesced to 1 unread per track); `await media.remove_track("video" | "audio")` runs to completion even if cancelled. `audio_delivery="datagram"` sends the audio in datagrams and marks it in the catalog (`io.skyway.research.moqt.datagram`); `follow` reads it object by object.

### No Codec in the Wheel
The `moq-wasm` wheel ships only MIT/permissive code with zero codecs (packing already-encoded frames into LOC). Codecs come from PyAV on PyPI via `[codecs]` / `[pipecat]`, keeping GPL (`libx264`/`libx265`) and H.264 patent obligations out of this repository's release artifacts. The wheel does carry `_native.NoiseSuppressor` (`crates/noise-suppressor`, RNNoise, BSD-3-Clause; [ADR](../decisions/nnnoiseless.md)), which `OpusEncoder(noise_suppression=True)` runs on the 48 kHz PCM before encoding: it is no codec.

## Consequences & Alternatives

### Consequences
- **Positive**: Bots focus on pipeline/app logic; pipecat pipelines interoperate with this relay/browser SDK by swapping one transport; Python and browser share `crates/broadcast`.
- **Negative**: Outages > 60 s end the session and room; `[pipecat]` tracks pipecat's minor-version transport API.

### Alternatives Considered
- **Write SDK in Rust/PyO3**: Awkward asyncio `TaskGroup`/cancellation across FFI; pipecat still requires Python subclasses.
- **Name package `moq-wasm-python`**: Redundant for pip/uv; GitHub Release tags distinguish languages.
- **Single-peer transport like `MOQTransport`**: Every workspace bot serves multi-participant rooms.
- **Infinite SDK-level reconnect after native 60 s**: Retries forever when no page waits, duplicates native carryover, and diverges from browser SDK.
- **Keep helpers in `examples/python/moq-system-one-bot`**: Unusable by external bots and `moq_wasm.pipecat`.

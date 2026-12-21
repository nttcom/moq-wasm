# `broadcast` Architecture

## Status
Living document. Update alongside any change to track layout, publishing flow, or invariants.

## Scope
`crates/broadcast` converts `mediapack::MediaEvent`s into an MSF broadcast (draft-ietf-moq-msf-02 §11.3, §11.4)—catalog, LOC and CMAF tracks, media timeline, and 60 s FETCH cache—and reads broadcasts back into `MediaEvent`s for `egress-gateway` and `sip-gateway`.

Used by `ingest-gateway`, `gst-plugin-moqt`, `recorder`, `robotics`, `sdk/js` (Live Viewer MP4 publisher & browser SDK), `sdk/python`, and `sdk/rust` (`moq-wasm`). Runs on native (`NATIVE`) and `wasm32` (`BROWSER`) by routing all tasks, timers, and clocks through `moqt::executor`. Track layout summary: [`crates/broadcast/README.md`](../../../crates/broadcast/README.md).

## Core Types & Pipeline

```mermaid
flowchart LR
    Events["mediapack::MediaEvent"] --> Writer["BroadcastWriter (non-blocking queue)"]
    Rend["RenditionTrack (transcoded renditions)"] --> B["Broadcast (1 namespace + catalog)"]
    Writer --> B
    B --> OriginalPublisher["moqt::OriginalPublisher (60 s FETCH cache + numbering)"]
    OriginalPublisher --> Session["moqt::client::Session (1 handler per Broadcast)"]
    Session --> Relay["MoQT Relay"]
```

- **`Broadcast`**: One namespace on a caller's `moqt::client::Session`. Answers its tracks' requests through its own session handler, announces the namespace, owns catalog metadata and its refresh, and sends track objects. Exposes the session's transport stats and its stream ledger (ingest-gateway stats panel). Its state (catalog metadata, declared and published tracks, the subscriber signal, closed and disconnected flags) is one `NamespaceState` behind one lock, shared by its handler and its catalog refresh; sends run after the lock is released.
- **`BroadcastWriter`**: Consumes `MediaEvent`s behind a bounded queue that never blocks the media source (returns `PushOutcome::Dropped` when the relay lags). Default tracks are `video` and `audio`; `ingest-gateway pull` runs one writer per profile via `SourceTracks` (`video/profile_N`, `audio/profile_N`).
- **`RenditionTrack`**: Publishes one transcoded rendition aligned to its writer's source video groups.
- **Namespace text form** (`namespace_path.rs`): `CatalogReader::open_with_subscriber`, `BroadcastReader::run` and the recorder name a namespace by its fields joined with `/` (`%25` and `%2F` escape `%` and `/` inside a field). `join_namespace` and `parse_namespace_path` convert it to and from `moqt::TrackNamespace`; a namespace with a field outside UTF-8 has no text form.
- **Event timelines & chat**: `Broadcast::offer_event_timeline` registers arbitrary MSF §8 timelines (e.g., robotics) with custom Publisher Priority and retention (re-offering replaces by name in `CatalogMetadata`), written via `Broadcast::send_object` or `Broadcast::publish_track` with the same retention. Chat is an offered timeline at media/catalog priority; default broadcasts list chat (and the pre-AAC `audio` placeholder while the default `video`'s source names its audio `audio`: `SourceTracks::audio`/`MediaSourceConfig::audio` is `Some("audio")`) only while a default track exists unless `Broadcast::offer_chat` is called explicitly.

### Module Map
One row per module declared in `crates/broadcast/src/lib.rs`.

| Module | Responsibility | Section |
| --- | --- | --- |
| `broadcast` (`broadcast.rs`) | `Broadcast` (clone-shared `Lifecycle`, `close`, offers, `remove_track`), `SourceTracks`, catalog metadata types, and `build_catalog` (LOC/CMAF siblings, alt/render groups, estimates, media timelines, chat). | [Core Types & Pipeline](#core-types--pipeline), [Publishing, Removal & Teardown](#publishing-removal--teardown), [Track Formats (LOC & CMAF)](#track-formats-loc--cmaf) |
| `catalog_reader` (`catalog_reader.rs`) | `CatalogReader`: opens `catalog` with a joining `FETCH` (`subscribe_current_group`), yields catalogs and `next_selection`, unsubscribes on `into_subscriber` or drop. | [Reading a Broadcast](#reading-a-broadcast) |
| `cmaf_video` (`cmaf_video.rs`) | `CmafVideo`: wraps `Fmp4TrackMuxer` for a video track's `_cmaf` sibling, holding one frame until the next gives its duration and tagging fragments with their `GroupBoundary`. | [CMAF Siblings (draft-ietf-moq-cmsf-01)](#cmaf-siblings-draft-ietf-moq-cmsf-01) |
| `e2ee` (`e2ee.rs`) | `NamespaceKeys` (shared keys, persistent `KeyUsage`, rotation signal), `TrackDecryption`, `E2eeError`, and `BroadcastTrackWriter` (encrypted track writes with group rollover). | [End-to-End Encryption (E2EE)](#end-to-end-encryption-e2ee) |
| `following` (`following.rs`) | SDK remote-broadcast streams: `TrackFollower` (`TrackStart`, `RESUBSCRIBE_DELAY`), `CatalogStream`, and `EventTimelineFollower`. | [Reading a Broadcast](#reading-a-broadcast) |
| `group_alignment` (`group_alignment.rs`) | `GroupAlignment` (wall-clock-seeded group IDs by keyframe presentation time, remembering 64 keyframes, lookup helpers) and `StartedGroups` (monotonic `GroupBoundary`). | [Group Alignment](#group-alignment) |
| `media_source` (`media_source.rs`, `media_source/`) | `MediaSource`/`MediaSourceConfig` (LOC demuxing, `SourceEnding` teardown), `MediaRendition`, `DemandChanges` unread-state queue, and `RenditionTask` (300-slot command channel, 4 config-reserved slots). | [Media Sources of the SDKs](#media-sources-of-the-sdks) |
| `media_timeline` (`media_timeline.rs`) | `MediaTimeline`: appends `[pts_ms, [group_id, 0], encoded_at_ms]` records, evicts records older than 60 s of retention, serializes to JSON. | [Media Timeline (draft-ietf-moq-msf-02 §7)](#media-timeline-draft-ietf-moq-msf-02-7) |
| `namespace_path` (`namespace_path.rs`) | `join_namespace` and `parse_namespace_path`: the `/`-joined namespace text form with `%25`/`%2F` escaping. | [Core Types & Pipeline](#core-types--pipeline) |
| `publish_queue` (`publish_queue.rs`) | `PublishQueue`/`QueueConsumer`: bounded 2,310-slot queue (8 reserved for configs), video drop until a keyframe fits, `keyframe_requests` notification, `PushOutcome`, ordered track removals. | [Core Types & Pipeline](#core-types--pipeline), [Group Alignment](#group-alignment) |
| `reader` (`reader.rs`, `reader/`) | `BroadcastReader` and `TrackReceiveTask`: subscribes selected video (`NextGroupStart`, `NEW_GROUP_REQUEST = 0`) and audio (`LargestObject`), demuxes LOC objects into one `MediaEvent` channel from a shared `StartPoint`. | [Reading a Broadcast](#reading-a-broadcast) |
| `relay_connection` (`relay_connection.rs`, `relay_connection/`) | `ConnectedRelay`/`BroadcastContext`/`NamespaceState`: session `EventHandler`, `OriginalPublisher` track registration, announce, sends, removals, teardown; `CatalogTrack` sends and ends the catalog and `CatalogRefreshTask` resends it at most 30 s apart and after `moved_past`. | [Core Types & Pipeline](#core-types--pipeline), [Sharing a Session](#sharing-a-session), [Relay Switchover](#relay-switchover) |
| `rendition_track` (`rendition_track.rs`) | `RenditionTrack`/`RenditionConfig`/`RenditionKeyframes`: writes one rendition track (LOC and optional CMAF) in its source's group IDs (`FollowSource` or `SameFrames`) with its own catalog entry; `finish` flushes held CMAF frames. | [Core Types & Pipeline](#core-types--pipeline), [Group Alignment](#group-alignment), [CMAF Siblings (draft-ietf-moq-cmsf-01)](#cmaf-siblings-draft-ietf-moq-cmsf-01) |
| `selection` (`selection.rs`) | `select_tracks`/`TrackChoice` (source, video, audio selection with codec and AAC init-data checks), `select_track`/`TrackQuery` (SDK catalog query), and source, timeline, and track-keeps helpers. | [Reading a Broadcast](#reading-a-broadcast) |
| `stream_ledger` (`stream_ledger.rs`) | `StreamLedger`/`StreamRecord`: per-track group stream records (open/finish times, bytes, object send times) kept 5 s after finish, returned by `Broadcast::streams`. | [Core Types & Pipeline](#core-types--pipeline) |
| `track_publisher` (`track_publisher.rs`) | `TrackPublisher`/`SharedTiming`: publish-task actor muxing video/audio LOC and CMAF, scheduling audio groups, recording the media timeline, and updating the catalog. | [Core Types & Pipeline](#core-types--pipeline), [CMAF Siblings (draft-ietf-moq-cmsf-01)](#cmaf-siblings-draft-ietf-moq-cmsf-01), [Group Alignment](#group-alignment), [Media Timeline (draft-ietf-moq-msf-02 §7)](#media-timeline-draft-ietf-moq-msf-02-7) |
| `writer` (`writer.rs`) | `BroadcastWriter`: non-blocking `push`/`push_arrived` (capture origin, keyframe alignment before queueing), spawns the `broadcast-publish` task over `PublishQueue`, and queues `remove_track` after prior media. | [Core Types & Pipeline](#core-types--pipeline), [Group Alignment](#group-alignment) |

## Publishing, Removal & Teardown

- **Eager `PUBLISH` vs. on-demand CMAF**: Every cataloged track **except** CMAF is published via `PUBLISH` (draft-14 §9.13) before the catalog naming it is sent, so the relay caches it from object 0. CMAF tracks transmit only while subscribed so uplinks do not carry duplicate packagings when nobody watches CMAF. A `SUBSCRIBE` for any cataloged track is served, so a relay that unsubscribed from a `PUBLISH` gets the track again by subscribing.
- **Lazy startup (`PUBLISH_NAMESPACE`)**: Sent so relays can route cascaded `SUBSCRIBE`s and accept catalog `SUBSCRIBE`s immediately. `Broadcast::wait_for_subscriber` resolves on the first accepted `SUBSCRIBE` (e.g., lazy ONVIF camera pull); `Broadcast::declare_tracks` allows pre-catalog direct `SUBSCRIBE`s (e.g., tracking bots). Removed/known-absent tracks answer `TRACK_DOES_NOT_EXIST`.
- **Track removal (`remove_track`)**: Sends the updated catalog *first*, then ends removed tracks (including CMAF siblings, orphaned timelines, and—on the last default track—audio placeholder and unoffered chat) with `PUBLISH_DONE` via `OriginalPublisher::end_track`. `OriginalPublisher` retains group numbering so re-added tracks never reuse locations. `BroadcastWriter::remove_track` queues after prior media so pending configs cannot resurrect the track.
- **Origin registration**: Each track registers in the session's shared `OriginalPublisher`, kept for FETCH for 60 s (catalog: `Retention::NewestOnly`; offered event timelines: the retention they were offered with), and each track the broadcast writes states its delivery once, before its first object: datagrams for an audio track whose catalog entry has `AudioDelivery::Datagram` (`ConnectedRelay::origin_track` reads it from `CatalogMetadata`, so the catalog and the wire cannot disagree), subgroup streams for every other track. A track a `client::Session` on the same origin registered under the same name with another retention, or sent datagrams on, fails with `PublishTrackError::OtherRetention` / `OtherDelivery`.
- **Broadcast teardown (§11.4)**: `Broadcast::close` is the one teardown. From the call on, a flag its clones share refuses `announce`, `declare_tracks`, the offers, and every source's configurations and pushes (`MediaSourceError::Stopped`); `Broadcast::closed` resolves. A later call awaits the first close and returns its failure too. It first ends each live `MediaSource` (each registers itself at `MediaSource::new`, replacing a live source with the same `video` name; a dropped one is left to the next step): it withdraws the source's `PUBLISH`es still awaiting the relay's answer via `OriginalPublisher::withdraw_publish`, so a task blocked on one fails instead of hanging, then removes video, renditions, audio after the media queued before and stops rendition tasks; a track whose publish task stopped is removed directly from `Broadcast`. Then it marks the `NamespaceState` closed (later additions and sends fail, writer tasks drop what is still queued without logging an error), sends `PUBLISH_DONE` for every other track the catalog lists, declared, or sent `PUBLISH` for, clears the catalog and ends the catalog track (`CatalogTrack::end`), waits for the answer to an announce still running (a dropped source's publish task may start one), sends `PUBLISH_NAMESPACE_DONE` unless the session already withdrew the namespace, and removes the handler. (`isComplete` catalog update is not sent.)

## Track Formats (LOC & CMAF)

### LOC Tracks (draft-ietf-moq-loc-04)
- **Payloads**: Raw codec bitstreams—H.264/H.265 (Annex-B, in-band parameter sets), VP8/VP9 frames, AV1 temporal units, raw AAC, G.711 A-law, Opus, MP3.
- **Extension headers**: Capture timestamp in `0x10` (Unix µs, no Timescale), anchored at the arrival time passed with the first sample to `BroadcastWriter::push_arrived` (`push` passes the wall clock) + PTS delta (so connect latency never shifts timestamps forward). Audio level (if measured) in `0x0C` (§2.3.3.2).

**Catalog metadata (`msf-02` §5.1.7, §5.2.4.1, §5.2.14)**
- **Init data**: Base64-encoded in `initDataList` keyed by track name (`initRef`) for AAC `AudioSpecificConfig`; A-law/Opus/MP3 need only codec, sample rate, and channels.
- **Video codec**: WebCodecs string from bitstream (VP9 infers lowest fitting level, matching `vpcC`).
- **Still frame repeat**: `SourceTracks::video_still_frame_repeat` is listed on the source's video tracks (renditions and CMAF siblings included) as `io.skyway.research.moqt.stillFrameRepeat` (ms), a producer-added field (§5) for a source that repeats a still picture.
- **Datagram audio**: `SourceTracks::audio_delivery` (`MediaSourceConfig::audio_delivery`) of `AudioDelivery::Datagram` sends each audio object in its own datagram (draft-14 §10.3) with the same groups and LOC properties, so a lost packet holds up nothing behind it. The audio, and the `audio` placeholder of such a source, are listed with `io.skyway.research.moqt.datagram: true`, a producer-added field (§5) that tells players to read the track object by object; the CMAF sibling, video, timelines, and catalog stay on subgroup streams. A session that cannot send datagrams (a browser without a WebTransport datagram writer) fails the first audio object a subscriber takes, which stops the source's publish task with that error.
- **Estimates**: Missing `bitrate`/`framerate` are estimated (video scales known switching-set bitrate by pixel count or codec/size/fps, default 30 fps; audio from codec/channels; audio placeholder = AAC-LC 48 kHz stereo).

### CMAF Siblings (draft-ietf-moq-cmsf-01)
Disabled when `SourceTracks::cmaf` is off. Otherwise every media track except A-law, Opus, and MP3 gets a `_cmaf` sibling (`packaging: cmaf`):
- Init segment in `initDataList` (§3.1); each object is one `moof` + `mdat` single-sample fragment (§3.3).
- Decode/presentation times offset by the writer's capture origin (within 1 tick of LOC Unix µs), allowing mixed LOC video + CMAF audio in the same `renderGroup`.
- Group boundaries mirror the LOC track directly (not looked up by muxer-adjusted PTS).
- The muxer holds each video frame until the next one gives its duration. The held frame is sent at the previous frame's duration before a new configuration, before the track's removal, and when the writer's publish task ends. A `RenditionTrack`'s owner calls `RenditionTrack::finish` once no frame follows.
- **Grouping**: Each `SourceTracks::switching_set` with >1 track gets an odd `altGroup` (LOC) and next even `altGroup` (CMAF). Video, CMAF siblings, and audio of one `SourceTracks` share one `renderGroup` (msf-02 §5.2.12); numbers are grouping-only (players identify sources by video track name).

## FETCH Cache & Session Sharing

### FETCH Cache (`moqt::OriginalPublisher`)
- All produced objects are numbered and retained for **60 s** regardless of subscribers, answering standalone `FETCH` (draft-14 §9.16) so viewers can rewind CMAF before the relay's first subscriber. Tracks joining mid-group start live delivery at the next group so live and cached IDs match.
- `OriginalPublisher::handle` serves `FETCH`, `FETCH_CANCEL`, and `TRACK_STATUS`; `broadcast` handles `SUBSCRIBE`/`UNSUBSCRIBE` itself to drive subscriber signals and the stream ledger.
- **Catalog exception**: Newest catalog object stays cached for publisher lifetime and is refreshed by the broadcast's `CatalogRefreshTask` at least every **30 s** (half default relay cache TTL, msf-02 §5), even when no media flows. A failed resend (e.g., a refused `PUBLISH`) is logged and retried at a later tick; the refresh ends only with the session, `Broadcast::close`, or dropping the last broadcast clone.

### Sharing a Session
- **`Broadcast::new(&session, namespace)`**: Adds a `moqt::client::EventHandler` to the session ahead of its `OriginalPublisher` and spawns the catalog refresh. The handler answers `SUBSCRIBE`/`UNSUBSCRIBE` for the broadcast's tracks and `FETCH`/`FETCH_CANCEL`/`TRACK_STATUS` through the shared `OriginalPublisher`; requests for other tracks pass on, so the session's `publish_track` tracks and other broadcasts on it are still answered, and `client::Session` answers the rest (`PUBLISH` with `UNINTERESTED`).
- **`Broadcast::close`** ends the broadcast (see "Broadcast teardown") and removes the handler; dropping the last clone only removes the handler and stops the catalog refresh. Later requests for its tracks reach the `OriginalPublisher`. The session stays open: its owner closes it and keeps its token fresh (`client::Session::keep_token_fresh`, [`moqt/architecture.md`](../moqt/architecture.md) "Token refresh").

## End-to-End Encryption (E2EE)

`Broadcast::with_keys` attaches a `NamespaceKeys` handle to a draft-18 session and refuses draft-14 with `E2eeError::UnsupportedMoqtVersion`; plaintext broadcasts keep working on both drafts. `NamespaceKeys` is a cloneable handle over one `RwLock` holding the `NamespaceKeySet`, persistent `KeyUsage` counters per `(FullTrackName, KeyId)`, the derived-key cache, and the `KeyRotationNeeded` broadcast channel. Counters live outside the derived cache so rebuilding a `DerivedTrackKey` reattaches the same counter; `add_key` with new key material or `remove_key` drops that Key ID's derived entry and counter, while re-adding the same key keeps them.

- **Send**: `BroadcastContext::write_object` and `write_group` call `OriginalPublisher::write_transform` / `write_group_transform`, encrypting with `NamespaceKeys::protect` inside the build closure. This covers LOC media, CMAF siblings, `<video>_timeline`, `catalog` (via `CatalogTrack::send`), and event timelines; non-E2EE broadcasts take the plaintext `write` / `write_group` path unchanged. Every track's first group ID is wall-clock microseconds clamped to `>= 1` (`first_group_id`). Public `Broadcast::send_object` rejects caller `GroupBoundary::At` on an E2EE broadcast; internal writers (`TrackPublisher`, `RenditionTrack`, `CmafVideo`) use `Broadcast::send_aligned_object` with group IDs from `GroupAlignment` seeded the same way. Crossing 75% of the AEAD block limit emits one `WARN` and one `KeyRotationNeeded { key_id, track }` per `(FullTrackName, KeyId)`.
- **`Broadcast::publish_track`**: registers the track (retention, delivery, priority, optional `PUBLISH` / on-demand) and returns a `BroadcastTrackWriter` whose `write` / `write_group` go through the broadcast's path (encrypted when keys are attached). It exposes only `GroupBoundary::Next` / `Within`, opens a new group before a `Within` write would exceed `u32::MAX`, and delegates `next_subscriber`, `demand_change`, and `end` to the underlying `moqt::client::TrackWriter`.
- **Receive**: `TrackDecryption::try_unprotect` decrypts a `ReceivedObject` with `NamespaceKeys` and replaces its payload and headers with `UnprotectedObject::into_flat_extension_headers`, so downstream LOC/catalog/timeline consumers see the same flat headers as plaintext. `TrackDecryption::for_track` builds an optional decryptor and rejects draft-14 when keys are given; `CatalogReader`, `BroadcastReader`, and `following::{CatalogStream, TrackFollower, EventTimelineFollower}` take optional keys and use it. Any `UnprotectError` drops the object without resetting the stream; an unknown Key ID logs one `WARN` per `(track, Key ID)` (at most 64 logged Key IDs per track) and counts later drops.

## Media Sources of the SDKs
`MediaSource` wraps `BroadcastWriter` (`configure_video`, `push_video`, `configure_audio`, `push_audio`, `end_audio_group`, renditions, `remove_track`) for the browser, Python, and Rust SDKs; the Python SDK exposes `end_audio_group` to callers:
- Runs frames through `loc::Demuxer` so H.264/H.265 keyframes auto-configure parameter sets; returns `PushOutcome::NoPicture` for non-picture access units.
- Each `MediaRendition` runs its own task behind a **300-command** bounded channel (~10 s @ 30 fps), reserving **4 slots** for configs (never dropped; if even reserved slots fill, latest config replaces pending and queues before the next accepted keyframe).
- Excess frames return `PushOutcome::Dropped` and drop until a keyframe fits, triggering `keyframe_requests` at drop start and on each dropped keyframe.
- `MediaSource::subscribed(kind)` returns `OriginalPublisher::subscribed` for the video or audio: whether the relay takes it in either Forward State, which `demand_changes` cannot tell from a dropped track.
- `MediaSourceError` separates invalid caller media (`InvalidMedia`) from a stopped source.

## Relay Switchover, Group Alignment & Media Timeline

### Relay Switchover
On a session with the default `ClientConfig::follow_go_away` (draft-14 §3.5 / §8.4.2, draft-22 §7.6.1), a broadcast announces/publishes on the new relay while fanning objects out to both relays (new relay starts at next group; old relay continues until `UNSUBSCRIBE` or close), preserving `OriginalPublisher` numbering and cache, and re-sends the catalog immediately on `client::Session::moved_past`. While the target relay is unreachable, keeps publishing on the old session and retries the target while that session lasts ([`moqt/session-migration.md`](../moqt/session-migration.md)).

### Group Alignment
- **Switching-set alignment (cmsf-01 §3.2)**: `BroadcastWriter::push` assigns a source keyframe's group ID *before* queueing (so callers push source before transcoding, ensuring renditions find the ID). Missed source keyframes keep writing to the current group and emit Prior Group ID Gap on catch-up. Browser simultaneous encoding uses `RenditionKeyframes::SameFrames` (whichever rendition arrives first assigns the PTS's group ID).
- **Monotonicity (`StartedGroups`)**: Duplicate-PTS keyframes stay in their existing group so IDs never regress. Group IDs are **seeded from the wall clock** so restarted publishers never collide with cached relay locations.
- **Dynamic keyframes (`SourceTracks::keyframe_requests`)**: Registered via `Broadcast::prepare_encoded_video` before catalog update (shared across source, renditions, and CMAF siblings). Sets `DYNAMIC_GROUPS` (draft-18 §12.6) and triggers on `NEW_GROUP_REQUEST` (§10.2.13) once the open group is ≥ 2 s old or ≥ 60 objects, plus on queue drops. A `MediaSource` on demand also triggers at once when the video, a rendition, or a CMAF sibling of either becomes wanted: in Forward State 0 the relay received none of the open group, so its first subscriber would join without the group's keyframe. Enabled by browser (`onKeyframeRequest`); unset by `ingest-gateway`/`gst-plugin-moqt`.
- **On-demand encoding (`SourceTracks::demand_sender`)**: Registered via `Broadcast::publish_on_demand` so tracks publish in Forward State 0 (draft-18 §10.10) and notify when subscribed (including CMAF siblings). Catalog, media timeline, chat, and offered timelines stay Forward State 1. `MediaSource` coalesces transitions into `DemandChanges` (at most 1 unread state per track).
- **Audio alignment**: Follows the latest video keyframe's group ID (dropping pre-first-keyframe audio). Without video, audio opens a 1 s group using the same ID sequence. `MediaSource::end_audio_group` queues an End of Group status on the open audio-only group (and its CMAF sibling) after prior audio; the next audio opens a new group, while a source following video groups is unchanged. If a browser rendition numbers a keyframe before video config arrives, audio drops earlier samples until entering that group so IDs never run backwards.

### Media Timeline (draft-ietf-moq-msf-02 §7)
Every writer publishes `<video>_timeline` (default `video_timeline`), even without video, covering its cataloged video/renditions/audio and CMAF siblings (`depends` = `renderGroup` if exclusive per §7.2, else track names).
- At each group start (driven by video when active, else audio), appends `[pts, [group_id, 0], encode_wallclock]` (both times = capture timestamp) and publishes the accumulated list in a new timeline group.
- Evicts entries older than relay cache retention; a restarted writer starts an empty timeline.

## Reading a Broadcast

`BroadcastReader` (used by `egress-gateway`, `sip-gateway`) subscribes to a broadcast and yields `mediapack::MediaEvent`s on one channel via per-track `TrackReceiveTask`s (aborted on drop):

- **Session ownership**: `BroadcastReader::run_with_subscriber` uses one `moqt::Subscriber` for both the catalog and media tracks. The caller owns the session and its event loop. `BroadcastReader::run` takes the subscriber from a low-level session.
- **Selection**: `CatalogReader::next_selection` applies `selection::select_tracks` to each catalog until one lists a selected track (shared with `recorder`, see [`recorder/architecture.md`](../recorder/architecture.md) "Sources"). Default: main source's tallest video + highest-bitrate audio (`VideoChoice::Off`/`AudioChoice::Off` disable). Ignores CMAF and timelines; skips unsupported codecs; skips an AAC track without an inline `initDataList` entry (entries of type `track-property` or `object-property` are skipped), reading video-only when video is listed and waiting for the next catalog when nothing else is selectable.
- **SDK catalog query**: `selection::select_track` (`TrackQuery`, `TrackFields`, `BitratePreference`) filters a catalog by `role`, `packaging`, `codec` prefix and optional bitrate preference. `sdk/rust` `Catalog::select` and the Python `Catalog.select` binding call it; `TrackChoice` stays the reader's source-oriented selection (render group, readable codec, audio configuration).
- **A/V sync & timing**: Audio arriving before (or captured before) the first video object is dropped (untimed audio passes once video starts). Each `loc::Demuxer` measures PTS relative to a shared capture origin (first video object's LOC timestamp, or first audio object if audio-only).

**Joining subscriptions**
- **Catalog**: `Subscriber::subscribe_current_group` (joining FETCH, MSF §5); `CatalogReader` ends its subscription when dropped, and `BroadcastReader` ends it once it resolves the selection.
- **Video**: `NextGroupStart` with `NEW_GROUP_REQUEST = 0` (starts on keyframe, 2 s `DELIVERY TIMEOUT`).
- **Audio**: `LargestObject` (draft-14 §9.7, 2 s `DELIVERY TIMEOUT`) because audio decodes standalone and meeting audio may use one endless group. No FETCH for media (avoids burst output on RTP).

**Remote broadcast following (SDKs)**
- **`following::TrackFollower`**: follows one track, starting with a plain `SUBSCRIBE` from the largest object (draft-14 §9.7) or a joining `FETCH` of the current group (draft-14 §9.16.2), with caller-supplied priority and `DELIVERY TIMEOUT` (`DEFAULT_DELIVERY_TIMEOUT` = 2 s), and subscribes again `RESUBSCRIBE_DELAY` (1 s) after track end or failure. It never ends by itself; dropping it unsubscribes.
- **`following::CatalogStream`**: reads `catalog` from its current group's joining `FETCH` (msf-02 §5), skipping catalogs from groups older than the newest yielded (or a `newest_group` supplied from an earlier stream) and catalogs that do not parse; `None` once the catalog track ends.
- **`following::EventTimelineFollower`**: follows an event timeline (`msf-02` §8) from the current group's joining `FETCH`, skipping objects whose location is not newer than the last one read across resubscribes and parsing each object's JSON array of records. `sdk/rust` `RemoteBroadcast` wraps these three types; SDK-shaped options, public types, and error mapping stay in the SDK.

# `recorder` Architecture

## Status
Living document. Update alongside any change to track selection, muxing flow, archive format, or invariants.

## Scope
`services/recorder` subscribes to MSF broadcasts through a MoQT relay (following `crates/broadcast`'s layout; see [`crates/broadcast/README.md`](../../../crates/broadcast/README.md)) and persists them as:
- **Fragmented MP4** (default): combined audio+video file, or `--layout per-track` (one file per track); `--upload` uploads closed files to an object store.
- **Experimental MoQ archive** (`--archive` or room API `format: "moq"`): stores raw catalogs, selected LOC media, and meeting/robot event timelines without muxing, and replays finished archives as MSF VOD via `POST /apps/{app}/recordings/{id}/publish`.

This crate is independent of the relay's disk cache (`RELAY_DISK_CACHE_DIR`); when disk cache is enabled, `--from-cache` reaches back as far as the relay retains.

## Why LOC Tracks (Not CMAF)
CMAF siblings only exist for AAC audio, split audio/video into separate single-track files, and run on demand (cold path). LOC tracks are always published and carry all codecs: `mediapack::loc::Demuxer` → `mediapack::mp4::Fmp4Muxer` writes both tracks into one init segment and fragment stream.

## Live Recording Flow

```mermaid
flowchart LR
    Relay["MoQT Relay"] -->|"Catalog (joining FETCH) + LOC Video/Audio"| Demux["mediapack::loc::Demuxer"]
    Demux -->|"MediaEvent (shared capture origin)"| Mux["mediapack::mp4::Fmp4Muxer"]
    Mux -->|"Flush per leading-track group"| File["RecordingFile (local fMP4)"]
    File -->|"On close / rotation"| Upload["UploadTask (object_store multipart)"]
```

1. **Connect (`relay::RelayConnection`)**: Opens one `Endpoint<NATIVE>` session (QUIC/WebTransport) with `follow_go_away`, preserving IDs across relay drains ([`moqt/session-migration.md`](../moqt/session-migration.md)).
2. **Catalog & selection (`archive_receiver::CatalogFeed`, `broadcast::selection::select_tracks`)**: Each recording shares one `catalog` subscription with its other parts (joining FETCH offset 0 of the current group, MSF §5), starts with the latest catalog and follows later ones, parsing with `msf::Catalog::parse` (rejecting unsupported versions, delta updates, invalid catalogs per §5.1.1, §5.1.6, §5.2). Uses `--video-track`/`--audio-track` if given; otherwise picks tallest recordable video ≤ `--max-video-height` (default 720; shortest if all taller; tie-break lowest bitrate, then first listed) and highest-bitrate decodable audio (H.264/H.265/VP8/VP9/AV1; AAC with inline `initDataList`/`initRef`, Opus, G.711 A-law, MP3). `--list-tracks` prints `track_list::track_table` and exits.
3. **Subscribe**: Video uses `relay::subscribe_group_start` (fetches current group or requests new group if ≥ 60 objects in) so recording starts on a keyframe; audio uses `LargestObject` (`relay::subscribe`). With `--from-cache`, video also uses `LargestObject` after a standalone FETCH `{0, 0}` through `SUBSCRIBE_OK`'s Largest Location per track (live objects buffer via QUIC flow control, joining seamlessly).
4. **Mux (`recording::Recording`, `pipeline::Pipeline`, `file_writer::RecordingFile`)**: Converts `TrackObject` → `LocObject` → `loc::Demuxer` → `Fmp4Muxer`, emitting one combined `Streams { has_video, has_audio }` so the init segment waits for all file tracks.
5. **Flush & end**: Flushes whenever the leading track (video if active, else audio) advances to a new group (each video group is a complete GoP on disk). Ends when catalog and all media tracks finish (`PUBLISH_DONE` ends tracks 10 s later in `moqt` after late streams).

## Sources & Dynamic Tracks

### Sources
Broadcasts can hold multiple sources (e.g., camera + screen share), grouped by `renderGroup` (msf-02 §5.2.12; ungrouped tracks form one source; renditions share `altGroup` §5.2.13). Because `broadcast` renumbers `renderGroup` per catalog, `broadcast::selection::SourceChoice` re-identifies sources on every catalog:
- **Camera (`Content::Camera`)**: Source listing a track named `video`, `audio`, `video_<rendition>`, `camera`, or `camera_<suffix>` (for non-meeting broadcasts without an event timeline, such as `ingest-gateway pull`, takes the first source).
- **Screen share (`Content::ScreenShare`)**: First source listed besides the main one.
- **Retention**: A recorded track stays only while still listed under its kind (`broadcast::selection::keeps`).

### Tracks that come and go
`record_live` polls catalog updates ahead of media so initial catalogs take effect before the first object:
- **Late audio / mute & unmute**: Recording starts with video alone if audio is absent or lacks AAC `initRef`. When audio disappears from the catalog (mute) or ends, `record_live` drops the subscription immediately (without waiting 10 s for `moqt`'s `PUBLISH_DONE` grace, so quick unmutes resubscribe cleanly). When audio returns, `Recording::add_audio` appends to the same file if config matches (decode times from capture timestamps preserve sync across silence), or rotates at the next keyframe (combined) / immediately (per-track).
- **Camera off / on**: Dropping video from the catalog stops only the video subscription while audio leads the file (flushing per audio group and rotating segments on audio frames). Participants joining camera-off start from audio (setting capture origin). When video returns, same config continues in-file (last pre-gap frame holds across the gap); new config—or first video in an audio-only combined file—starts a new numbered file at that keyframe. Per-track files keep the first track's filename.

## Key Invariants & Upload

### Key Invariants
- **End-to-end encrypted broadcasts fail fast**: `CatalogFeed` rejects a catalog object whose `0x0B` Immutable Properties carry a Secure Object Key ID (`secure_objects::key_id`) and whose payload is not parseable MSF JSON, logging one `WARN` (`track_namespace`, `key_id`) with `"broadcast is end-to-end encrypted; server-side recording is unsupported"` and failing every reader with that error. All catalog consumers (MP4, MoQ archive, `--list-tracks`, and room recording) read through `CatalogFeed`, so they stop before writing files; `record_part` creates its archive lazily, and room recording records the error in the member's `RoomRecord` status instead of waiting for `--max-seconds`.
- **Single capture timeline**: `Recording` anchors `with_capture_origin` on the first video object's capture timestamp (or first audio object if video-free). Audio arriving early waits up to `MAX_PENDING_AUDIO` (~10 s; oldest dropped); audio captured before origin is dropped so it never clamps to PTS 0.
- **Immutable init segments**: Any `VideoConfig` or `AudioConfig` change finishes the current `Fmp4Muxer` and rotates to a new numbered file.
- **Keyframe-aligned segments**: `--segment-seconds` rotates on the first keyframe (or audio frame if audio-only) past the duration. PTS is never rebased so segments stay concatenatable.
- **Crash-safe & non-destructive**: fMP4 is valid at every flush (at most the last video sample is lost on kill). Files open with `create_new` (never overwrite). `RelayConnection::close` awaits `Session::close` so `CONNECTION_CLOSE` reaches the relay.

### Upload (`--upload <URL>`)
Builds an `ObjectStore` via `object_store::parse_url_opts` + env credentials ([object_store.md](../decisions/object_store.md)). Writes locally first and only uploads closed files (avoiding unreadable partial multiparts and network backpressure on recording):
- `UploadTask` streams closed files sequentially via `object_store::buffered::BufWriter`, deletes local copies on success, keeps failed files on disk with an `ERROR` log, and drains on exit.
- Key format: `<url path>/<namespace>[/screenshare]/[<track>/]<start_unix_ms>-<segment_index>.mp4` (`<track>` omitted for combined).
- No object attributes (keeps `file://` and `gs://` identical); `capture_origin_us` goes into room `manifest.json` (logged for single recordings).

## Recording API

`bot-dispatcher` starts/stops room recordings (`recorder bot`), which in turn launch composites (`recorder composite`) and, when the recording options ask for it, transcriptions (`recorder transcribe`) of a finished MP4 or MoQ room recording; `recorder serve` (`api_server::ApiServer` on `http_server::HttpServer`; [hyper.md](../decisions/hyper.md)) is a stateless HTTP read/replay API sharing state through `--store` (`gs://` or `file://`).

```mermaid
flowchart LR
  dispatcher["bot-dispatcher"] -->|launch| record["recorder bot job"]
  record -->|token, heartbeat| dispatcher
  record -->|launch| composite["recorder composite job"]
  record -->|launch| transcribe["recorder transcribe job"]
  meeting["Meeting / Console"] -->|GET, publish| api["recorder serve"]
  api -->|state| store[("Object Store")]
  record -->|state, files, manifest| store
  composite <-->|files, composite state| store
  transcribe <-->|files, transcript state| store
  record -->|SUBSCRIBE_NAMESPACE| relay["MoQT Relay"]
```

### Single-Writer Store Layout (`store::RecordingStore`)
Each object has one writer, requiring no database or CAS (identical on `file://` and `gs://`; `bot-dispatcher` enforces 1 recording per room). A recording is addressed by `RecordingKey` (app, id), where the app is the first element of its room, and everything of an app lives under `<app>/`. `RecordingKey` refuses an empty app or id, and `object_store` percent-encodes `.`, `..`, `/` and `%` in a path segment, so no key leaves its app. Namespace prefixes are percent-encoded into one path segment so `anon/a` and `anon/a/b` never nest:

| Object | Writer | Holds |
| --- | --- | --- |
| `<app>/state/<id>.json` | Recording job | `RoomRecord` (id, prefix, layout, format `mp4`/`moq`, composite flag, `transcribe_language`, state, members, `updated_at_ms`) |
| `<app>/state/<id>.composite.json` | Composite job (or recording job on launch failure) | Composite job status |
| `<app>/state/<id>.transcript.json` | Transcribe job (or recording job on waiting, skip or launch failure) | Transcription job status |
| `<app>/rooms/<prefix>/<id>` | Recording job | Empty marker for per-room listing |
| `<app>/recordings/<id>/<namespace>/...`, `<app>/recordings/<id>/manifest.json` | Recording job | Uploaded files and manifest (`files`, `screen_share_files`, `capture_origin_us`) |
| `<app>/recordings/<id>/transcript.json` | Transcribe job | `Transcript`: `version`, `asr`, `origin_unix_us`, `segments` sorted by `start_ms` |

`GET /apps/{app}/recordings` lists the children of `<app>/recordings/`, which is why the files sit one level below `<app>/`, apart from `state/` and `rooms/`.

### Room Recording Behavior (`room_recording::record`)
- Ignores `<room>/recordings/<id>/` (replays) and `<room>/bots/` (except MoQ archives also record `<room>/bots/transcriber` and `<room>/bots/policy` without counting them as room-keepers).
- Runs two `record_broadcast` tasks per participant (camera + optional screen share) sharing one `catalog` subscription, rejects forwarded `PUBLISH` with `UNINTERESTED`, handles GOAWAY re-announcements idempotently, and syncs state at least every 30 s (`StateSyncTask`; API marks jobs silent > 90 s as `failed`).
- Stops on `bot-dispatcher` stop, `SIGTERM`/`SIGINT`, `--max-seconds`, or `--grace-seconds` with no active participant (participants count up to 10 s past `PUBLISH_DONE`).
- Stays `starting` until the relay accepts its `SUBSCRIBE_NAMESPACE` for the room and `PUBLISH_NAMESPACE` for its presence; a stop before then moves it to `stopping`. The heartbeat reports `running` while `starting`.

### Auth, Listing & Signed URLs
- Listing routes authorize their Bearer token via `auth_token::VtsClient::authorize` against `AUTH_VTS_URL` (a non-relay token whose `subscribe` claim covers the room element-wise; `--insecure-skip-auth` bypasses for local dev). Routes naming a recording (`/apps/{app}/recordings/{id}…`) authenticate the token (`VtsClient::authenticate`) before looking up the recording's room under `<app>/`, then answer a recording outside the token's scope with the same 404 as a missing one, so no caller can probe for IDs. A URL whose app is not the recording's finds nothing and answers 404 too. An empty app or id answers 400 before authorization. Search authenticates the token too and applies its subscribe prefix as a Qdrant filter (see Recording search index). Replays forward the caller's token (`relay::ServiceToken`, renewed via `--temporary-apps-url` for temp apps). Tokens are never persisted.
- `GET /apps/{app}/recordings` lists MP4 recordings with uploaded files under `<app>/recordings/`. `GET /apps/{app}/recordings/{id}/file?name=` returns a 15-minute GCS V4 signed URL (signed lazily via IAM `signBlob`, requiring `iam.serviceAccounts.signBlob` on self). `GET /apps/{app}/recordings/{id}/transcript` returns `transcript.json` as JSON (`404` when missing). The recording view carries a `transcript` job state next to `composite`.
- `POST` checks `Origin` against `--allowed-origin` (blocks preflight-free `text/plain` CSRF). Relay URL and store are server-pinned.

## MoQ Archives & Replay

### Archiving (`format: "moq"`)
- Records camera (including cataloged event timelines like `chat`), screen-share, transcriber, and robot `policy` archives as immutable payload chunks + JSON indexes straight to the object store (no local copy). Archive manifests index chunk object/Timestamp ranges and group starts.
- **One catalog subscription**: a member's camera and screen-share recordings (MP4 and archives) and all archive parts share one `catalog` subscription; each part gets the latest catalog when it starts and every later event. A part unsubscribes its media and event-timeline tracks before returning, so the next part can subscribe the same tracks without overlap.
- **Single recording clock (`RecordingClock`)**: Rewrites wall-clock LOC Timestamps into media time since `started_at_ms` (`Timescale = 1_000_000`, loc-04 §2.3.1.2) and event timeline `T` → `M` (msf-02 §8.2), dropping pre-start groups/events. Draft-14 extension encoding drops objects with draft-18 extension values ≥ 2^62 (`WARN`).
- **Config/track switches**: Swapping a track or changing codec/config after media was stored closes the archive and starts `camera-<n>` / `screenshare-<n>` so each archive holds one track per kind (preserving `altGroup` time alignment §5.2.13).
- **Integrity**: Identical duplicate objects keep the first payload; conflicting duplicates or any subscription/task/upload error fails the entire MoQ recording (unlike MP4, which skips failed participants). An optional current-group FETCH answered with no cached objects leaves a gap before the live subscription instead of failing it. Room manifest is written last.

### VOD Replay (`POST /apps/{app}/recordings/{id}/publish`, `replay::ReplayTask`)
- **HTTP stream & namespaces**: Accepts finished MoQ archives (`409` on MP4), returns a long-lived NDJSON stream (`{namespace_prefix, renew_after_seconds, started_at_ms}` + 15 s empty keepalive lines), and announces `<room>/recordings/<id>/<member>/<content>/<session-index>` (`camera` / `screen_share`, skipping empty archives and transcriber namespace).
- **Serving FETCH & SUBSCRIBE**: `StoredRecording` validates chunk checksums before `FETCH_OK` (reads selected chunks twice; max 4 concurrent FETCHes per replay, queueing extras). Accepts `LargestObject` `SUBSCRIBE` (answers last location, delivers nothing; Joining FETCH resolves against it).
- **Leases (`ReplayLease`)**: Replay stays live while at least one `publish` HTTP stream is open (`--max-replays` caps per instance). A proxy in front of the API may not report a closed client (Cloud Run's front end never does), so each stream ends after 3 min and an abandoned replay frees its slot by then. `renew_after_seconds` (60 s) tells `moq-wasm/recording`'s `openRecording` when to open a replacement stream (overlapping 60 s so the relay shifts FETCHes to the newest publisher).
- **Player**: `examples/browser/examples/recording-player` uses `openRecording` + `SUBSCRIBE_NAMESPACE` + `LivePlayer` inside one `PlaybackGroup` ([`wasm/browser-sdk.md`](../wasm/browser-sdk.md), 「録画を `LivePlayer` で再生する」).

**Deterministic VOD synthesis (`vod::build_tracks`)** — rebuilt strictly from stored objects so concurrent replay instances are byte-identical (draft-14 §2.1 / §8.2):
- **Catalog** (`{0, 0}`): `isLive: false` (§5.2.8), `trackDuration` (§5.2.36), `isComplete: true` (§5.1.3), single unified `renderGroup`, no `namespace`/`targetLatency`/`generatedAt`.
- **Namespaces without media**: A namespace with stored event timelines but no stored LOC media (a participant who only chats) still gets a catalog of those timelines. Their `M` is already on the recording's media time, so they need no media timeline (`depends` only when one exists, §8.3) and get no `trackDuration` (§5.2.36 is optional); players take the seekable range from the event times.
- **Media timelines** (`{0, 0}`): One entry per stored group (floored ms, wallclock `0` §7.1.1).
- **Transcripts** (`{0, 0}`): When `<app>/recordings/<id>/transcript.json` exists, its segments become the records (`M` = `start_ms`, `data.speaker` = the last element of `speaker`, `data.text` = `text`) and the live transcriber track is ignored. Otherwise records are split from `<room>/bots/transcriber` by speaker. Both are served as each speaker's camera `transcript` track (`packaging: eventtimeline`, `role: subtitle`, `eventType: io.skyway.research.moqt.transcript.v1`, `depends`: namespace media timelines), deduplicated and sorted by `M`.

*Open questions for MoQ archives*: common-clock error bounds, retention, partial viewing, chat/transcript edit/delete, MP4 export from archives, and cost vs. per-participant MP4.

## Recording search index

Finished MoQ and MP4 recordings are split into passages, embedded for natural-language search, and searched through the recorder API:

- **Flow**: after `recorder bot` writes the final recording state and sends its final heartbeat to `bot-dispatcher`, after `recorder transcribe` writes `transcript.json` and marks the transcript state `done`, and from `recorder index --store <url> --app <app> (--id <id> | --all)` for backfill or retry, `search_index` reads the transcript records (`transcript.json` when present, otherwise `<room>/bots/transcriber` for MoQ archives), skips empty or whitespace-only text, joins consecutive lines of one speaker into passages (at most 400 characters and 60 s after the passage start; a longer line is split into 400-character chunks with the same start time), embeds each as `title: {speaker} | text: {text}` with EmbeddingGemma 2, and writes them to Qdrant. Both `recorder bot` and `recorder transcribe` index only when search is configured and the recording is finished, sharing the same 600 s timeout and `ERROR` log; a failure leaves the recording's state and result, and the transcript state, unchanged. `recorder index --all` counts a recording whose state cannot be read or parsed as a failure and continues with the rest. `--search-qdrant-url` (`RECORDER_SEARCH_QDRANT_URL`) and `--search-embedding-url` (`RECORDER_SEARCH_EMBEDDING_URL`) must both be set or both omitted; `--search-qdrant-api-key` (`RECORDER_SEARCH_QDRANT_API_KEY`) sends the `api-key` header to Qdrant only, never to the embedding server. The Helm chart passes these variables to the bot and transcribe Jobs through one `moq-wasm.recorder.searchEnv` helper. HTTP requests time out after 10 s to connect and 120 s in total.
- **Collection**: `recording_passages_embeddinggemma2_q8` (768 dimensions, Cosine, int8 scalar quantization) with payload indexes on `app` (keyword, `is_tenant`), `recording_id` (keyword), `scopes` (keyword), `recorded_at` (integer), and `kind` (keyword). The indexes are created when the collection is created, when a concurrent create answers 409, and on the first call per process.
- **Payload**: `app`, `recording_id`, `room` (the recording's namespace prefix), `scopes` (every ancestor of `room` including itself, e.g. `app`, `app/rooms`, `app/rooms/r1` for `app/rooms/r1`; one subscribe prefix matches `scopes` exactly), `kind` (`speech` or `visual`), `start_ms`, `recorded_at` (Unix ms from the manifest's `started_at_ms` for MoQ, or `transcript.origin_unix_us / 1000` for MP4; MP4 `recorded_at` is the room's earliest media capture time (publisher clock)). Speech points also store `speaker` and `text`; visual points store `source` (the namespace or track label, e.g. the member or `screen`) and `thumbnail` (the object key of a stored JPEG). Existing points without `kind` are treated as `speech`.
- **Idempotent replace**: replace is scoped to one `kind`, so speech and visual indexing can run independently. Every run embeds before touching Qdrant, upserts that kind's points for the recording in chunks of 256 with `wait=true` under deterministic UUID point IDs (SHA-256 of app, recording id, and point index; visual IDs also include the kind so they never collide with speech), then deletes the recording's other points of that kind: speech deletes points whose `kind` is not `visual` (so legacy points without `kind` are cleaned), and visual deletes points whose `kind` is `visual`, both excluding the new IDs (`must_not` `has_id`). A concurrent search therefore never sees the recording's points of that kind empty; with no points it deletes all of the recording's points of that kind. Running it twice converges.
- **MP4 transcripts**: MP4 recordings are indexed from `transcript.json` when `recorder transcribe` runs for the recording; a recording with no transcript yet is skipped without a Qdrant request, and recordings that are never transcribed stay unindexed.

### Search API (`GET /apps/{app}/search?q=<text>&limit=<n>`)
- **Request**: `recorder serve` authenticates the bearer token (`Viewer`); `q` is trimmed, must be non-empty and at most 1000 characters (`400` otherwise), and `limit` defaults to 10 and must be 1 to 50 (`400` otherwise). Without `--search-qdrant-url`/`--search-embedding-url` the route answers `503` with `search is not configured`.
- **Scope filter invariant**: authorization is a Qdrant filter and `auth_token::SignedToken::permitted_prefix(Access::Subscribe)` is the single owner of the claim-to-prefix rule (`app_id` for an empty claim, `app_id/claim` otherwise, `None` without the claim or for a relay token; `covers`/`permits` use the same rule). `Viewer::search_scope` maps that to `Everything` (`--insecure-skip-auth`), `Prefix(prefix)` (adds a `scopes` match for the prefix), or `Nothing` (no claim or relay token, answering `200` with empty results). Every query also matches `app` by the route's app, so a token for another app finds nothing.
- **Query**: embeds `task: search result | query: {q}` with EmbeddingGemma 2 and calls Qdrant `POST /collections/<c>/points/query/groups` with `group_by: "recording_id"`, `limit`, `group_size: 3`, `with_payload: true`, and the `app`/`scopes` filter. A missing collection (`404`) answers empty results. The response is `{"results":[{"recording_id","room","recorded_at","score","passages":[{"kind","speaker","start_ms","text","source"?,"thumbnail"?,"score"}]}]}` ordered by score; `source` and `thumbnail` appear only for visual points, and visual `text` is empty. Each search logs one INFO (`app_id`, `result_count`) and never the query text.
- **Retention**: with search configured, `recorder serve` runs `SearchRetentionTask` at startup and every 24 h, deleting points whose `recorded_at` is before `now - --search-retention-days` (`RECORDER_SEARCH_RETENTION_DAYS`, default 30, matching the bucket lifecycle) via `POST /collections/<c>/points/delete?wait=true` with a `recorded_at` `lt` range filter; the filter ignores `kind`, so speech and visual points expire alike. A missing collection is fine; a failure logs `WARN` and retries with exponential backoff from 1 minute up to 1 hour, reset after a successful run. Each run logs INFO with `deleted_before_ms`.

## Composite, `bot-dispatcher` & Token Refresh

- **Composite (`"composite": true`)**: After recording ends, launches `recorder composite --app <app> --id <id>` via `--launcher` (`local` child process, `cloud-run` job, or `kubernetes` Job from the manifest file `--composite-job` names). Downloads manifest files into `--work-dir/<id>/`, computes speaker loudness (`transcode::Loudness`), shifts samples to the room's earliest `capture_origin_us`, composites active speaker / screen share + strip + mixed audio (`transcode::Compositor`), uploads `<app>/recordings/<id>/composite.mp4`, and cleans up. States: `waiting` → `running` → `done` | `skipped` | `failed` (legacy stored `composing` reads as `running`).
- **Transcribe launch (`"transcribe": "cohere-transcribe-2"`)**: After recording ends, launches `recorder transcribe --app <app> --id <id> --store <url> --work-dir <dir> --asr-url <url> --asr-model cohere-transcribe-2 --asr-language <code> [--asr-identity-token]` through the same launcher kind as composite (`--transcribe-job` names the `cloud-run` job or `kubernetes` manifest, mirroring `--composite-job`). The language comes from the `transcribe_language` recording option (ISO 639-1, 2 lowercase ASCII letters, default `ja`), which is stored in `RoomRecord` when the recording starts. `--asr-identity-token` (on `recorder bot`, from `RECORDER_ASR_IDENTITY_TOKEN`) forwards the flag when the ASR service requires a Google ID token, such as Cloud Run with invoker IAM. Writes the transcript state `waiting` before launching and `failed` if the launch fails. Writes `skipped` and logs a `WARN` when `--asr-url` is unset, `--transcribe-job` is unset for `cloud-run`/`kubernetes`, or the recording failed. Composite and transcribe launch independently, so one failing does not block the other or change the recording's result.
- **Transcribe (`recorder transcribe`)**: Reads the recording's `RoomRecord` and branches on its format. For `mp4`, downloads the manifest's camera `files` into `--work-dir/<id>/` (not screen-share files) and decodes each member's camera audio to 16 kHz mono PCM (`transcode::decode_pcm`) on the same room clock as `composite.mp4` (the earliest `capture_origin_us` over all files including screen shares); `origin_unix_us` is that room origin. For `moq`, opens `StoredRecording`, takes each member's camera LOC audio track (the catalog `audio` role track; screen share and bot namespaces are skipped), demuxes its stored objects with `mediapack::loc::Demuxer` on the recording's media clock (`started_at_ms`), and passes them to `decode_pcm` with no shift; `origin_unix_us` is `started_at_ms * 1000`. Each member's audio is transcribed separately so `speaker` is the member's source namespace. Pieces are at most 9 minutes (vLLM rejects audio over 600 s and Cloud Run rejects bodies over 32 MiB), cut at the quietest 1 s window (lowest RMS) in the last 60 s before the limit; all-zero pieces are dropped. Each piece becomes a 16-bit mono WAV sent by multipart `POST <asr-url>/v1/audio/transcriptions` (`file`, `model`, `language=<asr-language>`, `response_format=verbose_json`, `timestamp_granularities[]=word`), with at most two pieces in flight per job, a 10-minute request timeout for cold starts, and an optional Google ID token (`--asr-identity-token`). `--asr-language` overrides the `transcribe_language` stored in `RoomRecord`; old records without it read as `ja`. HTTP 429 and 503 responses are retried with exponential backoff (2 s doubling up to 60 s, for at most 5 minutes total), honouring a `Retry-After` seconds header up to the cap (floored at 1 s) and logging each retry at `WARN`; other statuses fail at once. Transcript text comes from `text`, never by joining `words`: `words` drops some kanji that `text` has, so each `text` char is aligned greedily to the joined `words` chars and an unmatched char takes the previous matched char's time (leading ones take the first word's start). When fewer than half of the non-whitespace, non-punctuation text chars match a word and the response has words, the piece's cues are built from the concatenated word texts and each word's time instead; word texts join with a single space between ASCII alphanumeric neighbours unless the next word starts with whitespace, and fallback cues split at pauses over 1 s. Cues split after `。！？!?` and after `.` followed by whitespace or end of text (keeping the mark), and consecutive cues with the same text within 1 s collapse into one spanning the run; segments are sorted by `start_ms` and written in one put after every member succeeds. Rerunning overwrites `transcript.json` and state; nothing partial is written before the final put. States: `waiting` → `running` → `done` | `skipped` | `failed`. After writing `done`, it re-indexes the recording for search when search is configured and the recording is finished; an indexing failure logs `ERROR` and keeps the transcript state `done`.
- **`recorder bot` (`bot-dispatcher` integration)**: Runs via `bot_job::run`, authenticates to `bot-dispatcher` with `BOT_DISPATCHER_BOT_KEY` as its bearer (`local` and `kubernetes` launchers) or a Google ID token (`google_cloud::identity_token`) plus `BOT_DISPATCHER_BOT_BINDING_KEY` in the `X-Bot-Binding-Key` header (Cloud Run bot jobs), fetches/renews bot tokens (`POST /bots/{type}/{id}/token`), announces `<room>/bots/<type>`, and heartbeats every 5 s (`StateSyncTask`, attaching `output: {"recording_id": "<id>"}` once initial recording state is written; omitted on pre-recording failure).
- **Token refresh (`moqt::TokenKeeper`)**: Asks `TokenRenewal` (`File`, `Issuer`, `BotDispatcher`) for the next token 5 min before expiry ([`moqt/architecture.md`](../moqt/architecture.md) "Token refresh"), and sends it as the relay's in-session refresh ([`relay/architecture.md`](../relay/architecture.md) "Token refresh"); later connections present it.

## Limits

**Media & codecs**
- `--from-cache` spans at most relay + publisher cache (60 s for `broadcast`); mid-group cache starts drop video until the next keyframe.
- Unsupported audio codecs (outside AAC/Opus/A-law/MP3) are ignored; unsupported initial video codecs abort recording (if added later, logged and skipped).
- Late-added audio starts at the next keyframe in a new file (prior audio lost); audio-first combined recordings start with a short audio-only file until the first video keyframe.

**Recording, composite & transcribe**
- Screen-share detection relies on default camera track names (`video*`/`camera*`/`audio`); at most one non-main source is recorded as screen share.
- Failed room recordings skip compositing and transcription (`skipped`); crashed composite jobs stay `running` (no heartbeat), and transcribe jobs have no heartbeat either.
- Transcription is opt-in through the `transcribe` recording option and is skipped with a `WARN` when `--asr-url` (or `--transcribe-job` for `cloud-run`/`kubernetes`) is unset. `transcribe_language` sets the ASR language (`ja` by default; ISO 639-1, 2 lowercase ASCII letters). `--asr-identity-token` authorizes to the ASR service with a Google ID token from the metadata server (Cloud Run).
- Single `--upload` recordings write no manifest; participant device clock skew shifts composite alignment.

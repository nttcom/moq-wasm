# recorder

Records MSF broadcasts from a MoQT relay into fragmented MP4 or replayable MoQ archives. `recorder bot` records rooms launched by `bot-dispatcher`; `recorder serve` lists and replays recordings over HTTP. Design: [architecture.md](../../docs/architecture/recorder/architecture.md).

## Record a single broadcast

```bash
cargo run -p recorder -- \
  --relay https://127.0.0.1:4433 --insecure-skip-tls-verify \
  --namespace anon/live/test
```

| Option | Default | Meaning |
| --- | --- | --- |
| `--relay` (`MOQT_URL`) | — | `moqt://` (QUIC), `https://` (WebTransport), or `wss://` (WebSocket) |
| `--namespace` | — | Broadcast namespace |
| `--list-tracks` | off | Print catalog LOC tracks and exit |
| `--video-track` | by `--max-video-height` | LOC video track (H.264, H.265, VP8, VP9, AV1) |
| `--max-video-height` | `720` | Max height for auto-selected video track |
| `--audio-track` | highest bitrate | LOC audio track (AAC, Opus, G.711 A-law, MP3) |
| `--output` | `<namespace>-<Unix seconds>.mp4` | Output path (never overwrites existing files) |
| `--layout` | `combined` | `combined` (single file) or `per-track` (`<stem>-<track>.mp4`) |
| `--from-cache` | off | Start from relay cache (60 s default), then continue live |
| `--segment-seconds` | — | Roll to a new numbered file at the first keyframe after N seconds |
| `--upload` (`RECORDER_UPLOAD_URL`) | — | Upload closed files to `gs://<bucket>/<prefix>` or `file:///<dir>/` and delete locally |
| `--auth-token` (`MOQT_AUTH_TOKEN`) | — | Static JWT for namespaces outside `anon/**` |
| `--auth-token-file` (`MOQT_AUTH_TOKEN_FILE`) | — | JWT file polled every 10 s; changes are pushed to the relay |
| `--insecure-skip-tls-verify` | off | Skip TLS verification (local dev only) |
| `--archive` | off | Experimental: write JSON Lines instead of MP4 |

- Starts at the next keyframe; stops on Ctrl-C, session close, or 10 s after the publisher ends.
- Flushes fMP4 at every video group (playable even if killed) and preserves capture-timestamp A/V sync.
- Config changes roll to `<stem>-2.mp4`, `<stem>-3.mp4`, … on the same timeline.
- Tracks added in later catalogs join at their next group; ended tracks don't stop other tracks.
- `--upload` uses standard Google environment credentials (like `gcloud`).

## Recording API (`recorder serve`)

`bot-dispatcher` runs room recordings as `recorder bot` jobs (which report `output.recording_id` in heartbeats once the recording exists), composites as `recorder composite` jobs, and, when the recording options include `"transcribe": "cohere-transcribe-2"`, transcriptions as `recorder transcribe` jobs ([design](../../docs/architecture/bot-dispatcher/architecture.md)). `recorder transcribe --app APP --id ID --store URL --asr-url URL [--asr-model NAME] [--asr-language CODE] [--asr-identity-token]` transcribes a finished MP4 or MoQ room recording into `<store>/<app>/recordings/<id>/transcript.json`. `recorder serve` reads their state from the store (`make recorder-serve` locally):

```bash
cargo run -p recorder -- serve \
  --relay https://127.0.0.1:4433 --insecure-skip-tls-verify --insecure-skip-auth \
  --store file://$PWD/recordings/store/
```

| Route | Response |
| --- | --- |
| `GET /apps/APP/recordings/{id}` | `state` (`starting`, `recording`, `stopping`, `finished`, `failed`), participant namespaces, and `composite` and `transcript` job states |
| `GET /recordings?namespace_prefix=APP/research` | Recordings under that prefix |
| `GET /apps/APP/recordings` | Up to 100 MP4 or MoQ recordings with their `format`, MP4 file lists, and `cover_frame`, newest first |
| `GET /apps/APP/recordings/{id}/file?name=<name>` | `{"url"}` signed for 15 min (requires a `gs://` store with signing credentials and an existing `.mp4` file; local `file://` stores cannot sign URLs) |
| `GET /apps/APP/recordings/{id}/transcript` | `transcript.json` (`404` when missing) |
| `GET /apps/APP/recordings/{id}/frames/{name}` | Visual index thumbnail JPEG (`404` when missing, `400` for `..`, an empty name, or a name over 200 bytes) |
| `POST /apps/APP/recordings/{id}/publish` | Replays a finished MoQ recording to `<room>/recordings/<id>` while the NDJSON stream stays open (driven by `openRecording` in `moq-wasm/recording`) |
| `GET /apps/APP/search?q=<text>&limit=<n>` | Natural-language search over recorded transcripts and video frames: `{"results":[{recording_id, room, recorded_at, score, passages:[{kind, speaker?, start_ms, text?, source?, thumbnail?, score}]}]}`; speech and visual hits are grouped by recording and ranked together; `q` at most 1000 characters, `limit` 1–50 (default 10); `503` when search is not configured |
| `POST /apps/APP/search/warm-up` | `204` once the embedding server answers its health check, so the next search does not wait for a cold start; `503` when it fails or search is not configured |

- Records every participant namespace under the prefix from the moment it is published (main source and screen share separately) into `<store>/<app>/recordings/<recording id>/<namespace>/<track>/`, with `manifest.json` and `composite.mp4` in the recording root. The recording's state and room marker are under `<store>/<app>/` too (`state/`, `rooms/`), where `<app>` is the first element of the room.
- Requires `Authorization: Bearer <JWT>` (verified via VTS): a non-relay token whose `subscribe` claim covers the room. Routes under `/apps/APP/recordings/{id}` answer a missing or invalid token with 401 and a recording outside the token's scope or under another app with 404, whether or not the ID exists. Search authenticates the token and filters results to its `subscribe` prefix (no scope filter with `--insecure-skip-auth`); a token without the claim or a relay token gets empty results. `POST /apps/APP/recordings/{id}/publish` reuses the caller's token (renewed via `--temporary-apps-url` for temporary apps) and therefore also requires relay `publish` permission covering `<room>/recordings/<id>`.
- Play replays in [`examples/browser/examples/recording-player/`](../../examples/browser/examples/recording-player/). Compositing requires the GStreamer plugins in [`crates/transcode`](../../crates/transcode/README.md#install--gstreamer-plugins).

| Option | Default | Meaning |
| --- | --- | --- |
| `--listen` | `127.0.0.1:8096` | HTTP listen address |
| `--allowed-origin` | `http://localhost:5173`, `http://127.0.0.1:5173` | Allowed CORS origins (repeatable) |
| `--auth-vts-url` (`AUTH_VTS_URL`) | — | VTS verify URL (required unless `--insecure-skip-auth`) |
| `--insecure-skip-auth` | off | Skip auth (local dev only) |
| `--temporary-apps-url` (`TEMPORARY_APPS_URL`) | — | Service URL for renewing temporary-app tokens |
| `--max-replays` | `4` | Max concurrent replays |
| `--store` (`RECORDER_STORE_URL`) | — | `gs://<bucket>/<prefix>` or `file:///<dir>/` |
| `--relay`, `--insecure-skip-tls-verify` | | Target relay for replays |
| `--search-qdrant-url` (`RECORDER_SEARCH_QDRANT_URL`) | — | Qdrant URL of the search index (set with `--search-embedding-url`) |
| `--search-embedding-url` (`RECORDER_SEARCH_EMBEDDING_URL`) | — | Embedding server base URL |
| `--search-qdrant-api-key` (`RECORDER_SEARCH_QDRANT_API_KEY`) | — | Qdrant API key |
| `--search-retention-days` (`RECORDER_SEARCH_RETENTION_DAYS`) | `30` | Delete search points recorded longer ago than this |

For `recorder bot` flags (`--relay`, `--store`, `--output-dir`, `--segment-seconds`, `--max-video-height`, `--launcher`, `--composite-job`, `--transcribe-job`, `--visual-index-job`, `--asr-url`, `--asr-identity-token`, plus `bot-dispatcher` args) and its `--options` JSON keys (`layout`, `composite`, `format`, `transcribe`, `transcribe_language`), see "Composite, `bot-dispatcher` & Token Refresh" in the architecture document.

`recorder index --app APP --store URL (--id ID | --all)` indexes finished recordings into the search index with the same `--search-*` flags. `recorder index-visual --app APP --store URL (--id ID | --all) [--work-dir DIR]` samples and embeds video frames, stores thumbnails under `<app>/recordings/<id>/frames/`, and writes `kind: "visual"` points; it uses the same `--search-*` flags and is launched by `recorder bot` when search is configured and `--visual-index-job` is set.

## E2E

```bash
LIVE_VIEWER_E2E_TRANSCODE=0 node tests/browser-e2e/run-live-viewer-e2e.mjs tests/browser-e2e/specs/live-viewer/recorder-archive-e2e.spec.ts
```

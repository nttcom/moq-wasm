# `console` Architecture

## Status
Living document. Update alongside any change to design intent, module boundaries, runtime flow, or invariants.

## Scope
Backend for the internal web console. Runs on Cloud Run behind IAP, identifies employees via IAP assertions (`sub` and `email`), and manages their projects and the projects' apps in the shared app registry (`crates/app-registry`). It never verifies client JWTs (VTS owns verification).

A project holds up to 20 apps and lists its members by email, each an `owner` or a `member`. An employee may belong to many projects. The console stores no user profile table: a caller is a member of a project when their IAP-verified email (trimmed, lowercased) equals a member email of it. Owners add members by email; nothing is mailed, and an added email gains access the next time its employee opens the console. Each registry row's `projectId` links the app to its project.

### Projects document
Projects live in their own JSON document next to the registry (Cloud Storage object `projects.json` in the registry bucket by default, or a local file), kept by the same `app_registry::DocumentStore` (generation check, both backends, retries). They stay out of `registry.json` because VTS, `ingest-gateway`, `sip-gateway`, and `bot-dispatcher` parse it as an array of apps. A missing projects document reads as `[]` and the first write creates it; the registry must still exist.

```json
[
  {
    "projectId": "8b0c5a52-6f0e-4d5e-9f3a-2f4d6c1b7e90",
    "name": "camera team",
    "createdAt": 1760900000,
    "members": [{ "email": "someone@example.com", "role": "owner", "addedAt": 1760900000 }],
    "legacySub": "accounts.google.com:1234..."
  }
]
```

`Projects::new` checks on every read and before every write: non-empty unique `projectId`, non-blank `name`, at least one `owner`, no email twice in a project, and unique non-empty `legacySub`.

### Roles

| Action | `member` | `owner` |
| --- | --- | --- |
| List the project's apps and members; create, rename, and delete apps; issue tokens; rotate secrets; manage stream keys; read usage, recordings, and recording search | ✓ | ✓ |
| Rename or delete the project; add or remove members; change roles | | ✓ |

The last owner can be neither removed nor demoted (`409 last_owner`). `Project::role_of` maps a caller's email to `Option<Role>`; every project route authorizes through it, and the per-app routes reach only apps in the projects it returns a role for.

### Apps from before projects
Before projects, each app was owned by one IAP `sub` (`App.sub`). `GET /api/projects` moves the caller's such apps (`sub == caller.sub`, no `projectId`) into a project named after their email, with them as its owner: it find-or-creates that project by `legacySub == caller.sub` in the projects document, then sets each app's `projectId` and clears its `sub` in the registry. A run that stopped between the two writes finds the same project again while the caller still owns it, and a finished run finds no apps to move, so the move converges however often it runs. If the caller was removed from that project or demoted in between, the run creates a new personal project and moves `legacySub` to it. Before the registry write it reads the projects again and stops (`503`) unless the destination still records `legacySub` with the caller as an owner. It ignores the per-email project cap so no app is left behind.

## Modules

| Module | Key types | Responsibility |
| --- | --- | --- |
| `identity.rs` | `Identity` (`Iap`, `Development`), `Caller` | Extracts the caller's `sub` and `Email`. `Iap` verifies `x-goog-iap-jwt-assertion` via `google_cloud::IapVerifier` (ES256, issuer `https://cloud.google.com/iap`, configured `aud`, 30 s skew, 60 s JWKS cache) and refuses an assertion without an email. `Development` returns a fixed `sub` and email locally; `Identity::new` rejects `Development` on Cloud Run and rejects both or neither. |
| `projects.rs` | `Projects`, `Project`, `Member`, `Role`, `Email` | The projects document and its rules (`Projects::new`), `Project::role_of`, and the `app_registry::Document` impl (a missing document reads as `[]`). |
| `projects/changes.rs` | `Denied` | Pure changes to the projects' rows (create, rename, delete, add member, change role, remove member, find-or-create the legacy project), each authorizing the caller through `role_of` inside `DocumentStore::update` and returning `Denied` instead of changing anything. |
| `migration.rs` | — | Moves a caller's apps from before projects into their personal project (see above). |
| `server.rs` | `run` | HTTP/1 server via `http_server::HttpServer`; security headers, CSRF checks on writes, static files, the route table, authentication of every `/api/` request before it is routed, and what the handlers share (app tokens, error codes). |
| `server/app_routes.rs` | — | Per-app routes: tokens, name, secret, deletion, stream keys, and usage. |
| `server/recording_routes.rs` | — | Per-app recording, replay, and transcript search routes, which call `recorder`. |
| `server/project_routes.rs` | — | Project, project app, and member routes; maps `Denied` to HTTP errors. |
| `input.rs` | — | Validates request bodies (rejects unknown fields). |
| `apps.rs` | — | Runs project-scoped app CRUD via `RegistryStore::update` (create, rename, token issue, secret rotate, delete, stream key create and delete); returns `None` for apps outside the caller's projects. |
| `usage.rs` | `ObservabilityClient` | Proxies `GET /api/usage` (`from`, `to`, `points` only) to `services/observability` ([`observability/architecture.md`](../observability/architecture.md)). |
| `recordings.rs` | `RecorderClient` | Calls `recorder`'s `GET /apps/{appId}/recordings`, `GET /apps/{appId}/recordings/{id}`, `GET /apps/{appId}/recordings/{id}/file`, `POST /apps/{appId}/recordings/{id}/publish`, `GET /apps/{appId}/recordings/{id}/transcript`, `GET /apps/{appId}/recordings/{id}/frames/{name}`, `GET /apps/{appId}/search`, and `POST /apps/{appId}/search/warm-up` ([`recorder/architecture.md`](../recorder/architecture.md)). Search and warm-up use a 60 s timeout; publish waits up to 60 s for the response headers and 240 s in total; other calls use 10 s. |
| `static_files.rs` | `StaticFiles` | Serves built web assets from `CONSOLE_STATIC_DIR` with strict path sanitization and extension allow-list. |
| `main.rs` | — | Loads config, reads the registry and the projects document once to fail fast, binds `0.0.0.0:$PORT`. |
| `web/` | React + Tailwind + Vite | Frontend SPA (`App.tsx`, `Sidebar.tsx`, `pages.tsx`, `members.tsx`, `projectSettings.tsx`, `usage.tsx`, `recordings.tsx`, `streamKeys.tsx`, `broadcastPreview.tsx`, `modals.tsx`). The sidebar switches projects, then apps of the selected project; the members and project settings pages hide owner-only controls when the project's `role` is `member`. Sends `X-Console-Request` on every API call; renders names and emails as React text (never raw HTML). Recording tiles show a 16:9 frame from the recording frames route at the top, named by the recording's `cover_frame` in the list response, falling back to an empty `bg-surface` box of the same size when `cover_frame` is null or the image fails to load (retried after 再読み込み). The `配信` page (internal id `streamKeys`) lazy-loads `moq-wasm` in `broadcastPreview.tsx`, so the SDK stays out of the other pages' bundle. It issues a short-lived subscribe-only token through `POST /api/apps/{appId}/tokens`, opens one `MoqSession` to `relayUrl`, watches `[appId]`, skips recorder replays (`.../recordings/<id>`) and bots (`bots` anywhere before the last namespace element), and shows one muted `<moq-player>` per live namespace with the stream key name when the namespace matches a key. `previewControls.tsx` overlays the console's own controls on the video instead of the SDK's `controls`: a microphone-icon mute toggle, and, while the player has a replayable window (about the last 60 s), a seek bar, ±5 s and a return-to-live button. The seek bar keeps its axis while held and passes `LivePlayer.seek` an absolute position clamped to the current window (the right end goes live); ±5 s use `LivePlayer.skip`. A namespace whose player fails shows a short message in its card. When the session closes or the watch fails, the preview reconnects with capped backoff (1 s doubling to 30 s, reset after a watch succeeds) and shows `再接続中`. A small error boundary around the lazy preview shows a reload message if the chunk fails to load. Leaving the page or switching app closes the watch, players, and session. The `録画` page lazy-loads `recordingPlayer.tsx` for a finished MoQ recording (`format === 'moq'`; an older answer without `format` stays MP4), keeping the SDK out of that page's bundle, and shows a `MoQ` badge in its tile and detail without the file table or byte count. The player issues a short-lived subscribe-only token, opens a `MoqSession` to `relayUrl`, calls `openRecording(session, '/api', appId, id)` without a token option so the console's IAP session authorizes the replay request, watches the replay prefix, shares one `BroadcastCatalog` per namespace between a `LivePlayer` and `readRecordedEvents` (a source whose catalog has not arrived after 10 s shows as failed), and puts the players in one `PlaybackGroup`. One tile per participant and content shows the source covering the position, hides screen shares while none of their sources plays, and shows a failed or empty source's state; captions come from `shownEvents`. Opening loads at once and auto-plays from the start or `startMs` (microseconds on the group's media clock, clamped to the known range) once every announced source is loaded or a bounded wait expires; a later `startMs` change seeks without reopening, and opening a search hit starts at the passage's `start_ms`. In a recording's detail (MoQ, or MP4 with `composite.mp4`), clicking a transcript line seeks to the line's `start_ms`, opening the player if needed; a paused player stays paused. Controls are play/pause, a seek bar with elapsed and total time, and a status or error line with 再試行 for replay or session failures. Unmounting, closing the detail, or changing the recording closes the replay, catalogs, players, and session, also while connecting and under React StrictMode double mounts. |

### Input & Resource Rules

**API input & limits**
- **App and project name** (`input.rs`): 1–64 chars after trimming, no control characters.
- **Member email** (`projects.rs`): trimmed and lowercased; one `@` between non-empty parts, no whitespace or control characters, at most 254 chars.
- **Namespace paths**: `""` or `/`-separated non-empty elements, max 255 chars. A stream key `namespace` must not be `""`.
- **Stream key name**: optional; when present, the app name rules.
- **Tokens**: 1 s to 24 h TTL; must specify `publish`, `subscribe`, or both.
- **App creation** (`apps.rs`): UUIDv4 `appId`, 32 random bytes (base64) `secret`, `projectId` set and no `sub`, max **20 apps per project** (VTS reads the whole registry every 5 s).
- **Projects** (`projects/changes.rs`): UUIDv4 `projectId`; an email belongs to at most **10 projects** (counted when it creates a project or is added to one; the move of apps from before projects ignores it); a project has at most **50 members**.
- **Stream key creation** (`apps.rs`): `sk_` + 16 random bytes (hex) `keyId`, 24 random bytes (base64url, no padding, 32 chars) `secret`, max **20 stream keys per app** (same reason). Registry apps only; temporary apps live outside the registry and get none.

**Static assets & UI**
- **Static files** (`static_files.rs`): Every path segment must be a plain filename (non-empty, no leading dot, `[A-Za-z0-9._-]`); `/` maps to `index.html`. Allowed types: HTML, JS, CSS, SVG, PNG, ICO, WOFF2, WASM. `assets/` files carry content hashes (`immutable`, 1 year); other static files are `no-cache`.
- **UI modals** (`web/modals.tsx`): Secrets and tokens are shown once; a secret modal stays open until the employee confirms saving it. The stream key modal builds the OBS (RTMPS server `rtmps://{ingestHost}/live`, stream key `<keyId>.<secret>`) and SRT (`srt://{ingestHost}:9000?streamid=%23!::u=<keyId>,m=publish&passphrase=<secret>`) settings from `ingestHost`, or shows only `keyId` and `secret` when `ingestHost` is `null`.

## Request Flow

```mermaid
sequenceDiagram
    participant B as Browser
    participant I as IAP
    participant S as server.rs
    participant D as identity.rs
    participant R as App Registry
    participant P as Projects document
    B->>I: GET /api/apps/{appId}/stream-keys
    I->>S: Request + x-goog-iap-jwt-assertion
    S->>D: caller(headers)
    alt missing or invalid assertion, or no email
        S-->>B: 401 {error: unauthenticated}
    end
    S->>P: load
    P-->>S: projects the caller's email has a role in
    S->>R: load
    alt either document unreadable
        S-->>B: 503 {error: registry_unavailable}
    end
    alt app outside those projects
        S-->>B: 404 {error: no_app}
    end
    S-->>B: 200 {streamKeys: [...]}
```

## API

| Route | Response & errors |
| --- | --- |
| `GET /api/me` | `200 {email, relayUrl, ingestHost}` |
| `GET /api/projects` | `200 {projects: [{projectId, name, createdAt, role}]}` (caller's projects only; moves the caller's apps from before projects first) |
| `POST /api/projects` `{name}` | `201 {project}` (caller is its owner); `400 too_many_projects` |
| `PATCH /api/projects/{projectId}` `{name}` | `200 {project}`; owner only |
| `DELETE /api/projects/{projectId}` | `204`; owner only; `409 project_has_apps` |
| `GET /api/projects/{projectId}/apps` | `200 {apps: [{appId, name, createdAt, rotatedAt}]}`; the project named `moq-wasm developer` also lists the Demo App (`appId: "demo"`, `demo: true`) |
| `POST /api/projects/{projectId}/apps` `{name}` | `201 {app, secret}`; `400 too_many_apps` at 20 apps |
| `GET /api/projects/{projectId}/members` | `200 {members: [{email, role, addedAt}], role}` (`role` is the caller's) |
| `POST /api/projects/{projectId}/members` `{email, role}` | `201 {member}`; owner only; `400 invalid_email`/`too_many_members`/`too_many_projects`; `409 already_member` |
| `PATCH /api/projects/{projectId}/members?email=` `{role}` | `200 {member}`; owner only; `404 no_member`; `409 last_owner` |
| `DELETE /api/projects/{projectId}/members?email=` | `204`; owner only; `404 no_member`; `409 last_owner` |
| `POST /api/apps/{appId}/tokens` `{publish?, subscribe?, ttlSeconds}` | `200 {token, expiresAt}`; `404 no_app` |
| `POST /api/apps/{appId}/secret` | `200 {app, secret}` (records `rotatedAt`); `404 no_app` |
| `PATCH /api/apps/{appId}` `{name}` | `200 {app}`; `404 no_app` |
| `DELETE /api/apps/{appId}` | `204`; `404 no_app` |
| `GET /api/apps/{appId}/stream-keys` | `200 {streamKeys: [{keyId, name, namespace, createdAt}]}`; `404 no_app` |
| `POST /api/apps/{appId}/stream-keys` `{namespace, name?}` | `201 {streamKey, secret}`; `400 too_many_stream_keys` at 20 keys; `404 no_app` |
| `DELETE /api/apps/{appId}/stream-keys/{keyId}` | `204` (revokes the key); `404 no_app`/`no_stream_key` |
| `GET /api/apps/{appId}/recordings` | `200` recording list (MP4 and MoQ) with each recording's `format`; `404 no_app`; `503 recorder_unavailable` |
| `GET /api/apps/{appId}/recordings/{id}/file?name=` | `302` to 15-min signed GCS URL; `400 no_name`; `404 no_app`/`no_file`; `503 recorder_unavailable` |
| `POST /api/apps/{appId}/recordings/{id}/publish` | `200` NDJSON replay stream from the recorder; `404 no_app`/`no_recording`; `409 recording_not_replayable`; `503 replay_busy`/`recorder_unavailable` |
| `GET /api/apps/{appId}/recordings/{id}/transcript` | `200` transcript JSON; `404 no_app`/`no_transcript`; `503 recorder_unavailable` |
| `GET /api/apps/{appId}/recordings/{id}/frames/{name}` | `200` JPEG thumbnail; `400 invalid_frame_name`; `404 no_app`/`no_frame`; `503 recorder_unavailable` |
| `GET /api/apps/{appId}/search?q=` | `200` search results JSON; `400 invalid_query`; `404 no_app`; `503 search_unavailable`/`search_failed`/`recorder_unavailable` |
| `POST /api/apps/{appId}/search/warm-up` | `204` after the recorder's embedding server answers; `404 no_app`; `503 search_failed`/`recorder_unavailable` |
| `GET /api/apps/{appId}/usage?from=&to=[&points=]` | `200` usage data; `400 invalid_range`; `404 no_app`; `503 observability_unavailable` |

`role` is `owner` or `member`. Project routes answer `404 no_project` to a caller who is not a member and `403 not_owner` to a member calling an owner-only route; per-app routes answer `404 no_app` for an app outside the caller's projects.

**Common errors**: `401 unauthenticated` (no verified `sub` and email), `400` (body validation failure), `503 registry_unavailable` (registry or projects read/write failure). Non-`GET` routes return `403 forbidden` unless `X-Console-Request` is present and any `Origin` header's host matches `Host`. The recording publish route also accepts a request without `X-Console-Request` when it carries `Sec-Fetch-Site: same-origin` and an `Origin` header's host matches `Host`, because the browser SDK's `openRecording` cannot send the console header.

## Downstream Service Access (Usage & Recordings)
- **Usage**: Console signs a 60 s token (`subscribe: ""`) with the app's secret and sends it to `observability`, which verifies via VTS and scopes the answer to that app. Operators view other cross-app and relay metrics in HyperDX.
- **Demo usage**: The public demos run as `anon` and `temp-*` apps, which have no registry entry. The project named `moq-wasm developer` (`apps::DEMO_PROJECT_NAME`) lists them together as the Demo App, a row the console adds to the answer and never stores; it has only `GET /api/apps/demo/usage`, and every other per-app route answers `404 no_app`. For that route the console signs a 60 s token without `publish` or `subscribe` with the registry's relay app secret, which `observability` requires on `/api/demo-usage`. Only members of a project with that name may read it, but project names are not unique, so any console user can create one: the name decides where the Demo App shows, not who may see it.
- **Recordings**: Same per-app token flow against `recorder`. Where the answer depends on why the recorder refused, the console reads the `error` code, not the status; any other code, or none, answers `search_failed` or `recorder_unavailable`. A code for something that does not exist (`no_recording`, `no_file`, `no_transcript`, `no_frame`) passes through as `404`. `/recordings` lists MP4 and MoQ recordings with their `format`. Video bytes bypass the console: `/file` fetches a signed Cloud Storage URL and responds with `302`, so `<video>` streams via range requests straight from GCS. The UI requests signed URLs lazily on play/open because `recorder` signs each via IAM. `/transcript` proxies `transcript.json` with the same app token and answers `404 no_transcript` when the recorder has none. `/frames/{name}` proxies a visual search thumbnail as `image/jpeg` with `Cache-Control: private, max-age=3600`, passing on its `400 invalid_frame_name` (the recorder alone says which names are valid; console itself refuses only empty, `.` and `..`, which its request URL cannot carry) and answering `404 no_frame` when it has none. `/search` proxies the recorder's app-level search with `q` URL-encoded; `invalid_query` and `search_unavailable` pass through, and a timeout, unreachable recorder, or other error answers `503 search_failed`. `/search/warm-up` proxies the recorder's embedding-server warm-up and answers `204`, or `503 search_failed` when it fails. `POST /recordings/{id}/publish` proxies the recorder's long-lived NDJSON replay stream with status `200`, the recorder's `Content-Type`, and the body unbuffered; dropping the browser's response drops the recorder response and releases the replay. The console first reads the recording's room from `GET /apps/{appId}/recordings/{id}` with the read token, then signs a token with `subscribe: ""`, `publish` limited to `<room>/recordings/{id}` (the namespaces of this replay), and the maximum TTL (`MAX_TOKEN_TTL_SECONDS`), because the recorder publishes the replay to the relay with this token and cannot renew it; the relay closes the session at expiry. `no_recording` and `replay_busy` pass through, and `recording_not_finished`, `recording_not_moq` and `recording_unreadable` become `recording_not_replayable`; an unreachable recorder, a timeout, or another error answers `503 recorder_unavailable`. Search and warm-up wait up to 60 s for the embedding server's cold start; the replay request waits up to 60 s for the response headers and 240 s in total; the other recorder calls keep 10 s. The recordings page calls warm-up when it opens for an app and whenever the search box gets focus (the server may have stopped again since), ignores its failure, and shows `検索の準備をしています` after 2 s of a running search.

## Configuration

| Variable | Purpose |
| --- | --- |
| `CONSOLE_IAP_AUDIENCE` | Expected IAP `aud` (`/projects/<num>/locations/<region>/services/<service>`) |
| `CONSOLE_DEV_SUB` / `CONSOLE_DEV_EMAIL` | Local fixed `sub` and email, set together (refused when `K_SERVICE` is set) |
| `CONSOLE_REGISTRY_FILE` | Local registry file path |
| `CONSOLE_REGISTRY_BUCKET` / `CONSOLE_REGISTRY_OBJECT` | Cloud Storage registry (object defaults to `registry.json`) |
| `CONSOLE_PROJECTS_FILE` | Local projects file path; required with `CONSOLE_REGISTRY_FILE` |
| `CONSOLE_PROJECTS_OBJECT` | Projects object in `CONSOLE_REGISTRY_BUCKET` (defaults to `projects.json`; must differ from the registry object) |
| `CONSOLE_STATIC_DIR` | Built frontend directory (`web/dist`); API-only if unset |
| `CONSOLE_RECORDER_URL` | Recorder base URL (recordings routes return `503` if unset) |
| `CONSOLE_OBSERVABILITY_URL` | Observability base URL (usage route returns `503` if unset) |
| `CONSOLE_RELAY_URL` | Relay URL shown in UI and allowed in the CSP's `connect-src` as both `https://` and `wss://` (`relayUrl` is `null` if unset) |
| `CONSOLE_RELAY_CONNECT_SRC` | Space-separated extra CSP `connect-src` sources appended after the `CONSOLE_RELAY_URL` origin (e.g. `https://*.example.com:443 wss://*.example.com:443` for per-pod relay hosts); list both schemes, since an `https://` source does not match `wss://`; values containing `;` or `,` or a bare `*` are rejected |
| `CONSOLE_INGEST_HOST` | `ingest-gateway` host the stream key modal builds encoder settings from (`ingestHost` is `null` if unset) |
| `PORT` | Listen port (default `8080`) |

## Container Image
`services/console/Dockerfile` builds the wasm module for `sdk/js` with pinned Rust and wasm-pack, builds `web/` (a workspace of the root npm project) with Node, and builds the Rust binary with `cargo-chef`, packaging them onto `distroless/cc` (`nonroot`, `CONSOLE_STATIC_DIR=/srv/console`, listening on `PORT`).

## Invariants

**Access & secrets**
- **Secret exposure**: Only `POST /api/projects/{projectId}/apps`, `POST /api/apps/{appId}/secret`, and `POST /api/apps/{appId}/stream-keys` return `secret`. No other response or log line carries secrets or tokens; internally signed tokens go only to `observability` or `recorder`, and one signed with the relay app's secret only to `observability`. The replay token (publish only to that recording's replay namespaces, subscribe `""`, maximum TTL) goes only to `recorder`; members can already issue a broader token through `POST /api/apps/{appId}/tokens`.
- **Membership**: Apps are accessible only when the caller's email has a role in the project named by the row's `projectId`; other apps return `404 no_app`, and no per-app route reaches the relay app (no `projectId`). A row with `sub` and no `projectId` is reachable by no one until its owner's next `GET /api/projects` moves it.
- **Identity source**: `sub` and `email` come only from a verified IAP assertion or (off Cloud Run) `CONSOLE_DEV_SUB` and `CONSOLE_DEV_EMAIL`. Member emails are persisted in the projects document, and `legacySub` on a project that apps from before projects moved into; all other IAP claims are discarded.
- **Owners**: Every project keeps at least one owner; `Projects::new` refuses any write that would leave one without.

**Cross-document races**
The projects document and the registry are written separately, so a change spanning both is not atomic:
- **Project deletion**: `DELETE /api/projects/{projectId}` reads the registry, then deletes the project. An app another member creates between the two is left with a `projectId` no project has: it keeps signing tokens but no one reaches it in the console until an operator edits the registry.
- **Membership checks**: per-app routes read the caller's projects, then change the registry. A member removed in between finishes that one request.
- **Moving apps from before projects**: the move rechecks its destination after the projects write, then writes the registry. A caller removed from it between the recheck and the registry write still moves their apps into it.

**HTTP & asset safety**
- **CSRF defense**: Cross-site pages cannot send `X-Console-Request` without a CORS preflight that the console never grants. The recording publish route also accepts a request without it only when `Sec-Fetch-Site: same-origin` and `Origin` matches `Host`; browsers set `Sec-Fetch-Site` and pages cannot forge it.
- **Security & cache headers**: Every response sets a same-origin CSP (allowing `'wasm-unsafe-eval'` for the browser SDK, media from `storage.googleapis.com` for signed recordings and `blob:` for generated subtitle tracks, and `connect-src` to self plus the relay origin derived from `CONSOLE_RELAY_URL` (as both `https://` and `wss://`) and any `CONSOLE_RELAY_CONNECT_SRC` sources, disallowing framing) and `X-Content-Type-Options: nosniff`. Non-static responses set `Cache-Control: no-store`, except proxied frame thumbnails (`private, max-age=3600`).
- **Static containment**: Path validation prevents escaping `CONSOLE_STATIC_DIR` or serving non-asset files (e.g., a local registry file).

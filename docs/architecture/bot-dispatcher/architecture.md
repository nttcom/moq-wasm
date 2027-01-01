# Design: `bot-dispatcher` Service for Launching Room Bots

## Status
Accepted (2026-11-18)

## Scope
`services/bot-dispatcher` starts, stops, and tracks room bots, affecting:
- `services/recorder`: `recorder bot` runs as a bot; `recorder serve` keeps read/replay APIs and drops start/stop. The bot creates and finishes its recording through `recorder serve` (its `--bot-listen` address), which launches the follow-up jobs ([recorder](../recorder/architecture.md) "Bot recordings").
- `examples/python/moq-*`: replaces `moq-bot-rooms`.
- `services/temporary-apps`: acts as app server for temporary apps.
- `crates/auth-token`: adds the `bots` launch claim.

## Context
Previously, `recorder serve` (`POST /recordings` with page JWT passed in `--token`) and `moq-bot-rooms` (`GET /rooms/{room}`) let pages start bots directly, causing four issues:
1. **End-user control**: Any page holding a room token could launch billable jobs.
2. **Credential leak**: Bots held the user's `publish`-capable token inside Cloud Run job overrides / process args.
3. **Token-bound lifetime**: Registered-app tokens could not be renewed by the bot, cutting off recordings at `exp`.
4. **No bot identity**: The relay saw identical tokens for users and bots.

## Decision

### Launch Flow & Roles
Bot launches are server-to-server: the app server decides and sends a short-lived **launch token**; `bot-dispatcher` launches the job and signs a scoped **bot token** when the bot calls back.

```mermaid
sequenceDiagram
    participant P as Page
    participant A as App Server (or temporary-apps)
    participant B as bot-dispatcher
    participant V as VTS
    participant J as Bot (Job)
    participant R as Relay
    P->>A: Request recorder for room X
    A->>B: POST /bots/recorder {namespace_prefix: X} + launch token
    B->>V: POST /verify
    V-->>B: appId, claims
    B->>B: Acquire (type, room) holder, mark starting
    B->>J: Launch job (bot id only)
    J->>B: POST /bots/recorder/{id}/token (ID token + binding key / bot key)
    B-->>J: Scoped 15 min bot token for X
    J->>R: connect, SUBSCRIBE_NAMESPACE X, PUBLISH_NAMESPACE X/bots/recorder
    R->>P: PUBLISH_NAMESPACE X/bots/recorder (UI shows REC)
    loop heartbeat
        J->>B: POST /bots/recorder/{id}/heartbeat
        B-->>J: {stop: false}
    end
    Note over J: No human member for grace period
    J->>R: close session
    J->>B: POST /bots/recorder/{id}/heartbeat {state: finished}
```

| Party | Holds | Responsibility |
| --- | --- | --- |
| App server | App secret | Authorizes bot launches; signs launch tokens |
| `temporary-apps` | Temporary app secret | Acts as app server for all temporary apps |
| `bot-dispatcher` | Registry read access + temp secret | Verifies launch tokens via VTS, launches jobs, signs bot tokens, tracks state |
| Bot | Bot ID + job identity | Joins room with bot token, sends heartbeats, exits on idle/stop |

Bots never see app secrets, launch tokens, or user tokens.

### Tokens & Bot Authentication
- **Launch token**: `auth_token::Claims` signed with app secret carrying `bots` (relative namespace prefix; `""` = app root; absent = denied). Carries no `publish`/`subscribe` (unusable on relay), lives ≤ 5 min, and cannot be a relay token (`isRelay`).
- **Bot token**: Signed by `bot-dispatcher` (`Claims::issued`) using `app_registry`'s shared rule: temporary apps resolve through `temporary_signing_secret` without reading the registry (a `temp-` ID without `BOT_DISPATCHER_TEMPORARY_APP_SECRET` is refused), and other apps resolve through `Apps::signing_secret` from a fresh `app-registry` read on every sign (relay apps are refused), so rotations/deletions take effect at next renewal. Lives 15 minutes; bots renew 5 min before expiry via relay in-session refresh (`moqt::TokenKeeper` / `moq_wasm.connect`). Refused once the bot is no longer running, was asked to stop, or reached its longest run; a bot that has not reported yet is refused only if its start was cancelled (see Start settlement).
  - `recorder`: `subscribe: <room>`, `publish: <room>/bots/recorder`
  - AI bots: `subscribe: <room>`, `publish: <room>/bots/<type>`
- **Bot authentication**: Bots start with only their bot ID (no secrets in args) and call `/token` and `/heartbeat` with the proof their launcher gave them. For bot types using a `local` or `kubernetes` launcher, a random per-bot key is passed via `BOT_DISPATCHER_BOT_KEY` env var: a child process's environment, or a Kubernetes Secret only the Job's container reads, so reading the Job's manifest does not reveal it. The bot sends that key alone as `Authorization: Bearer`. For the `cloud-run` and `cloud-run-service` launchers, a random per-bot binding key is passed via `BOT_DISPATCHER_BOT_BINDING_KEY`: a Cloud Run Job puts it in the execution's container environment override, which whoever can view the execution can read, and a Cloud Run service puts it in the launch request's JSON body, which only the service receives. In both cases the key alone never authenticates. The bot sends a Google ID token (`aud` = `BOT_DISPATCHER_PUBLIC_URL`, RS256 against Google JWKS, `email` in `BOT_DISPATCHER_JOB_SERVICE_ACCOUNT`) as `Authorization: Bearer` and the binding key in `X-Bot-Binding-Key`, binding that token to one bot. JWKS URL is configurable for unit tests.

### Bots in the Room
- **Presence namespace**: `<room>/bots/<type>` (4 elements under `<app>/<room>`), so 3-element participant logic ignores bots and usernames cannot collide. Pages detect bots directly from `PUBLISH_NAMESPACE` / `PUBLISH_NAMESPACE_DONE` instead of polling (`botNamespace`, `botTypeOf`, and `watchBroadcasts`'s `onBotChange` in `moq-wasm/media`).
- **Human member**: Any namespace under `<room>` not under reserved segments `bots` or `recordings`.
- **Auto-stop**: By default, bots exit after no human publisher is present for the grace period (including from startup), on `DELETE /bots/{type}/{id}` (a bot that has not yet called `/token` or `/heartbeat` ends as `finished` at once; otherwise the next heartbeat returns `{stop: true}`), at longest run, or on `SIGTERM`. Listeners who do not publish do not keep a room alive. A registered app server may opt out per launch with `stay_when_empty: true` (default `false`; not stored or returned on the bot record), passing `max_seconds` as `--grace-seconds` (`services/temporary-apps` refuses `stay_when_empty: true` with `403 forbidden`).

| Type | Grace period | Longest run |
| --- | --- | --- |
| `recorder` | `300 s` | `2 h` |
| AI bots | `30 s` | `1 h` |

### Launchers, State & API
- **Launchers**: Uses shared `crates/job-launcher` (`CloudRun` job execution with overridden args, `CloudRunService` request to a Cloud Run service that runs one bot for the life of the request, `Kubernetes` Job named after the bot ID, or `Local` child process; also used by `recorder serve` for its follow-up jobs). Alternative faster launchers can be added per bot type without changing the API.
- **Stateless service**: All state lives in an object store (`gs://` or `file://`): one JSON record per bot plus one holder per `(type, room)` pointing to the latest bot. Holders use `PutMode::Create` / conditional replace only after the prior bot is inactive and are never deleted, guaranteeing at most one active bot per `(type, room)` across any number of instances.
- **Start settlement**: `bots/<id>.start` is created with `PutMode::Create` to decide once whether a `starting` bot is `admitted` (its first `/token` or `/heartbeat`) or `cancelled` (`DELETE`, or a launcher error); the first writer wins across instances, and a cancelled bot is never admitted afterwards. Cancelling a `starting` bot writes its record as `finished` and removes it from the active index, so its room is free for a new bot at once; a bot admitted before `DELETE` keeps its room and learns of the stop at its next heartbeat. A bot gets its relay token only after being admitted, so a cancelled bot cannot join beside its replacement. A launcher can fail or time out after it created its job: a bot admitted by then keeps its room and the start answers `201` with it; otherwise the record turns `failed` and the room is free. A start writes its `starting` record before taking the room and deletes it if taking the room loses the race or errors. A start runs on its own task, so a caller who disconnects cannot leave it half done, and shutdown waits for it: requests and such starts together get 8 s after `SIGTERM`, within the 10 s Cloud Run allows.
- **Active index**: `active/<type>/<app>/<id>` holds an empty object per bot that may still be active, so `max_running`, `max_running_per_app` and `GET /bots?state=running` read only those instead of every room holder ever written (holders stay as the room history the room routes report). Launch writes the entry after the record and before launching; a bot's heartbeat rewrites it while the bot has not ended and deletes it when it reports `finished`/`failed` (as does a launcher error before admission); reads drop entries whose bot is silent past the timeouts below. Rewriting on every heartbeat indexes bots launched before the index existed within one heartbeat of deploy. One instance counts for both limits (one listing) and writes the entry for one launch at a time (the launch itself is not serialized); concurrent launches of one type on different instances can still briefly exceed them.
- **Heartbeat & output**: States (`starting`, `running`, `stopping`, `finished`, `failed`) and an optional type-specific JSON object `output` are written only by `bot-dispatcher` from heartbeats, which cannot report `starting` (omitting `output` or sending `null` clears it, so bots include it on every heartbeat; non-objects return `400 invalid_request`; `recorder` reports `{"recording_id": "<id>"}`). A heartbeat that ends the bot always writes its record; any other one replaces only the version it read, so a late one cannot revive an ended bot and answers `410` (a `file://` store has no conditional replace and keeps the last write). A bot silent for **90 s** (or **5 min** before its first heartbeat, allowing ~2 min first-run image import) is marked `failed` and replaceable. `recorder` keeps its own recording/file metadata separately for `recorder serve`.

| Route | Caller | Response |
| --- | --- | --- |
| `POST /bots/{type}` `{namespace_prefix, options?, stay_when_empty?}` | App server | `201` bot; `400 invalid_options`; `409` already running in room; `503` at limit |
| `GET /bots?namespace_prefix=` | App server | `{"bots": […]}` latest bot per configured type in room (type-name order) |
| `GET /bots?namespace_prefix=&state=running` | App server | `{"bots": […]}` the app's bots that have not ended in rooms at or under the prefix (`namespace_prefix=<app>` for the whole app; type-name then launch order); other `state` values `400` |
| `GET /bots/{type}?namespace_prefix=` | App server | Room's latest bot of `{type}` |
| `GET /bot-types/{type}` | App server | `{"choices": [{"id", "label", "options"}], "options": {"<key>": [...]}}` selectable option sets and option allow-list of the type (`[]` and `{}` if none); unknown type `404` |
| `GET /bots/{type}/{id}` | App server | Bot record |
| `DELETE /bots/{type}/{id}` | App server | `202`; a bot that has not called in yet ends as `finished` at once (room free, later `/token` and `/heartbeat` answer `410`), any other stops on its next heartbeat |
| `POST /bots/{type}/{id}/token` | Bot | Fresh bot token |
| `POST /bots/{type}/{id}/heartbeat` `{state, error?, output?}` | Bot | `{stop}` |

Unknown types or type/ID mismatches return `404`. App comes from the launch token's `appId`; `SignedToken::permits` checks `bots` covers `namespace_prefix`. `GET /bot-types/{type}` is not room-scoped: any launch token carrying a `bots` claim may read it. `/bots/{type}/{id}` authenticates the launch token (`VtsClient::authenticate`) before the lookup and answers a bot outside its `bots` claim with the same `404` as a missing one, so no caller can probe for IDs. `/token` and `/heartbeat` answer an unknown bot ID with the `401` of wrong credentials, since the credentials live in the record. Relay URL, store, and limits are server-configured; no CORS headers are sent (server-to-server only).

### Temporary apps
`temporary-apps` holds the temporary app secret and serves as app server for all temporary apps:
- Exposes the app-server `/bots/{type}` and `GET /bot-types/{type}` routes to pages authenticated with their own `Authorization: Bearer` token.
- Verifies the page token (as in `POST /tokens/refresh`), mints a launch token (`bots` = `""`, whole app root), and forwards to `bot-dispatcher`.
- Enforces allowed types (`TEMPORARY_APPS_BOT_TYPES`), fixed-window rate limits per IPv4 address or IPv6 /64, and refuses `stay_when_empty: true` with `403 forbidden`.

### Configuration & Modules
`BOT_DISPATCHER_TYPES` maps type names to JSON configs:
```json
{
  "recorder": {
    "launcher": { "kind": "cloud-run", "job": "projects/<p>/locations/<r>/jobs/<job>" },
    "args": ["bot"],
    "grace_seconds": 300,
    "max_seconds": 7200,
    "max_running": 5,
    "options": {
      "layout": ["combined", "per-track"],
      "composite": [true, false],
      "format": ["mp4", "moq"],
      "transcribe": ["cohere-transcribe-2"],
      "transcribe_language": ["ja", "en"]
    }
  },
  "transcriber": {
    "launcher": { "kind": "cloud-run", "job": "projects/<p>/locations/<r>/jobs/transcriber" },
    "args": ["bot", "--asr", "haas-ja=https://asr.example"],
    "grace_seconds": 30,
    "max_seconds": 3600,
    "max_running": 2,
    "choices": [
      { "id": "haas-ja", "label": "Haas-ja (GPU)", "options": { "asr": "haas-ja" } },
      { "id": "haas-ja-intended", "label": "Haas-ja intended (GPU)",
        "options": { "asr": "haas-ja", "style": "intended" } }
    ]
  }
}
```
- **Local launcher**: Use `{"kind": "local", "program": "<path>"}` for local dev.
- **Kubernetes launcher**: `{"kind": "kubernetes", "job": <batch/v1 Job manifest>}` creates that Job in `bot-dispatcher`'s own namespace with the bot's arguments appended to its first container's (malformed manifests fail startup). Its `metadata.generateName` plus the 32-character bot ID must fit a Job name (63 characters).
- **Cloud Run service launcher**: `{"kind": "cloud-run-service", "url": "https://<service>"}` sends `POST <url>/run` with a Google ID token whose audience is `url` and a JSON body carrying `args` and `env`. The caller's service account needs `run.routes.invoke` on the service. The service runs one bot per instance (concurrency 1), answers `409` when its instance already runs a bot, and keeps the response stream open until the bot exits.
- **Option allow-list (`options`)**: Optional map from option key to non-empty array of allowed JSON scalars (malformed tables fail startup). `GET /bot-types/{type}` returns the table for pages to render (`{}` if none). `POST /bots/{type}` returns `400 invalid_options` before taking the room on non-objects, unknown keys, or unlisted values (cross-option checks like `composite: true` + `format: "moq"` stay in the bot; types without a table forward unchecked).
- **Selectable choices (`choices`)**: Optional non-empty array of `{id, label, options}` (mutually exclusive with `options`; unique `[a-z0-9.-]` IDs, non-empty labels and object options; malformed lists fail startup). With choices, `POST /bots/{type}` accepts only an `options` object exactly equal to one choice's `options` (omitted options is `400 invalid_options`), and `GET /bot-types/{type}` returns the list for pages to render.
- **CLI args & spend bounds**: Bots receive `args` + `--bot-type`, `--bot-id`, `--bot-dispatcher-url`, `--namespace-prefix`, `--grace-seconds` (`max_seconds` when `stay_when_empty: true`), `--max-seconds`, and optional `--options <JSON>`. `max_running` bounds a type across apps and `max_running_per_app` (1 to `max_running`, else startup fails; half of `max_running` rounded up when omitted) one app's share of it, so that no app takes every bot. All temporary apps (`temp-…`) count as one app, because one person can create many. No opening hours: these limits, idle grace (unless `stay_when_empty: true`), `max_seconds`, and the Job quota when the deployment sets one (Helm `jobs.quota`, a cap on the Job Pods' requests) bound spend.

| Env var | Purpose |
| --- | --- |
| `PORT` | Listen port (default `8098`) |
| `BOT_DISPATCHER_PUBLIC_URL` | Callback URL for bots and ID token `aud` |
| `BOT_DISPATCHER_VTS_URL` | VTS endpoint for launch tokens |
| `BOT_DISPATCHER_STORE_URL` | Bot state store (`gs://` or `file://`) |
| `BOT_DISPATCHER_REGISTRY_FILE` / `BOT_DISPATCHER_REGISTRY_BUCKET` + `BOT_DISPATCHER_REGISTRY_OBJECT` | App registry (read once at startup, retried for up to 60 s while Cloud Storage is unreachable; re-read per bot-token sign; [tolerant of bad rows](../app-registry/architecture.md#invariants)) |
| `BOT_DISPATCHER_TEMPORARY_APP_SECRET` | Secret for temporary app bot tokens |
| `BOT_DISPATCHER_JOB_SERVICE_ACCOUNT` | Comma-separated allowed Cloud Run bot service accounts |
| `BOT_DISPATCHER_GOOGLE_CERTS_URL` | JWKS URL for ID tokens (default Google) |
| `BOT_DISPATCHER_INSECURE_SKIP_AUTH` | `true` skips auth/registry and returns `null` bot token (local/E2E unauthenticated relay only) |

| Module | Key type | Responsibility |
| --- | --- | --- |
| `bot_types.rs` | `BotTypes` | Parses `BOT_DISPATCHER_TYPES`, launchers, limits, and optional `options` table or `choices` |
| `launch_auth.rs` | `LaunchAuth` | Verifies launch tokens via `VtsClient` (≤ 5 min, non-relay, `bots` covers room) |
| `startup.rs` | `retry_while_unreachable` | Retries the first registry read until a new instance's network is up |
| `signer.rs` | `BotTokenSigner` | Signs bot tokens using `app-registry`'s shared signing secret rule, refusing relay apps |
| `store.rs` | `BotStore` | Persists bot records, stop flags, room holders, active index, start settlement |
| `bots.rs` | `Bots` | Start/list (all types, one, or active bots)/stop, bot token/heartbeat auth (key or ID token with a binding key) |
| `server.rs` | `run`, `Server` | HTTP routes on `HttpServer` under `bot_dispatcher.request` span, and the shutdown drain |

## Consequences, Alternatives & Open Questions

### Consequences
- **Positive**: Operators control launches; bots get scoped renewable tokens with no standalone credentials in args; bots are distinguishable by token and `bots/<type>` namespace; centralized limits.
- **Negative**: 24/7 operation relies on a Job quota being set; registered apps need a server; `bot-dispatcher` becomes the third service holding app secrets (after VTS and console); adds RS256 JWKS verification; a Job's cold start (Pod scheduling and image pull) is slower than warm services.

### Alternatives Considered
- **Forward page tokens**: Retains all four Context problems.
- **Join relay with launch token**: Prevents renewal without long-lived dual-purpose tokens.
- **Jobs read registry directly**: Exposes every app secret to every bot job and duplicates signing in Python.
- **Pass renewal key in args/store**: A key that authenticates alone in execution overrides or a job with store access would let any job act as another bot; the Cloud Run binding key is instead paired with the job's Google ID token and only binds that token to one bot.
- **Browser calls `bot-dispatcher` directly for temp apps**: Duplicates CORS and temp-token handling inside `bot-dispatcher`.

### Open Questions
- Opt-in page-token bot launches for serverless registered apps (deferred until requested).

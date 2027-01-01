# bot-dispatcher

Launches and manages room bots (recorder, AI bots) on behalf of your app server. Design: [architecture.md](../../docs/architecture/bot-dispatcher/architecture.md).

## Flow

Browsers never call `bot-dispatcher` directly. Your page asks your app server, which authorizes the user and calls `bot-dispatcher` with a short-lived launch token signed using the app's secret:

```mermaid
sequenceDiagram
    participant P as Your page
    participant S as Your app server
    participant D as bot-dispatcher
    participant B as Bot
    participant R as Relay
    P->>S: start bot in room (your API)
    S->>D: POST /bots/recorder + launch token
    D-->>S: 201 bot record
    D->>B: launch
    B->>D: fetch token, then periodic heartbeat
    B->>R: join room
```

For temporary apps (which have no app server), `services/temporary-apps` proxies these requests.

## Launch token

HS256 JWT signed with the UTF-8 bytes of your app's secret (same signing as [client tokens](../console/README.md#signing-tokens-on-your-own-server)):

| Claim | Value |
| --- | --- |
| `appId` | Your app's `appId` |
| `bots` | Allowed room path prefix under `appId` (`team-a` covers `<appId>/team-a/**`; `""` covers the whole app) |
| `iat`, `exp` | Unix seconds; `exp - iat` must be ≤ 5 minutes |

Omit `publish` and `subscribe` so a leaked launch token cannot join a room. Sign a fresh token per request.

Python:

```python
import base64, hashlib, hmac, json, time

def b64url(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()

def launch_token(app_id: str, secret: str, bots: str = "") -> str:
    now = int(time.time())
    claims = {"appId": app_id, "bots": bots, "iat": now, "exp": now + 60}
    signing_input = b64url(b'{"alg":"HS256"}') + "." + b64url(json.dumps(claims).encode())
    signature = hmac.new(secret.encode(), signing_input.encode(), hashlib.sha256).digest()
    return signing_input + "." + b64url(signature)
```

Node.js:

```js
import { createHmac } from 'node:crypto'

const b64url = (data) => Buffer.from(data).toString('base64url')

function launchToken(appId, secret, bots = '') {
  const now = Math.floor(Date.now() / 1000)
  const claims = { appId, bots, iat: now, exp: now + 60 }
  const signingInput = `${b64url('{"alg":"HS256"}')}.${b64url(JSON.stringify(claims))}`
  const signature = createHmac('sha256', secret).update(signingInput).digest('base64url')
  return `${signingInput}.${signature}`
}
```

## API

Pass the launch token as `Authorization: Bearer <token>` on the routes below (`namespace_prefix` is `<appId>/<room>`; `options` is optional and type-specific; `stay_when_empty` is an optional boolean, default `false`):

| Route | Response |
| --- | --- |
| `POST /bots/{type}` `{"namespace_prefix", "options", "stay_when_empty"}` | `201` bot record |
| `GET /bots?namespace_prefix=` | `200 {"bots": […]}` latest bot of each configured type that had one in that room (type-name order; `[]` if none) |
| `GET /bots?namespace_prefix=&state=running` | `200 {"bots": […]}` bots of the token's app that have not ended (`starting`, `running`, `stopping`) in rooms at or under the prefix; pass `namespace_prefix=<appId>` to list the whole app (type-name, then launch order) |
| `GET /bot-types/{type}` | `200 {"choices": [{"id", "label", "options"}], "options": {key: [values]}}` selectable option sets (`[]` if none) and the option allow-list (`{}` if none), or `404` |
| `GET /bots/{type}?namespace_prefix=` | `200` latest bot for that room/type, or `404` |
| `GET /bots/{type}/{id}` | `200` bot record |
| `DELETE /bots/{type}/{id}` | `202`; a bot that has not called in yet ends as `finished` at once, any other stops on its next heartbeat |
| `GET /healthz` | `200 {"status": "ok"}` |

```
POST /bots/recorder
Authorization: Bearer eyJhbGci...
Content-Type: application/json
{ "namespace_prefix": "<appId>/weekly-sync", "options": { "composite": true } }

201 Created
{
  "id": "0d90e0a9221b4d7ea633c39dc451d129",
  "type": "recorder",
  "namespace_prefix": "<appId>/weekly-sync",
  "state": "starting",
  "created_at_ms": 1795007144545,
  "updated_at_ms": 1795007144545
}
```

While a bot's latest heartbeat reports a type-specific JSON object as `output`, `GET` responses include `"output"` (absent otherwise, so a `201` has it only when the launcher failed after the bot reported); a bot that wants it shown sends it with every heartbeat. For example, a running recorder returns `"output": {"recording_id": "1795007144545-a1b2c3"}`.

| Status | `error` | Meaning |
| --- | --- | --- |
| `400` | `invalid_request` | Invalid JSON body (e.g. non-boolean `stay_when_empty`), missing `namespace_prefix`, or a `state` other than `running` |
| `400` | `invalid_room` | `namespace_prefix` has fewer than 2 segments or an empty segment |
| `400` | `invalid_options` | `options` is not an object, names an unlisted key, or uses a disallowed value for a type with an `options` table, or does not equal one of a type's `choices` (creates no bot) |
| `401` | `unauthorized` | Missing `Authorization: Bearer` header |
| `401` | `invalid_token` | Signature verification failed |
| `401` | `invalid_token_lifetime` | Expired, lifetime > 5 min, missing `iat`/`exp`, or empty segment in `bots` |
| `403` | `forbidden` | `bots` claim missing or doesn't cover the room, or app is a relay |
| `404` | `not_found` | Unknown bot type or bot ID (including `/bot-types/{type}`); on `/bots/{type}/{id}` also a bot the token may not manage, so a token check failing answers `401` and an out-of-scope bot `404` whether or not the ID exists |
| `401` | `unauthorized` | `/token` or `/heartbeat` without the bot's key or ID token, or for an unknown bot ID |
| `410` | `ended` | `/token` or `/heartbeat` for a bot that has ended; `/token` also once a bot that has reported was asked to stop or reached its longest run (it still reports `finished` to free its room) |
| `409` | `conflict` | A bot of this type is already active in the room |
| `503` | `full` | This type's `max_running` limit, or the caller's app's `max_running_per_app` limit, is reached |
| `500` | `internal_error` | Launch or store failure (query `GET /bots/{type}?namespace_prefix=` before retrying; only a launcher error before the bot called in attempts to mark it `failed`; after it called in, the launch answers `201`) |
| `503` | `vts_unavailable` | VTS unreachable; retry |

## Bot states

| `state` | Meaning |
| --- | --- |
| `starting` | Launched, awaiting first report |
| `running` | Active in the room |
| `stopping` | `DELETE` received after the bot first called in, awaiting its next heartbeat |
| `finished` | Exited cleanly |
| `failed` | Launch failed, crashed, or timed out (see `error`) |

- A bot is marked `failed` (`the bot stopped reporting`) if it misses heartbeats for 90 s or fails to report within 5 min of launch, freeing the room to start another.
- Bots exit automatically after `grace_seconds` with no active publishers (including at startup) or after `max_seconds`. Because a bot only sees publishing members, a room of listeners counts as empty; an app server that manages room lifetime can pass `"stay_when_empty": true` (sets `--grace-seconds` to `max_seconds`, not stored or returned in the bot record) so an empty room does not end the bot: the app server ends it with `DELETE /bots/{type}/{id}`, and `max_seconds` still applies. `services/temporary-apps` rejects `stay_when_empty: true` with `403 forbidden`.

## Bot types and options

Deployed types come from `BOT_DISPATCHER_TYPES`. Built-in bots:

| Type | Purpose | `options` |
| --- | --- | --- |
| `recorder` | Records every participant ([`services/recorder`](../recorder/README.md)) | `layout`: `combined` (default) or `per-track`; `composite`: `true` to also mix everyone into `composite.mp4` (default `false`); `format`: `mp4` (default) or `moq` (replayable through the relay); `transcribe`: `cohere-transcribe-2` to also transcribe the recording (default off); `transcribe_language`: ISO 639-1 code of the speech (default `ja`) |
| `transcriber` | Live captions ([`moq-meeting-transcriber`](../../examples/python/moq-meeting-transcriber/README.md)) | `asr`: `whisper` (default) or another configured recognizer; pages usually read the offered choices from `GET /bot-types/transcriber` |
| `chat-moderation` | Chat moderation ([`moq-chat-moderation`](../../examples/python/moq-chat-moderation/README.md)) | — |
| `camera-detection` | Camera Q&A and bounding boxes ([`moq-camera-detection`](../../examples/python/moq-camera-detection/README.md)) | — |
| `ptz-tracking` | PTZ camera auto-tracking ([`moq-ptz-tracking`](../../examples/python/moq-ptz-tracking/README.md)) | — |
| `voice-agent` | Conversational voice agent ([`moq-ai-voice-agent`](../../examples/python/moq-ai-voice-agent/README.md)) | — |

If a type defines an `options` table in `BOT_DISPATCHER_TYPES`, `POST /bots/{type}` rejects non-object `options`, unknown keys, or disallowed values with `400 invalid_options` without creating a bot (omitted/`null` `options` or a subset of keys pass). Types without a table forward `options` unchecked. `GET /bot-types/{type}` returns the table as `options` so pages can render it. Cross-option constraints cannot be expressed in the table, so invalid combinations (such as `composite: true` with `format: "moq"`) still launch and put the bot in `failed` with the reason in `error`.

A type may instead define `choices`, a non-empty array of `{"id", "label", "options"}` (mutually exclusive with `options`). `POST /bots/{type}` then accepts only an `options` object exactly equal to one choice's `options` (omitted options is `400 invalid_options`), and `GET /bot-types/{type}` returns them in `choices` for pages to render. Choice IDs are unique `[a-z0-9.-]` strings, labels non-empty, and options objects; malformed lists fail startup.

Note: a recorder bot's `id` differs from its recording ID. Once the recording exists, the bot reports `"output": {"recording_id": "<id>"}` (absent if it fails before creating the recording); pass `output.recording_id` to `GET /apps/{app}/recordings/{id}` on `recorder serve` (`{app}` is the first element of the room) (or list via `GET /recordings?namespace_prefix=`).

## Room namespace

Bots join with a 15-minute token, renewed while they run, that subscribes to `<room>` and publishes only under `<room>/bots/<type>`. Pages detect bot arrival/departure via `PUBLISH_NAMESPACE` / `PUBLISH_NAMESPACE_DONE` on that prefix, so avoid naming user participants `bots`.

## Configuration

| Variable | Default | Meaning |
| --- | --- | --- |
| `BOT_DISPATCHER_PUBLIC_URL` | required | Callback URL for bots and Google ID token audience |
| `BOT_DISPATCHER_TYPES` | required | JSON map of bot types (see below) |
| `BOT_DISPATCHER_STORE_URL` | required | `gs://<bucket>/<prefix>` or `file:///<dir>/` (`file://` has no locking; single instance only) |
| `BOT_DISPATCHER_VTS_URL` | required* | VTS `/verify` endpoint |
| `BOT_DISPATCHER_REGISTRY_FILE` | unset | Local app registry file used to sign bot tokens (this or bucket required*) |
| `BOT_DISPATCHER_REGISTRY_BUCKET`, `BOT_DISPATCHER_REGISTRY_OBJECT` | unset, `registry.json` | Cloud Storage app registry |
| `BOT_DISPATCHER_TEMPORARY_APP_SECRET` | unset | Signing secret for temporary apps (unset disables temporary-app bot tokens) |
| `BOT_DISPATCHER_JOB_SERVICE_ACCOUNT` | unset | Comma-separated Cloud Run bot service accounts (unset allows only `local` and `kubernetes` bots) |
| `BOT_DISPATCHER_INSECURE_SKIP_AUTH` | unset | `true` skips auth and issues no bot token (local dev only) |
| `PORT` | `8098` | Listen port |

\*Not required when `BOT_DISPATCHER_INSECURE_SKIP_AUTH=true`. Logging/OTLP use `BOT_DISPATCHER_STDOUT_FILTER` and standard `OTEL_*` variables (`crates/telemetry-otlp`).

`BOT_DISPATCHER_TYPES` example:

```json
{
  "recorder": {
    "launcher": { "kind": "cloud-run", "job": "projects/<p>/locations/<r>/jobs/<job>" },
    "args": ["bot", "--recorder-url", "https://<recorder serve --bot-listen>", "--relay", "https://relay.example.com:4433", "--store", "gs://<bucket>/recordings"],
    "grace_seconds": 300,
    "max_seconds": 7200,
    "max_running": 4,
    "options": {
      "layout": ["combined", "per-track"],
      "composite": [true, false],
      "format": ["mp4", "moq"],
      "transcribe": ["cohere-transcribe-2"],
      "transcribe_language": ["ja", "en"]
    }
  }
}
```

- `launcher`: `{"kind": "cloud-run", "job": ...}` (requires `run.jobs.runWithOverrides`), `{"kind": "cloud-run-service", "url": "https://<service>"}` (requires `run.routes.invoke`), `{"kind": "kubernetes", "job": <batch/v1 Job manifest>}` or `{"kind": "local", "program": <path>}`.
- A `cloud-run-service` bot lives inside one HTTP request, so keep `max_seconds` at least 60 s below the service's request timeout (at most 3600 s on Cloud Run). A bot cut off by the timeout may stop without a last report, and its instance answers the next launch with `409` until the bot has ended.
- A `kubernetes` bot is a Job in `bot-dispatcher`'s own namespace: the manifest with `args` and the arguments below appended to its first container's, named `metadata.generateName` followed by the bot ID (keep the prefix within 31 characters). The service account of `bot-dispatcher` needs to create Jobs and Secrets and to delete Jobs there; [`deploy/helm`](../../deploy/helm) sets this up.
- `max_running`: how many bots of the type run at once, across all apps.
- `max_running_per_app` (optional): how many of those one app may run; half of `max_running`, rounded up, when omitted, so that no app takes every one. All temporary apps count as one app. A value of 0 or above `max_running` fails startup.
- `options` (optional): map from option name to a non-empty array of allowed JSON scalars (string, boolean, number). Malformed tables fail startup.
- `choices` (optional): non-empty array of `{"id", "label", "options"}` (mutually exclusive with `options`). Malformed lists fail startup.
- `bot-dispatcher` appends `--bot-type`, `--bot-id`, `--bot-dispatcher-url`, `--namespace-prefix`, `--grace-seconds` (`max_seconds` when `stay_when_empty` is `true`), `--max-seconds`, and (if present) `--options <JSON>` to `args`.
- `local` and `kubernetes` bots receive their auth key in `BOT_DISPATCHER_BOT_KEY` (for `kubernetes` from a Secret deleted with the Job), which they send alone as the bearer. `cloud-run` and `cloud-run-service` bots receive a per-bot binding key in `BOT_DISPATCHER_BOT_BINDING_KEY` (for `cloud-run` as an execution environment override, for `cloud-run-service` in the launch request body) and must send it in `X-Bot-Binding-Key` alongside their Google ID token bearer; the key alone is refused.

A type whose pages choose among option sets declares them as `choices`, for example:

```json
{
  "transcriber": {
    "launcher": { "kind": "local", "program": "<path>" },
    "args": ["-m", "moq_meeting_transcriber.bot", "--asr", "haas-ja=<URL>"],
    "grace_seconds": 30,
    "max_seconds": 3600,
    "max_running": 2,
    "choices": [
      { "id": "haas-ja", "label": "Haas-ja (GPU)", "options": { "asr": "haas-ja" } },
      { "id": "haas-ja-intended", "label": "Haas-ja intended (GPU)",
        "options": { "asr": "haas-ja", "style": "intended" } },
      { "id": "haas-ja-ternary", "label": "Haas-ja v1.5 Ternary (CPU)",
        "options": { "asr": "haas-ja-ternary" } }
    ]
  }
}
```

## Running locally

With an unauthenticated local relay running, build the recorder (`cargo build -p recorder`), start `recorder serve`, and in another terminal start `bot-dispatcher`:

```shell
target/debug/recorder serve --insecure-skip-auth --relay https://127.0.0.1:4433 --insecure-skip-tls-verify \
  --store file://$PWD/recordings/store/ --bot-listen 127.0.0.1:8097
```

```shell
BOT_DISPATCHER_PUBLIC_URL=http://127.0.0.1:8098 \
BOT_DISPATCHER_STORE_URL=file://$PWD/recordings/bots/ \
BOT_DISPATCHER_INSECURE_SKIP_AUTH=true \
BOT_DISPATCHER_TYPES='{"recorder": {"launcher": {"kind": "local", "program": "target/debug/recorder"},
  "args": ["bot", "--recorder-url", "http://127.0.0.1:8097", "--relay", "https://127.0.0.1:4433", "--insecure-skip-tls-verify", "--store", "file://'$PWD'/recordings/store/"],
  "grace_seconds": 300, "max_seconds": 7200, "max_running": 4}}' \
  cargo run -p bot-dispatcher

curl -X POST http://127.0.0.1:8098/bots/recorder \
  -H 'Content-Type: application/json' -d '{"namespace_prefix": "anon/research"}'
```

`compose.demo.yml --profile voice-agent` runs `bot-dispatcher` with the voice agent.

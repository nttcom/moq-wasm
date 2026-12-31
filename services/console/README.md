# console

Backend for the internal MoQ console. Runs behind IAP on Cloud Run, reads user identity (`sub` and email) from the IAP assertion, and manages projects, their members, and their apps in `app-registry`. A member is matched by email and is an `owner` or a `member`; owners also rename and delete the project and manage its members. Design: [architecture.md](../../docs/architecture/console/architecture.md).

## API

| Route | Body | Response |
| --- | --- | --- |
| `GET /api/me` | | `{ "email": …, "relayUrl": …, "ingestHost": … }` |
| `GET /api/projects` | | `{ "projects": [{ "projectId", "name", "createdAt", "role" }] }` |
| `POST /api/projects` | `{ "name": "camera team" }` | `201 { "project": … }` (`400` above 10 projects per email) |
| `PATCH /api/projects/{projectId}` | `{ "name": "cameras" }` | `{ "project": … }` (owner only) |
| `DELETE /api/projects/{projectId}` | | `204` (owner only; `409` while it has apps) |
| `GET /api/projects/{projectId}/apps` | | `{ "apps": [{ "appId", "name", "createdAt", "rotatedAt" }] }` |
| `POST /api/projects/{projectId}/apps` | `{ "name": "camera site 1" }` | `201 { "app": …, "secret": … }` (`400` above 20 apps per project) |
| `GET /api/projects/{projectId}/members` | | `{ "members": [{ "email", "role", "addedAt" }], "role": … }` |
| `POST /api/projects/{projectId}/members` | `{ "email": "someone@example.com", "role": "member" }` | `201 { "member": … }` (owner only; `400` above 50 members) |
| `PATCH /api/projects/{projectId}/members?email=<email>` | `{ "role": "owner" }` | `{ "member": … }` (owner only; `409` for the last owner) |
| `DELETE /api/projects/{projectId}/members?email=<email>` | | `204` (owner only; `409` for the last owner) |
| `POST /api/apps/{appId}/tokens` | `{ "publish": "cam1", "subscribe": "", "ttlSeconds": 3600 }` | `{ "token": "eyJ…", "expiresAt": 1760903600 }` |
| `POST /api/apps/{appId}/secret` | | `{ "app": …, "secret": … }` (invalidates earlier tokens) |
| `PATCH /api/apps/{appId}` | `{ "name": "studio" }` | `{ "app": … }` |
| `DELETE /api/apps/{appId}` | | `204` |
| `GET /api/apps/{appId}/stream-keys` | | `{ "streamKeys": [{ "keyId", "name", "namespace", "createdAt" }] }` |
| `POST /api/apps/{appId}/stream-keys` | `{ "namespace": "live/obs", "name": "studio" }` | `201 { "streamKey": …, "secret": … }` (`400` above 20 keys per app) |
| `DELETE /api/apps/{appId}/stream-keys/{keyId}` | | `204` (revokes the key) |
| `GET /api/apps/{appId}/usage` | | Usage stats proxied from `CONSOLE_OBSERVABILITY_URL` (`503` if unset) |
| `GET /api/apps/{appId}/recordings` | | Recording list (MP4 and MoQ) with each recording's `format`, proxied from `CONSOLE_RECORDER_URL` (`503` if unset) |
| `GET /api/apps/{appId}/recordings/{id}/file?name=<name>` | | `302` redirect to signed Cloud Storage URL from `CONSOLE_RECORDER_URL` |
| `POST /api/apps/{appId}/recordings/{id}/publish` | | `200` NDJSON replay stream proxied from `CONSOLE_RECORDER_URL` (`404 no_recording`, `409 recording_not_replayable`, `503 replay_busy`/`recorder_unavailable`) |
| `GET /api/apps/{appId}/recordings/{id}/frames/{name}` | | Visual search thumbnail JPEG proxied from `CONSOLE_RECORDER_URL` (`404` when missing, `400` for an invalid name) |
| `GET /api/apps/{appId}/search?q=<text>` | | Recording search proxied from `CONSOLE_RECORDER_URL` (`400` invalid query, `503` when unavailable) |
| `POST /api/apps/{appId}/search/warm-up` | | `204` once the search embedding server is running (`503` when it cannot start) |

Non-`GET` requests require `X-Console-Request`, except `POST /api/apps/{appId}/recordings/{id}/publish`, which also accepts a request without it when `Sec-Fetch-Site: same-origin` and `Origin` matches `Host`. The `/api/apps/{appId}` routes need membership of the app's project; a caller outside it gets `404`. A project named `moq-wasm developer` also lists the Demo App (`appId` `demo`), whose usage combines the public demos (`anon` and `temp-*` apps). The app `secret` is returned only on creation and rotation, and a stream key `secret` only on creation. `GET /api/projects` moves the caller's apps from before projects into a project named after their email.

## Back up and restore the registry

The registry object (`registry.json`) is the only copy of the apps' secrets and stream keys. Turn on object versioning on its bucket before it is needed, and limit who can read the bucket, since earlier generations hold earlier secrets:

```shell
gcloud storage buckets update gs://BUCKET --versioning
```

To restore, list the generations and copy the last good one over the current object:

```shell
gcloud storage ls --all-versions --long gs://BUCKET/registry.json
gcloud storage cp 'gs://BUCKET/registry.json#GENERATION' gs://BUCKET/registry.json
```

Restoring turns the whole registry back to that moment: secrets rotated since then work again and their replacements stop, deleted apps and stream keys come back, and apps added since are gone. Running services pick up the restored object on their next read. `projects.json` is a separate object and is not restored with it: compare the `projectId`s of the restored apps with it, and give each app whose project is gone another `projectId`, or remove it. Nobody can see such an app in the console, while its secret still works.

## Signing tokens on your own server

Sign a compact HS256 JWS (`{"alg":"HS256"}`) keyed by the raw UTF-8 bytes of the app secret (do not base64-decode it):

| Claim | Value |
| --- | --- |
| `appId` | App's `appId` |
| `publish` | Allowed publish prefix under `appId` (`""` for whole app; omit to deny) |
| `subscribe` | Allowed subscribe prefix under `appId` (`""` for whole app; omit to deny) |
| `iat`, `exp` | Unix seconds (`exp - iat` must be ≤ 24 h) |

```python
import base64, hashlib, hmac, json, time

def b64url(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()

def sign(app_id: str, secret: str, publish: str, ttl: int) -> str:
    now = int(time.time())
    claims = {"appId": app_id, "publish": publish, "iat": now, "exp": now + ttl}
    signing_input = b64url(b'{"alg":"HS256"}') + "." + b64url(json.dumps(claims).encode())
    signature = hmac.new(secret.encode(), signing_input.encode(), hashlib.sha256).digest()
    return signing_input + "." + b64url(signature)
```

For starting bots, sign a launch token the same way and call `bot-dispatcher` ([README](../bot-dispatcher/README.md)).

## Running locally

Set a dev `sub` and email and local registry and projects files, then run the Vite dev server (which proxies `/api`). The projects file need not exist yet:

```shell
CONSOLE_DEV_SUB=dev CONSOLE_DEV_EMAIL=dev@example.com \
  CONSOLE_REGISTRY_FILE=services/vts/apps.example.json CONSOLE_PROJECTS_FILE=/tmp/console-projects.json \
  CONSOLE_RELAY_URL=https://127.0.0.1:4433 \
  cargo run -p console
npm ci
npm run wasm -w moq-wasm
npm run build -w moq-wasm
npm run dev -w console-web
```

The console web checks (`npm --prefix services/console/web run format:check`, `lint`, and `build`) read the SDK's built types, so build the SDK first with `npm ci && npm run wasm -w moq-wasm && npm run build -w moq-wasm`.

The `配信` page previews live broadcasts under the selected app with the browser SDK. Set `CONSOLE_RELAY_URL` to the relay the browser reaches; the console's CSP allows WebTransport and WebSocket connections to that origin. Set `CONSOLE_RELAY_CONNECT_SRC` to a space-separated list of additional CSP `connect-src` sources (for example `https://*.example.com:443 wss://*.example.com:443` for per-pod relay hosts after GOAWAY); values containing `;` or `,` or a bare `*` are rejected. Previews reconnect with capped backoff when the relay closes the session.

To try a second employee, run another console on the same files with another `CONSOLE_DEV_EMAIL` and `PORT`; the file backend serializes writes within one process only, so send one request at a time.

On Cloud Run, set `CONSOLE_IAP_AUDIENCE` and `CONSOLE_REGISTRY_BUCKET` instead (`CONSOLE_DEV_SUB` and `CONSOLE_DEV_EMAIL` are rejected); projects go to `projects.json` in the same bucket. Optional variables: `PORT` (default `8080`), `CONSOLE_REGISTRY_OBJECT` (default `registry.json`), `CONSOLE_PROJECTS_OBJECT` (default `projects.json`), `CONSOLE_RELAY_URL`, `CONSOLE_RELAY_CONNECT_SRC` (extra CSP `connect-src` sources), `CONSOLE_INGEST_HOST` (host the stream key settings point encoders at), `CONSOLE_OBSERVABILITY_URL`, and `CONSOLE_RECORDER_URL`. The container serves built frontend assets from `CONSOLE_STATIC_DIR`:

```shell
docker build -f services/console/Dockerfile -t moqt-console .
```

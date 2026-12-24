# tests

Run from the repository root:

```shell
make test               # Rust unit tests
make browser-e2e-media  # Browser publish/subscribe
```

`tests/quint-replay` is a dev-only crate that reads and replays the traces of the Quint models for the [model-based tests](../docs/architecture/moqt/models/README.md#model-based-tests) of `moqt`, `relay`, and `robotics`.

## Relay E2E

For local two-relay testing, build the shared relay image and generate certificates once, then start the stack (relays on ports 4433 and 4434 sharing a VTS and Redis route registry):

```shell
make relay-certs && docker compose build relay-common && docker compose up -d
```

The default stack starts Redis, VTS, and both relays. The observability stack (ClickHouse, ClickStack collector, HyperDX, and `observability`) starts only with `docker compose --profile observability up -d`.

Each suite directory contains a client crate and a `run.sh` that starts the stack, runs the test, and tears it down. The client crates share the connection and object helpers in `tests/e2e-client`.

| Script                                   | Checks                                                                                                                                                              |
| ---------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `./tests/auth-e2e/run.sh`                | JWT acceptance, expiry, and token refresh across two relays and VTS                                                                                                 |
| `./tests/fetch-e2e/run.sh`               | `FETCH` range resolution against the relay cache                                                                                                                    |
| `./tests/cache-eviction-e2e/run.sh`      | Object TTL eviction and idle track reclamation                                                                                                                      |
| `./tests/cascading-relay-e2e/run.sh`     | Publish on `relay-a`, subscribe/fetch on `relay-b`; publisher handover by reconnect and GOAWAY (draft-18, then draft-14)                                                                                        |
| `./tests/multiple-publishers-e2e/run.sh` | Second publisher on the same track is ignored                                                                                                                       |
| `./tests/object-dedup-e2e/run.sh`        | Republishing a group does not duplicate objects for `FETCH`                                                                                                         |
| `./tests/cross-version-e2e/run.sh`       | Bidirectional relaying between draft-14 and draft-18 peers (local VTS/relay without Docker; `CROSS_VERSION_E2E_VTS_PORT=8081`, `CROSS_VERSION_E2E_RELAY_PORT=4633`) |
| `./tests/moqtsink-e2e/run.sh`            | GStreamer `moqtsink` publishes expected tracks                                                                                                                      |
| `./tests/live-translate-e2e/run.sh`      | `live-translate` catalog languages, source-aligned timestamps, and `text_ja` with a viewer on each of two relays                                                    |
| `./tests/sip-gateway-e2e/run.sh`         | SIP gateway bridges Asterisk (TLS + SDES-SRTP) calls to a MoQT room and the phone example places/answers calls in Chromium                                          |

## Browser E2E

Playwright E2E specs, helpers, and config live in `tests/browser-e2e/`, with specs grouped by use under `tests/browser-e2e/specs/`. The console suite keeps its own setup in `tests/browser-e2e/specs/console/`, `playwright.console.config.ts`, and `run-console-e2e.mjs`; unit tests stay next to the examples in `examples/browser/`. Pages the specs load in the browser live in `examples/browser/test-pages/` and Vite serves them at `/moq-wasm/test-pages/...`. Runners in `tests/browser-e2e/` launch relay, VTS, and Vite automatically (`make browser-e2e-*` or `node tests/browser-e2e/run-*-e2e.mjs`).

| Runner                                                                  | Extra services                                                             | Checks                                                                                |
| ----------------------------------------------------------------------- | -------------------------------------------------------------------------- | ------------------------------------------------------------------------------------- |
| `run-media-e2e.mjs` (`make browser-e2e-media`)                          | —                                                                          | WebCodecs publish/subscribe, rendition selection, mute/unmute, screen share           |
| `run-e2ee-e2e.mjs` (`make browser-e2e-e2ee`)                            | —                                                                          | End-to-end encryption: video, audio + audio level, chat, key rotation, keyless opacity |
| `run-media-dred-e2e.mjs`                                                | A UDP proxy losing 10% of the publisher's packets (`lossy-udp-proxy.mjs`)  | DRED audio in datagrams: lost frames rebuilt from later packets                       |
| `run-message-e2e.mjs`, `run-datagram-e2e.mjs`, `run-whiteboard-e2e.mjs` | —                                                                          | Control messages, datagrams, and shared whiteboard with `FETCH` catch-up              |
| `run-meeting-e2e.mjs` (`make browser-e2e-meeting`)                      | Two relays (`relay-a`, `relay-b`) via Docker Compose                       | Multi-party meeting across relays, ABR, screen share, chat, auth rejection            |
| `run-live-viewer-e2e.mjs` (`make browser-e2e-live-viewer`)              | `ingest-gateway` + `ffmpeg` + `recorder`                                   | Live ingest playback, rendition switch, relay-cache rewind, CMAF/MSE, archive replay  |
| `run-goaway-e2e.mjs`                                                    | Two relays + Redis + `ingest-gateway` + `recorder`                         | Browser session migration on relay `GOAWAY` without playback interruption             |
| `run-console-e2e.mjs`                                                   | VTS + relay + console (temp registry) + Vite publisher + `recorder` + `bot-dispatcher` | Issued tokens work until secret rotation or app deletion; the 配信 page previews a live broadcast and removes it when publishing stops; the 録画 page replays a MoQ recording in the browser |
| `run-live-translate-e2e.mjs` (`make browser-e2e-live-translate`)        | `live-translate --echo`                                                    | Viewer switches between translated and original audio in sync with video              |
| `run-meeting-transcription-e2e.mjs`                                     | `bot-dispatcher` + `temporary-apps` + `moq-meeting-transcriber`            | On-demand transcriber bot publishes captions over event timeline                      |
| `run-robot-teleop-e2e.mjs`                                              | `moq-robot-sim` + `moq-robot-policy` + `recorder` + `bot-dispatcher`       | Robot teleoperation, policy handover, dead-man hold, and episode recording            |
| `run-chat-moderation-e2e.mjs`, `run-camera-detection-e2e.mjs`           | Fake System One server + `bot-dispatcher` + `temporary-apps` + Python bot  | On-demand chat moderation and camera detection bots                                   |
| `run-ptz-tracking-e2e.mjs`                                              | Fake ONVIF camera (`fake-ingest-gateway-pull.py`) + fake System One server | PTZ tracking bot sends `ContinuousMove` then `Stop` for detected boxes                |

`specs/phone/phone-e2e.spec.ts` is not run in CI. It runs only in `tests/sip-gateway-e2e/run.sh`, which starts the local Asterisk SIP trunk container (`tests/sip-gateway-e2e/compose.yaml`), `sip-gateway`, and the app server; CI does not run that suite.

Override default ports with `RELAY_PORT`, `VTS_PORT`, or `MEDIA_E2E_WEB_PORT`.

## JS SDK coverage

Line coverage of `sdk/js/src` from the unit tests and any browser E2E runner, Web Workers included:

```shell
NODE_V8_COVERAGE=/tmp/cov/unit npm test -w moq-wasm
MOQ_COVERAGE_DIR=/tmp/cov/media node tests/browser-e2e/run-media-e2e.mjs
node sdk/js/scripts/coverage.mjs /tmp/cov/unit /tmp/cov/media
```

The last command prints each file's covered share and uncovered lines. Coverage slows the pages, so a timing-sensitive spec can time out under it.

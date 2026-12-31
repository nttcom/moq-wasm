# Architecture Docs

This directory holds the design docs of the workspace packages, the Quint models of their state machines, and one decision record (ADR) per external dependency.

The docs of a package live in `docs/architecture/<package>/`, where `<package>` is the Cargo `package.name`, not the repository path. For example, the browser SDK in `sdk/js` is the package `wasm`. Designs that span packages have a folder named after the topic. The tables below map each documented package's repository path to its package name and docs. Docs marked (Japanese) are written in Japanese.

## What an architecture doc holds

An architecture doc says what the code cannot show in one place:

1. **Parts**: the scope, the parts, who owns which state, and what flows between them.
2. **Invariants**: what must stay true, and what breaks if it does not.
3. **Reasons**: why a choice that is not obvious was made, which alternative was rejected and why, the limits accepted on purpose, the draft sections that force a behaviour, and the measurements behind a constant.
4. **External contracts**: what other processes rely on, such as Redis keys, environment variables that change behaviour, and the order of steps between processes.

It leaves out what a reader gets by opening the named file: the steps of a function, private function and field names, and the tests that exist. It also leaves out restated draft text and history. A change that touches none of the four kinds needs no change to the doc.

## Protocol and media crates

| Repository path | Package | Docs |
| --- | --- | --- |
| `crates/moqt` | `moqt` | [Architecture](moqt/architecture.md), [state machines](moqt/state-machines.md), [session migration](moqt/session-migration.md) |
| `crates/mediapack` | `mediapack` | [Architecture](mediapack/architecture.md) |
| `crates/broadcast` | `broadcast` | [Architecture](broadcast/architecture.md) |
| `crates/secure-objects` | `secure-objects` | [Architecture](secure-objects/architecture.md) |
| `crates/robotics` | `robotics` | [Architecture](robotics/architecture.md) |
| `crates/transcode` | `transcode` | [Architecture](transcode/architecture.md) |

`crates/msf` and `crates/noise-suppressor` have no architecture doc; see [crates/README.md](../../crates/README.md) and [AGENTS.md](../../AGENTS.md#draft-governed-components).

## SDKs and plugins

| Repository path | Package | Docs |
| --- | --- | --- |
| `sdk/js` | `wasm` (npm package `moq-wasm`) | [Browser SDK](wasm/browser-sdk.md) (Japanese), [LivePlayer](browser-examples/live-player.md) |
| `sdk/rust` | `moq-wasm` | [Rust SDK](moq-wasm/sdk.md) |
| `sdk/python` | `python` (PyPI package `moq-wasm`, module `moq_wasm`) | [Python SDK](python/sdk.md), [Python bindings](python/architecture.md) |
| `sdk/gstreamer` | `gst-plugin-moqt` (element `moqtsink`) | [Architecture](gst-plugin-moqt/architecture.md) |

The Rust and Python SDKs share the core API of `moqt::client`: [Python and Rust SDK design](moqt/sdk.md) (Japanese).

## Relay and platform services

| Repository path | Package | Docs |
| --- | --- | --- |
| `services/relay` | `relay` | [Architecture](relay/architecture.md) |
| `services/vts` | `vts` | [Architecture](vts/architecture.md) |
| `services/console` | `console` | [Architecture](console/architecture.md) |
| `services/temporary-apps` | `temporary-apps` | [Architecture](temporary-apps/architecture.md) |
| `services/bot-dispatcher` | `bot-dispatcher` | [Architecture](bot-dispatcher/architecture.md) |
| `services/observability` | `observability` | [Architecture](observability/architecture.md) |
| `services/recorder` | `recorder` | [Architecture](recorder/architecture.md) |
| `crates/auth-token` | `auth-token` | [Architecture](auth-token/architecture.md) |
| `crates/app-registry` | `app-registry` | [Architecture](app-registry/architecture.md) |
| `crates/google-cloud` | `google-cloud` | [Architecture](google-cloud/architecture.md) |
| `crates/http-server` | `http-server` | [Architecture](http-server/architecture.md) |
| `crates/job-launcher` | `job-launcher` | [Architecture](job-launcher/architecture.md) |
| `crates/telemetry` | `telemetry` | [Architecture](telemetry/architecture.md) |
| `crates/telemetry-report` | `telemetry-report` | [Architecture](telemetry-report/architecture.md) |
| `crates/telemetry-otlp` | `telemetry-otlp` | [Architecture](telemetry-otlp/architecture.md) |

The model-hosting servers have no doc here; see [services/README.md](../../services/README.md#model-servers).

## Media and telephony gateways

| Repository path | Package | Docs |
| --- | --- | --- |
| `services/ingest-gateway` | `ingest-gateway` | [Architecture](ingest-gateway/architecture.md) |
| `services/egress-gateway` | `egress-gateway` | [Architecture](egress-gateway/architecture.md) |
| `services/sip-gateway` | `sip-gateway` | [Architecture](sip-gateway/architecture.md) |

## Cross-cutting designs and examples

| Folder | Docs | Code it describes |
| --- | --- | --- |
| `ai-bots/` | [Meeting transcriber](ai-bots/meeting-transcriber.md), [AI demo bots per room](ai-bots/on-demand-rooms.md) | Bots in `examples/python/`, their pages in `examples/browser/examples/`, launched by `bot-dispatcher` |
| `browser-examples/` | [LivePlayer](browser-examples/live-player.md) | `sdk/js/src/media/player`, used by `examples/browser` |
| `live-translate/` | [Architecture](live-translate/architecture.md) | `examples/rust/live-translate` (package `live-translate`) |

## Quint models

| Folder | Models the code of | Guide |
| --- | --- | --- |
| `moqt/models/` | `crates/moqt` | [README](moqt/models/README.md): conventions, `check.sh`, and the model-based tests that `mbt.sh` feeds |
| `relay/models/` | `services/relay` | [relay architecture](relay/architecture.md) |
| `robotics/models/` | `robotics::Arbiter` | [robotics architecture](robotics/architecture.md) |

Keep models in `docs/architecture/<package>/models/`. `.github/scripts/check-model-sync.py`, `.github/workflows/models.yml`, and `docs/architecture/moqt/models/mbt.sh` discover them at that depth.

## tla-ts models

`wasm/models/` models the state machines of `sdk/js` in TypeScript. Its [README](wasm/models/README.md) has the conventions and `check.sh`, and [state-machines.md](wasm/state-machines.md) lists which machines have a model.

## Dependency and tooling decisions

[`decisions/`](decisions/) holds one ADR per external dependency or tool, shared by every package that records a use of it. An ADR that covers several packages lists them under `Usage`. The `Dependencies` section of [coding-style.md](../../.agents/rules/coding-style.md#dependencies) says when to add or update an ADR.

The `Used by` column lists the packages whose use the ADR records. `cargo tree -i <crate>` lists every package that links a crate.

### Rust crates

| Crate | ADR | Used by |
| --- | --- | --- |
| `aes-gcm`, `hkdf`, `sha2`, `zeroize` | [aes-gcm.md](decisions/aes-gcm.md) | `secure-objects` |
| `aws-lc-rs` | [aws-lc-rs.md](decisions/aws-lc-rs.md) | `moqt`, `auth-token`, `console`, `google-cloud`, `recorder` |
| `base64` | [base64.md](decisions/base64.md) | `mediapack`, `broadcast`, `auth-token`, `google-cloud`, `moqt` |
| `clap` | [clap.md](decisions/clap.md) | `auth-token` |
| `futures` | [futures.md](decisions/futures.md) | `moqt` |
| `gstreamer`, `gstreamer-app` | [gstreamer.md](decisions/gstreamer.md) | `transcode`, `gst-plugin-moqt`, `live-translate`, `ingest-gateway`, `sip-gateway` |
| `http` | [http.md](decisions/http.md) | `telemetry-otlp` |
| `http-body-util` | [http-body-util.md](decisions/http-body-util.md) | `console`, `observability`, `recorder`, `http-server` |
| `hyper`, `hyper-util` | [hyper.md](decisions/hyper.md) | `vts`, `observability`, `recorder`, `console`, `temporary-apps`, `http-server`, `bot-dispatcher` |
| `itf` | [itf.md](decisions/itf.md) | `quint-replay` |
| `nnnoiseless` | [nnnoiseless.md](decisions/nnnoiseless.md) | `noise-suppressor` |
| `object_store` | [object_store.md](decisions/object_store.md) | `recorder`, `bot-dispatcher`, `app-registry` |
| `opentelemetry` and its OTLP crates | [opentelemetry.md](decisions/opentelemetry.md) | `telemetry-otlp` |
| `pretty_assertions` | [pretty_assertions.md](decisions/pretty_assertions.md) | `quint-replay` |
| `proptest` | [proptest.md](decisions/proptest.md) | `moqt`, `mediapack`, `broadcast`, `relay`, `recorder`, `ingest-gateway`, `transcode`, `google-cloud`, `msf` |
| `pyo3`, `pyo3-build-config`, `maturin` | [pyo3.md](decisions/pyo3.md) | `python` |
| `pyo3-async-runtimes` | [pyo3-async-runtimes.md](decisions/pyo3-async-runtimes.md) | `python` |
| `reqwest` | [reqwest.md](decisions/reqwest.md) | `auth-token`, `observability`, `recorder`, `google-cloud`, `console`, `moq-wasm`, `bot-dispatcher`, `temporary-apps` |
| `rsipstack` | [rsipstack.md](decisions/rsipstack.md) | `sip-gateway` |
| `rustrtc` | [rustrtc.md](decisions/rustrtc.md) | `sip-gateway` |
| `serde` | [serde.md](decisions/serde.md) | `mediapack`, `telemetry` |
| `serde_json` | [serde_json.md](decisions/serde_json.md) | `msf`, `python`, `telemetry` |
| `socket2` | [socket2.md](decisions/socket2.md) | `ingest-gateway` |
| `thiserror` | [thiserror.md](decisions/thiserror.md) | `auth-token` |
| `tokio-rustls` | [tokio-rustls.md](decisions/tokio-rustls.md) | `moqt` |
| `tokio-tungstenite` | [tokio-tungstenite.md](decisions/tokio-tungstenite.md) | `live-translate`, `moqt` |
| `tracing` | [tracing.md](decisions/tracing.md) | `mediapack` |
| `tracing-subscriber` | [tracing-subscriber.md](decisions/tracing-subscriber.md) | `moqt`, `wasm`, `python` |
| `url` | [url.md](decisions/url.md) | `http-server` |
| `wasm-bindgen`, `wasm-bindgen-futures`, `js-sys` | [wasm-bindgen.md](decisions/wasm-bindgen.md) | `moqt` |
| `web-sys` | [web-sys.md](decisions/web-sys.md) | `moqt` |

### Python and npm tools

| Package | ADR | Used by |
| --- | --- | --- |
| `av` (PyAV) | [av.md](decisions/av.md) | `python` (`codecs` extra) |
| `pdoc` | [pdoc.md](decisions/pdoc.md) | `python` |
| `pytest-timeout` | [pytest-timeout.md](decisions/pytest-timeout.md) | `python` |
| `@microsoft/api-extractor` | [api-extractor.md](decisions/api-extractor.md) | `wasm` |
| `oxlint`, `oxlint-tsgolint` | [oxlint.md](decisions/oxlint.md) | `wasm` |
| `tla` (tla-ts) | [tla-ts.md](decisions/tla-ts.md) | `wasm` (models, run by hand) |
| `typedoc` | [typedoc.md](decisions/typedoc.md) | `wasm` |

### C libraries and their toolchain

| Library or tool | ADR | Used by |
| --- | --- | --- |
| `libopus` | [libopus.md](decisions/libopus.md) | `wasm` |
| Emscripten | [emscripten.md](decisions/emscripten.md) | `wasm` |

### Services and models

| Component | ADR | Used by |
| --- | --- | --- |
| EmbeddingGemma 2 (`llama-server`) | [embeddinggemma.md](decisions/embeddinggemma.md) | `recorder` |
| Qdrant | [qdrant.md](decisions/qdrant.md) | `recorder` |

### CI tools

| Tool | ADR | Used by |
| --- | --- | --- |
| `actionlint` | [actionlint.md](decisions/actionlint.md) | CI (`.github/workflows/lint.yml`) |

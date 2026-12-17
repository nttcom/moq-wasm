# SDKs and plugins

Client libraries and plugins under `sdk/`. All three SDKs connect to the same [relay](../services/relay/README.md) and interoperate through MSF broadcasts, LOC/CMAF tracks, and event timelines.

## Choose an SDK

| You are building | Use | Install | Guide | API reference |
| --- | --- | --- | --- | --- |
| Browser app, chat, or media player | JavaScript (`moq-wasm`) | [npm release archive](js/README.md#install) | [js/README.md](js/README.md) | [TypeDoc](https://nttcom.github.io/moq-wasm/docs/js/) |
| Python bot, AI agent, or service | Python (`moq-wasm`) | [wheel release](python/README.md#install) | [python/README.md](python/README.md) | [pdoc](https://nttcom.github.io/moq-wasm/docs/python/moq_wasm.html) |
| Native service, robot, or CLI | Rust (`moq-wasm`) | [git dependency](rust/README.md#install) | [rust/README.md](rust/README.md) | [rustdoc](https://nttcom.github.io/moq-wasm/docs/rust/moq_wasm/index.html) |
| GStreamer pipeline (H.264/AAC/Opus to MoQT) | `gst-plugin-moqt` (`moqtsink`) | [plugin archive](gstreamer/README.md#install) | [gstreamer/README.md](gstreamer/README.md) | — |

## Pick by goal

- **Play or publish live media in a browser**: JavaScript SDK `moq-wasm/media` (`LivePlayer`, `RemoteBroadcast`) and `moq-wasm/element` (`<moq-player>`).
- **Build an AI voice agent or bot**: Python SDK with the `pipecat` extra (`MoqWasmTransport`); start from [moq-ai-voice-agent](../examples/python/moq-ai-voice-agent/README.md) or [moq-meeting-transcriber](../examples/python/moq-meeting-transcriber/README.md).
- **Write a native client, robot, or CLI**: Rust SDK `moq_wasm::{media, robotics}`; start from [moq-broadcast](../examples/rust/moq-broadcast/README.md) and the [robotics architecture](../docs/architecture/robotics/architecture.md).
- **Publish from ffmpeg, OBS, or cameras**: use [`ingest-gateway`](../services/ingest-gateway/README.md) instead of an SDK. For GStreamer pipelines, use [gst-plugin-moqt](gstreamer/README.md).
- **Use the protocol crates directly**: see [crates/README.md](../crates/README.md) for `moqt`, `broadcast`, `msf`, `mediapack`, and `robotics`.

All three SDKs follow `GOAWAY`, reconnect automatically, and support JWT auth. For examples in each language, see [examples/README.md](../examples/README.md).

## Architecture and tests

- Browser SDK: [docs/architecture/wasm/browser-sdk.md](../docs/architecture/wasm/browser-sdk.md) (Japanese)
- Python SDK: [docs/architecture/python/sdk.md](../docs/architecture/python/sdk.md), [bindings architecture](../docs/architecture/python/architecture.md)
- Rust SDK: [docs/architecture/moq-wasm/sdk.md](../docs/architecture/moq-wasm/sdk.md)
- Shared Python/Rust client API: [docs/architecture/moqt/sdk.md](../docs/architecture/moqt/sdk.md) (Japanese)
- GStreamer plugin: [docs/architecture/gst-plugin-moqt/architecture.md](../docs/architecture/gst-plugin-moqt/architecture.md)
- Test suites and E2E runners: [tests/README.md](../tests/README.md)

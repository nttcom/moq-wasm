# Examples

Runnable demos and reference clients under `examples/`. Try the hosted [Playground](https://nttcom.github.io/moq-wasm/) or follow the [local demo setup](../README.md#try-it-locally) first.

## By goal

Each link opens the example's README with run instructions.

| Goal | Browser | Python | Rust |
| --- | --- | --- | --- |
| Meetings and telephony | [meeting](browser/examples/meeting/README.md), [phone](browser/examples/phone/README.md), [recording-player](browser/examples/recording-player/README.md) | [moq-meeting-transcriber](python/moq-meeting-transcriber/README.md) | — |
| Live streaming and playback | [live-viewer](browser/examples/live-viewer/README.md), [live-translate](browser/examples/live-translate/README.md), [media](browser/examples/media/README.md), [media-cmaf](browser/examples/media-cmaf/README.md), [embed](browser/examples/embed/README.md) | — | [live-translate](rust/live-translate/README.md), [moq-broadcast](rust/moq-broadcast/README.md), [moq-cli](rust/moq-cli/README.md) |
| Messaging and collaboration | [message](browser/examples/message/README.md), [datagram](browser/examples/datagram/README.md), [whiteboard](browser/examples/whiteboard/README.md) | — | — |
| AI voice agents and bots | [moq-ai-voice-agent](browser/examples/moq-ai-voice-agent/README.md), [moq-chat-moderation](browser/examples/moq-chat-moderation/README.md), [moq-camera-detection](browser/examples/moq-camera-detection/README.md), [moq-ptz-tracking](browser/examples/moq-ptz-tracking/README.md) | [moq-ai-voice-agent](python/moq-ai-voice-agent/README.md), [moq-chat-moderation](python/moq-chat-moderation/README.md), [moq-camera-detection](python/moq-camera-detection/README.md), [moq-ptz-tracking](python/moq-ptz-tracking/README.md) | — |
| Camera monitoring and PTZ | [onvif](browser/examples/onvif/README.md), [remote-monitoring](browser/examples/remote-monitoring/README.md) | — | — |
| Robotics | [robot-teleop](browser/examples/robot-teleop/README.md) | — | [moq-robot-sim](rust/moq-robot-sim/README.md), [moq-robot-policy](rust/moq-robot-policy/README.md) |
| Observability | [observability](browser/examples/observability/README.md) | — | — |

Python bots share [moq-bot-job](python/moq-bot-job/README.md) and [moq-system-one-bot](python/moq-system-one-bot/README.md); their model backends are [system-one-server](../services/model-servers/system-one-server/README.md), [haas-asr-server](../services/model-servers/haas-asr-server/README.md), and [cohere-asr-server](../services/model-servers/cohere-asr-server/README.md) (deployment guides: [System One on Cloud Run](../services/model-servers/system-one-on-cloud-run.md), [ASR on Cloud Run](../services/model-servers/asr-on-cloud-run.md)).

## By language

- **Browser**: React/Vite pages built on [sdk/js](../sdk/js/README.md). Start with [examples/browser/README.md](browser/README.md) for setup, relay/access modes, and Safari notes.
- **Python**: uv projects for Pipecat bots. Shared bot setup uses `uv sync --all-packages` in `examples/python`; run `uv run pytest` inside a project to test it.
- **iOS**: [examples/ios](ios/README.md), a SwiftUI app with Watch, Publish and Call screens built on [sdk/swift](../sdk/swift/README.md).
- **Rust**: workspace packages under `examples/rust/`, run from the repository root with `cargo run -p <package>` against a local relay (`make relay`). Each README lists its flags and prerequisites.
- **Android**: [an app](android/README.md) that watches, publishes and calls, built on [sdk/kotlin](../sdk/kotlin/README.md).

Tests and browser E2E runners are listed in [tests/README.md](../tests/README.md).

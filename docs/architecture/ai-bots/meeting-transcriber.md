# Design: Live Transcription for the Meeting Example

## Status
Accepted (2026-10-20)

## Scope
Pipecat bot `examples/python/moq-meeting-transcriber` (launched via `bot-dispatcher` as type `transcriber`; see [`bot-dispatcher/architecture.md`](../bot-dispatcher/architecture.md)) and Meeting UI (`examples/browser/examples/meeting`). Connects via the Python SDK (`sdk/python`; [`python/architecture.md`](../python/architecture.md)).

## Context
A spike showed PyAV (Opus → 16 kHz mono PCM) + pipecat Silero VAD + faster-whisper `small` produces utterances 0.8–1.4 s after end-of-speech on Apple Silicon. However, `moq-rs` 0.4.7 and pipecat's `MOQTransport` failed in multi-party meetings:
- No joining FETCH (bot missed active participant catalogs).
- `MOQTransport` follows one fixed path, reads hang's `catalog.json` instead of MSF `catalog`, and misreads draft-ietf-moq-loc-04 extension headers.

Switching to the workspace Python SDK `moq-wasm` resolves all three.

## Decision

```mermaid
sequenceDiagram
    participant A as Page (alice)
    participant S as Transcriber Bot
    participant R as Relay
    participant B as Page (bob)
    A->>S: POST /bots/transcriber (via temporary-apps → bot-dispatcher)
    S->>R: connect, SUBSCRIBE_NAMESPACE {root}/{room}/
    R->>S: PUBLISH_NAMESPACE .../alice, .../bob
    S->>R: PUBLISH_NAMESPACE {root}/{room}/bots/transcriber
    S->>R: SUBSCRIBE catalog (joining FETCH) + Opus audio per participant
    B->>R: Opus audio → S
    Note over S: Silero VAD + ASR per participant
    S->>R: transcript event timeline {T, data: {speaker: bob, text}} → A, B
```

### Launch, Lifecycle & Discovery

**Start & Stop**
- **Who starts it**: Meeting UI shows the STT selector (bottom bar Activities menu) in temporary-app rooms (via `temporary-apps`); registered apps start it through their server via `bot-dispatcher`.
- **Meeting's choice**: the selector is rendered from `GET /bot-types/transcriber` (`choices` of the `transcriber` bot type in `BOT_DISPATCHER_TYPES`), so the deployed bot type must pass `--asr haas-ja=<URL>` and `--asr cohere-transcribe-2=<URL>` for the choices it offers; Cohere Nano, Kanaria and Haas-ja Ternary run in the bot. The other recognizers below stay in the bot for callers that pass their `asr` option directly. Adding or replacing a choice is a deployment config change; the page does not hard-code model names.
- **Start flow**: Choosing a model sends `POST /bots/transcriber` with `namespace_prefix` and `options: {"asr": "<name>", "style"?: "verbatim" | "intended"}` (`409` if already running); `bot-dispatcher` accepts it only if it equals one configured choice (`400 invalid_options` otherwise). `style` is Haas-ja-v1.5's output style (`intended` drops fillers and restarts) and is refused for any other `asr`. The bot joins with its bot token and heartbeats every 5 s; the page polls `bot-dispatcher` every 5 s until the bot's namespace appears (or shows `transcriber failed to start`).
- **Stop flow**: Exits after 30 s with no participants and no queued in-flight utterances (including from startup; new joiners reset the timer), at the 1 h cap, or on "Stop transcription" (`DELETE /bots/transcriber/{id}`, dropping in-flight utterances immediately).

**Participant Tracking (`SUBSCRIBE_NAMESPACE {root}/{room}/`)**
Matches 3-element `{root}/{room}/{user}` namespaces (`parseTrackNamespace`). Per participant:
- Subscribes to `catalog` via `subscribe_current_group` (joining FETCH) and tracks updates.
- Picks the lowest-bitrate Opus LOC audio track (`MoqWasmParticipantInput`).
- Re-subscribes 1 s after track end (mute); unsubscribes old track on catalog switch so browsers stop encoding unused tracks.
- On `PUBLISH_NAMESPACE_DONE`: unsubscribes immediately (allowing immediate rejoin under the same name) while letting already-captured utterances finish transcribing.

### Speech Recognizers
Each participant gets a `VADProcessor(SileroVADAnalyzer())` + STT pipeline. In-bot models other than Whisper share one lazily loaded copy per process (`SharedCpuModel`). Language is fixed to Japanese (short utterances mis-detect too often). Every model but `haas-ja` transcribes complete utterances (`SegmentedSTTService`; captions follow end-of-speech). `haas-ja` is a `StreamingRecognizer`: `StreamingUtteranceSTTService` opens one WebSocket per utterance at the VAD's start (sending the 1 s of audio before it), streams the audio while it is spoken, writes each growing text to the `captions` track, and appends the final text to `transcript` after the VAD's stop; the utterance keeps the Silero boundaries and `T` of the other recognizers.

| Name | Model | Runtime | Key behavior |
| --- | --- | --- | --- |
| `whisper` (default) | faster-whisper `small` (`--model`) | In-bot CPU | Single shared model across pipelines (serial queue per segment); ~2.7× faster than `medium` (30 s fixed encoder window). Loaded lazily on `whisper` room join. |
| `granite-speech-5-470m` | Granite Speech 5.0 470m | In-bot CPU | CTC (no fixed window, language-agnostic); shared float32 model (bfloat16 is ~4× slower on CPU; ~0.8 s vs 1.3 s Whisper for 8 s speech). Lazy-loads torch/transformers + 3 GB weights from image. |
| `cohere-transcribe-2.0-nano` | Cohere Transcribe 2.0 Nano (450M encoder-decoder) | In-bot CPU | Shared float32 model via transformers (`language=ja`); splits utterances > 35 s at quiet points. ~5 s for 25 s speech on an Apple Silicon Mac. |
| `kanaria-v1.0` | Kanaria v1.0 (262M RNN-T) | In-bot CPU | ONNX Runtime with the q8 encoder and greedy decoding on 16 kHz Kaldi fbank features; splits utterances > 59 s at quiet points. Lazy-loads the ONNX files from image. |
| `haas-ja-ternary` | Haas-ja-v1.5-Ternary (unofficial ternary weights of Haas-ja-v1.5) | In-bot CPU | Runs the model repository's own `haas.py` at a pinned revision (no NeMo); 168 MiB weights, splits utterances > 30 s at quiet points. |
| `qwen3-asr` | Qwen3-ASR-1.7B | Cloud Run L4 GPU (vLLM nightly) | Posts WAV + metadata ID token to `/v1/audio/transcriptions` (`language=ja`). |
| `granite-speech-5-2b` | Granite Speech 5.0 2b | Cloud Run L4 GPU (vLLM) | Posts WAV to `/v1/chat/completions` with Japanese model-card prompt (vLLM transcription API drops `language`). |
| `haas-ja` | Haas-ja-v1.5 (629M FastConformer-TDT) | Cloud Run L4 GPU (`haas-asr-server`) | NeMo/Triton server exposing `/health`, `/v1/audio/transcriptions`, and the `/v1/stream` WebSocket (`StreamSession`, ~0.8 s algorithmic latency, text only grows); one model thread interleaves the streams' steps; 1.3 GB weights baked into image. One L4 keeps about two streams real-time even on Haas's fast engine (three 45 s streams at once ended 14 s late), so the server refuses streams past `--max-streams` (2) with 503 and the bot sends that utterance whole to `/v1/audio/transcriptions` (no live caption, final text only). |
| `cohere-transcribe-2` | Cohere Transcribe 2 (2B, vLLM layout) | Cloud Run L4 GPU (`cohere-asr-server`) | vLLM's `cohere-asr-v2` build with 4.3 GB weights baked into the image; posts WAV to `/v1/audio/transcriptions` (`language=ja`) through `HttpRecognizer`. |

- **Allow-listed GPU URLs**: Only CPU recognizers and `--asr <name>=<url>` targets configured on the bot type are accepted, preventing SSRF.
- **`status` track**: Published alongside `transcript` as 1-object groups (`{"asr": "<name>", "state": "starting" | "ready"}`). Stays `starting` until GPU `/health` responds or local model loads; no audio is subscribed until `ready` (avoiding startup backlog). If startup exceeds 2 s, emits a `speaker: "transcriber"` notice into `transcript`.

### Transcript Track & Meeting UI
- **Namespace**: `{root}/{room}/bots/transcriber` (`botNamespace(room, 'transcriber')` in `moq-wasm/media`, 4 elements — ignored by participant logic, collision-free). No MSF catalog (fixed track names `transcript`, `status`, and `captions`).
- **`transcript` track**: Single-group MSF event timeline (draft-ietf-moq-msf-02 §8.4 incremental updates; first object empty list, each subsequent object appends one record) via `OriginalPublisher` (1 h retention; initial Group ID = Unix µs so publisher restarts never reuse locations):

```json
[{ "T": 1792399956554, "data": { "speaker": "alice", "text": "今日は良い天気ですね" } }]
```
(`T` = utterance start in bot wall-clock ms = VAD close time − segment length; for a streamed utterance, the time its first sent sample was spoken.)

- **`captions` track**: the text so far of each utterance being streamed, one object per group (`{"T": 1792399956554, "speaker": "alice", "text": "今日は良い"}`, 10 s retention). Not recorded (the recorder takes `transcript` only); the final text goes to `transcript`.

- **Meeting UI**:
  - Shows `CC` badge while bot namespace is announced (detected via `watchBroadcasts`'s `onBotChange` in `moq-wasm/media`); `CC 準備中` from the page starting the bot until `status` says `ready`, covering the Job's start and a GPU recognizer's cold start.
  - Reads `transcript` via `subscribeTranscript` (`moq-wasm/media`), which subscribes with `LargestObject` + joining FETCH of current group; first object replaces state, later objects append in any order, and malformed objects/records are skipped. It subscribes again after 1 s when a SUBSCRIBE fails with `InternalError`/`Timeout`, a non-final `PUBLISH_DONE` ends the subscription, or a read fails, keeping the records already handed.
  - Reads `captions` with `subscribeCurrentGroup` while the transcriber is present; a speaker's tile shows their latest caption after their fresh records until the `transcript` record with the same `T` and `speaker` (`transcriptRecordKey`) replaces it, or for 5 s.
  - Speaker tiles display live records from the last 5 s (joined, truncated to last 60 chars); history from joining FETCH (`live: false`) goes only to the sidebar Transcript tab. The captions button toggles tile captions locally.

## Consequences & Alternatives

### Consequences
- **Positive**: Runs strictly on demand; audio stays inside deployment.
- **Negative**: Post-utterance latency for the segmented recognizers (~0.7–1.4 s `qwen3-asr`, several seconds CPU `whisper`); streamed `haas-ja` captions trail speech by ~1 s but score CER 5.55% against 5.11% for whole utterances; CPU scales with speech; per-room Job + model load cold start; no per-participant opt-out (header badge notifies only).

### Alternatives Considered

| Alternative | Why rejected |
| --- | --- |
| pipecat `MOQTransport` per participant | Incompatible catalog/LOC and multiplies relay sessions |
| Per-participant transcript tracks | Bot cannot publish into participant namespaces; one track with `speaker` needs one subscription |
| Whisper `large-v3` on GPU | Needs its own vLLM build/service; CPU `small` covers the GPU-free case |
| Co-locate Qwen3-ASR with System One | Exceeded L4 VRAM with d3-flash and mixes vLLM + `system-one-server` |
| MOSS-Transcribe-Diarize | vLLM ignored `language`, causing wrong-language guesses; diarization is redundant on per-speaker tracks |
| Ming-3.0-asr-tiny | Chinese/English only (8.9B MoE / 2B active, SGLang) |
| Hosted STT API | Sends meeting audio outside the deployment and requires API keys |

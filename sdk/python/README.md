# moq-wasm for Python

Async Python SDK for Media over QUIC Transport (MoQT). Connect to a relay over QUIC or WebTransport to exchange raw data tracks, publish or decode media broadcasts, and build Pipecat AI bots interoperable with the [JavaScript](https://github.com/nttcom/moq-wasm/blob/master/sdk/js/README.md) and [Rust](https://github.com/nttcom/moq-wasm/blob/master/sdk/rust/README.md) SDKs.

## Choose what to install

| Package              | Module              | Use for                                                                                        |
| -------------------- | ------------------- | ---------------------------------------------------------------------------------------------- |
| `moq-wasm`           | `moq_wasm`, `.media` | Relay sessions, raw tracks, MSF broadcasts, and event timelines                                |
| `moq-wasm[codecs]`   | `moq_wasm.codecs`   | PyAV helpers: Opus encode (optional RNNoise noise suppression)/decode, video decode (H.264/H.265/VP8/VP9/AV1), video encode (H.264/VP8) |
| `moq-wasm[pipecat]`  | `moq_wasm.pipecat`  | `MoqWasmTransport` and `MoqWasmParticipantInput` for Pipecat bots                              |

## Core concepts

- **Session (`connect`)**: Connects via `moqt://` (QUIC) or `https://` (WebTransport), follows `GOAWAY`, and auto-reconnects for up to 60 s.
- **Namespace & track**: A `namespace` is a list of path segments (e.g. `["anon", "room-1"]`). Public demo namespaces start with `"anon"`; authenticated apps use a JWT whose `appId` is the first segment.
- **Broadcast (MSF)**: A namespace carrying a `catalog` track plus video, audio, or event timeline tracks (`create_broadcast` / `watch_broadcasts`), optionally end-to-end encrypted with a `KeyRing`.

## Install

Requires Python 3.11+ on Linux (x86_64/aarch64, glibc 2.28+), macOS (Apple silicon), or Windows (x64):

```shell
python -m pip install "moq-wasm==0.2.2" \
  --find-links https://github.com/nttcom/moq-wasm/releases/expanded_assets/python-sdk-v0.2.2
```

Replace `"moq-wasm==0.2.2"` with `"moq-wasm[codecs]==0.2.2"` or `"moq-wasm[pipecat]==0.2.2"` to include an extra. To install from a repository checkout instead (requires a Rust toolchain), run `python -m pip install "./sdk/python[pipecat]"`.

## Quickstart: Send and receive a message

Save as `hello.py` and run `python hello.py`. It connects two sessions to the public demo relay on a fresh namespace and prints `hello` (subscribe before writing because live subscriptions receive objects published afterwards):

```python
import asyncio
from uuid import uuid4

from moq_wasm import connect

RELAY = "https://relay.moqt.research.skyway.io:443"


async def main():
    namespace = ["anon", uuid4().hex]
    async with connect(RELAY) as publisher, connect(RELAY) as subscriber:
        writer = await publisher.publish_track(namespace, "messages")
        await publisher.announce(namespace)
        messages = await subscriber.subscribe(namespace, "messages")
        await writer.write(b"hello", new_group=True)
        print((await anext(messages)).payload.decode())


asyncio.run(main())
```

## Keep a service connected

A session automatically replaces a dropped connection for up to 60 s, restoring its subscriptions and published tracks. If reconnection fails or the token expires, the session ends: `session.run(...)` cancels its workload and raises a `moq_wasm.SessionEnded` subclass:

| Exception        | Cause                                                                                  |
| ---------------- | -------------------------------------------------------------------------------------- |
| `ConnectionLost` | Connection could not be restored (including token expiry without `refresh_token`); see `close_info` |
| `TokenExpired`   | `refresh_token` kept failing until the token expired                                   |
| `SessionClosed`  | `close()` was called                                                                   |

Rejected MoQT requests raise `moq_wasm.RequestError` (a `RuntimeError` with `message_type`, `code`, and `reason`); initial connection failures raise `RuntimeError`.

For a long-running service, wrap `connect(...)` in a reconnect loop and run concurrent workers inside an `asyncio.TaskGroup`. Catching `except* Exception` retries transient worker and token-endpoint failures (such as `TimeoutError`), while `KeyboardInterrupt` and cancellation — which are not `Exception` — still stop the service:

```python
import asyncio
import logging

import moq_wasm


async def publish(session: moq_wasm.Session) -> None:
    ...


async def follow(session: moq_wasm.Session) -> None:
    ...


async def serve(session: moq_wasm.Session) -> None:
    # TaskGroup ensures session.run waits for every worker's cleanup (unlike asyncio.gather).
    async with asyncio.TaskGroup() as workers:
        workers.create_task(publish(session))
        workers.create_task(follow(session))


async def fetch_token(current: str | None = None) -> str:
    ...  # fetch a JWT for your app (`current` is the expiring token)


async def main():
    moq_wasm.init(log_level="info")  # forward native logs to Python's `logging`
    while True:
        try:
            token = await asyncio.wait_for(fetch_token(), 30)
            async with moq_wasm.connect(RELAY, token=token, refresh_token=fetch_token) as session:
                await session.run(serve(session))
            return
        except* Exception as errors:
            logging.warning("relay session ended", exc_info=errors)
        await asyncio.sleep(2)
```

Token refresh runs 5 minutes before `exp` (or halfway through shorter lifetimes) and retries until expiry. `connect` reads `appId` and `exp` from the JWT without verifying the signature and rejects a refreshed token from a different `appId`.

## Receive only some objects (Range Filters)

On draft-23 (offer it with `versions`) the relay sends a subscriber only the objects that pass its `range_filters`. Filters with one `set_id` must all pass; an object is sent when one set passes.

```python
from moq_wasm import ObjectProperty, RangeFilter, connect

async with connect(RELAY, versions=["draft-23", "draft-18"]) as session:
    # A thumbnail: only keyframes, which are Object 0 of their group.
    video = await session.subscribe_current_group(
        namespace, "video", range_filters=[RangeFilter(on="object_id", ranges=[(0, 0)])]
    )
    # Only audio at -40 dBov or louder: LOC AUDIO_LEVEL (0x0C) is -dBov in the low 7 bits and 0x80 for voice.
    audio = await session.subscribe(
        namespace, "audio", range_filters=[RangeFilter(on=ObjectProperty(0x0C), ranges=[(0, 40), (0x80, 0x80 + 40)])]
    )
    await video.update_range_filters([])  # the whole list to be in force: now every frame
```

A relay cannot see AUDIO_LEVEL on an end-to-end encrypted track. Without draft-23, or against a relay that allows no filters, the calls raise `RequestError` with `RequestErrorCode.NOT_SUPPORTED`; nothing is received unfiltered instead.

## End-to-end encryption

Attach a `KeyRing` to a broadcast to encrypt every object (catalog, media, raw tracks, and event timelines) and to a `RemoteBroadcast` to decrypt one. Both require MoQT draft-18. Rotate by adding the new key on every endpoint before switching the publisher's send key:

```python
from moq_wasm.media import KeyRing, LocalBroadcast, RemoteBroadcast

keys = KeyRing.with_send_key(1, b"\x01" * 16)
keys.add_key(2, b"\x02" * 16)
keys.set_send_key(2)

def on_rotation(event):
    print(f"rotate key {event.key_id} for {'/'.join(event.namespace)}/{event.track_name}")

# Call inside a running event loop (RuntimeError otherwise).
unsubscribe = keys.on_key_rotation_needed(on_rotation)

async with LocalBroadcast(publisher, ["anon", "room"], keys=keys) as broadcast:
    media = broadcast.add_media_source(label="camera")
    media.configure_video("vp8")
    await broadcast.published()
    ...

remote = RemoteBroadcast(subscriber, ["anon", "room"], keys=keys)
```

On the subscriber, `remote.catalogs()`, `remote.follow(name)`, `remote.subscriptions(name)`, and `remote.event_timeline(name)` decrypt before yielding objects; `watch_broadcasts(..., keys=keys)` passes the ring to each `RemoteBroadcast`, and `Session.subscribe*` / `fetch` accept `keys=` directly. Undecryptable objects are dropped without ending the subscription. Decrypted LOC properties (including `VIDEO_CONFIG` and `AUDIO_LEVEL`) appear in `Object.extension_headers`, and `TrackWriter.write(..., extension_headers=...)` publishes them on raw tracks. `KeyRing.with_send_key` and `add_key` reject keys that are not 16 bytes, `set_send_key` and `remove_key` reject unknown key IDs, and `remove_key` refuses the active send key (all `ValueError`).

## Build a Pipecat voice bot

With `moq-wasm[pipecat]`, `MoqWasmTransport` joins a room where every direct child namespace under `room` is a participant, and publishes the bot at `[*room, participant_id]` (playable from browsers via the JS SDK):

```python
import moq_wasm
from moq_wasm.pipecat import MoqWasmParams, MoqWasmTransport
from pipecat.audio.vad.silero import SileroVADAnalyzer
from pipecat.pipeline.pipeline import Pipeline
from pipecat.pipeline.worker import PipelineWorker, ProcessorUnusablePolicy
from pipecat.processors.aggregators.llm_context import LLMContext
from pipecat.processors.aggregators.llm_response_universal import LLMContextAggregatorPair, LLMUserAggregatorParams
from pipecat.workers.runner import WorkerRunner


def make_services():
    ...  # create fresh STT, LLM, and TTS services per session


async def talk(session: moq_wasm.Session, room: list[str]) -> None:
    stt, llm, tts = make_services()
    transport = MoqWasmTransport(
        session,
        MoqWasmParams(
            room=room,
            participant_id="bot",
            audio_in_enabled=True,
            audio_out_enabled=True,
            empty_timeout=30,
        ),
    )
    runner = WorkerRunner(handle_sigint=False)

    @transport.event_handler("on_room_empty")
    async def on_room_empty(transport):
        await runner.cancel()

    # Converts STT transcriptions into LLM context frames.
    context = LLMContextAggregatorPair(
        LLMContext(), user_params=LLMUserAggregatorParams(vad_analyzer=SileroVADAnalyzer())
    )
    pipeline = Pipeline(
        [transport.input(), stt, context.user(), llm, tts, transport.output(), context.assistant()]
    )
    worker = PipelineWorker(
        pipeline,
        # Exit via `on_room_empty` instead of Pipecat's 5-minute idle timeout.
        idle_timeout_secs=None,
        # Stop the pipeline if the relay rejects the room.
        processor_unusable_policy=ProcessorUnusablePolicy.CANCEL,
    )
    await runner.add_workers(worker)
    await runner.run()
```

Notes:

- Run `talk` inside the supervisor loop above as `session.run(talk(session, [app_id, "my-room"]))` (`app_id` is `"anon"` without a token).
- Build fresh services in `make_services()` on every session (ending a session cancels the pipeline). `SileroVADAnalyzer` requires `pipecat-ai[silero]`.
- Participant audio arrives as `UserAudioRawFrame` tagged with `user_id`. In multi-speaker rooms where STT cannot separate speakers, run one pipeline per participant with `MoqWasmParticipantInput`.

## Reference & examples

- **API docs**: [Media](https://nttcom.github.io/moq-wasm/docs/python/moq_wasm/media.html) · [Codecs](https://nttcom.github.io/moq-wasm/docs/python/moq_wasm/codecs.html) · [Pipecat](https://nttcom.github.io/moq-wasm/docs/python/moq_wasm/pipecat.html)
- **Full example**: [AI voice agent](https://github.com/nttcom/moq-wasm/tree/master/examples/python/moq-ai-voice-agent) (working pipeline + `uv` setup)
- **Internals & releases**: [Package design](https://github.com/nttcom/moq-wasm/blob/master/docs/architecture/python/sdk.md#package) · [Native stubs](https://github.com/nttcom/moq-wasm/blob/master/sdk/python/python/moq_wasm/_native.pyi) · [Changelog](https://github.com/nttcom/moq-wasm/blob/master/sdk/python/CHANGELOG.md)

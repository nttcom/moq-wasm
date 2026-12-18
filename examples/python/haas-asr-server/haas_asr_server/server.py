import io
import json
from typing import Protocol

import numpy as np
import soundfile
from aiohttp import WSMsgType, web


class Stream(Protocol):
    """One utterance transcribed while it is spoken."""

    async def push(self, audio: np.ndarray) -> str:
        """Appends `audio`, mono float32 at 16 kHz; the text so far, which only grows."""
        ...

    async def finish(self) -> str:
        """Transcribes the rest; the final text."""
        ...


class Transcriber(Protocol):
    async def transcribe(self, audio: np.ndarray, mode: str) -> str:
        """The text of `audio`, mono float32 at 16 kHz, in one of `MODES`."""
        ...

    async def open_stream(self, mode: str) -> Stream:
        """A stream that writes in one of `MODES`."""
        ...


SAMPLE_RATE = 16_000
# Haas-ja-v1.5's output styles: what was said, fillers and restarts included, or what the speaker meant.
MODES = ("verbatim", "intended")
TRANSCRIBER = web.AppKey("transcriber", Transcriber)
# Cloud Run's own limit on an HTTP/1 request, about 17 minutes of 16 kHz 16-bit WAV; aiohttp's default of
# 1 MiB holds only about 32 s.
MAX_REQUEST_BYTES = 32 * 1024 * 1024
# One L4 streams about two speakers in real time (measured with the fast engine): a third would put every
# stream behind, so the server refuses it and the client sends that utterance whole instead.
DEFAULT_MAX_STREAMS = 2


class StreamSlots:
    def __init__(self, limit: int):
        self.limit = limit
        self.open = 0


STREAMS = web.AppKey("streams", StreamSlots)


def app(transcriber: Transcriber, max_streams: int = DEFAULT_MAX_STREAMS) -> web.Application:
    """The subset of vLLM's API that moq-meeting-transcriber's `HttpRecognizer` calls, taking a 16 kHz
    mono WAV `file` and an optional `mode` of `MODES` (`verbatim` by default). It serves one Japanese model,
    so it ignores the request's `model` and `language`.

    `/v1/stream?mode=` is a WebSocket for one utterance: the client sends 16 kHz mono 16-bit little-endian
    PCM as binary messages and `{"type": "end"}` once the utterance ends; the server answers
    `{"type": "text", "text": <text so far>}` whenever the text grows, then `{"type": "done", "text": <final
    text>}`, and closes. Past `max_streams` open streams it answers 503 instead."""
    application = web.Application(client_max_size=MAX_REQUEST_BYTES)
    application[TRANSCRIBER] = transcriber
    application[STREAMS] = StreamSlots(max_streams)
    application.router.add_get("/health", health)
    application.router.add_post("/v1/audio/transcriptions", transcriptions)
    application.router.add_get("/v1/stream", stream)
    return application


async def health(_: web.Request) -> web.Response:
    return web.Response()


async def transcriptions(request: web.Request) -> web.Response:
    form = await request.post()
    file = form.get("file")
    if not isinstance(file, web.FileField):
        raise web.HTTPBadRequest(text="the form has no audio file")
    try:
        audio, sample_rate = soundfile.read(io.BytesIO(file.file.read()), dtype="float32")
    except soundfile.LibsndfileError as error:
        raise web.HTTPBadRequest(text=f"unreadable audio: {error}") from error
    if sample_rate != SAMPLE_RATE or audio.ndim != 1:
        raise web.HTTPBadRequest(text=f"audio must be {SAMPLE_RATE} Hz mono")
    return web.json_response({"text": await request.app[TRANSCRIBER].transcribe(audio, _mode(form))})


async def stream(request: web.Request) -> web.WebSocketResponse:
    mode = _mode(request.query)
    slots = request.app[STREAMS]
    if slots.open >= slots.limit:
        raise web.HTTPServiceUnavailable(text=f"{slots.limit} streams are open")
    slots.open += 1
    try:
        return await _serve_stream(request, mode)
    finally:
        slots.open -= 1


async def _serve_stream(request: web.Request, mode: str) -> web.WebSocketResponse:
    socket = web.WebSocketResponse()
    await socket.prepare(request)
    utterance = await request.app[TRANSCRIBER].open_stream(mode)
    text = ""
    async for message in socket:
        if message.type == WSMsgType.BINARY and len(message.data) % 2 == 0:
            grown = await utterance.push(np.frombuffer(message.data, dtype="<i2").astype(np.float32) / 32768.0)
            if grown != text:
                text = grown
                await socket.send_json({"type": "text", "text": text})
        elif message.type == WSMsgType.TEXT and _is_end(message.data):
            await socket.send_json({"type": "done", "text": await utterance.finish()})
            await socket.close()
        else:
            await socket.close(code=1003, message=b'want 16-bit PCM or {"type": "end"}')
    return socket


def _mode(fields) -> str:
    mode = fields.get("mode", MODES[0])
    if mode not in MODES:
        raise web.HTTPBadRequest(text=f"mode must be one of {MODES}")
    return mode


def _is_end(data: str) -> bool:
    try:
        return json.loads(data) == {"type": "end"}
    except json.JSONDecodeError:
        return False

import asyncio
import base64
import io
import wave
from collections.abc import Awaitable, Callable

import aiohttp
from loguru import logger
from moq_bot_job.identity_token import IdentityToken

from moq_meeting_transcriber.audio import SAMPLE_RATE
from moq_meeting_transcriber.stt import LANGUAGE

HEALTH_INTERVAL_SECONDS = 5.0
# A health check held past this is retried, like one that fails.
HEALTH_TIMEOUT = aiohttp.ClientTimeout(total=30)
# A cold start of the GPU service holds a request until the model is loaded.
REQUEST_TIMEOUT = aiohttp.ClientTimeout(total=10 * 60)
# Opening a stream waits like a request on a cold start; once open, an utterance lasts as long as it is spoken.
STREAM_TIMEOUT = aiohttp.ClientWSTimeout(ws_receive=None, ws_close=10)
GRANITE_SPEECH = "granite-speech-5-2b"
HAAS_JA = "haas-ja"
# The output styles of Haas-ja-v1.5 (haas-asr-server's `mode`): what was said, or what the speaker meant.
HAAS_JA_STYLES = ("verbatim", "intended")
# The model card's prompt for speech in a known language, followed by its punctuated transcription prompt.
GRANITE_SPEECH_PROMPT = (
    "The speech is in Japanese. Transcribe it exactly; do not translate. "
    "transcribe the speech with proper punctuation and capitalization."
)


class HttpRecognizer:
    """A speech recognition service with the OpenAI-compatible transcription API, such as vLLM
    serving Qwen3-ASR; `name` is also the model name the service serves."""

    def __init__(
        self,
        name: str,
        url: str,
        session: aiohttp.ClientSession,
        identity_token: IdentityToken | None,
        health_interval_seconds: float = HEALTH_INTERVAL_SECONDS,
    ):
        self.name = name
        self._url = url.rstrip("/")
        self._session = session
        self._identity_token = identity_token
        self._health_interval_seconds = health_interval_seconds

    async def ready(self) -> None:
        while True:
            try:
                async with self._session.get(
                    f"{self._url}/health", headers=await self._headers(), timeout=HEALTH_TIMEOUT
                ) as response:
                    if response.status == 200:
                        return
                    logger.info(f"{self.name}: not ready yet ({response.status})")
            except (aiohttp.ClientError, TimeoutError) as error:
                logger.info(f"{self.name}: not ready yet ({error})")
            await asyncio.sleep(self._health_interval_seconds)

    async def recognize(self, pcm: bytes) -> str:
        form = self._form(pcm)
        async with self._session.post(
            f"{self._url}/v1/audio/transcriptions", data=form, headers=await self._headers(), timeout=REQUEST_TIMEOUT
        ) as response:
            response.raise_for_status()
            return (await response.json())["text"]

    def _form(self, pcm: bytes) -> aiohttp.FormData:
        form = aiohttp.FormData()
        form.add_field("file", _wav(pcm), filename="utterance.wav", content_type="audio/wav")
        form.add_field("model", self.name)
        form.add_field("language", LANGUAGE.value)
        form.add_field("response_format", "json")
        return form

    async def _headers(self) -> dict[str, str]:
        if self._identity_token is None:
            return {}
        return {"Authorization": f"Bearer {await self._identity_token.value()}"}


class HaasRecognizer(HttpRecognizer):
    """Haas-ja served by haas-asr-server, which writes in one of `HAAS_JA_STYLES` and transcribes an
    utterance while it is spoken (`StreamingRecognizer`)."""

    def __init__(
        self, name: str, url: str, session: aiohttp.ClientSession, identity_token: IdentityToken | None, style: str
    ):
        super().__init__(name, url, session, identity_token)
        self._style = style

    def _form(self, pcm: bytes) -> aiohttp.FormData:
        form = super()._form(pcm)
        form.add_field("mode", self._style)
        return form

    def open(self, on_text: Callable[[str], Awaitable[None]]) -> "HaasUtterance":
        return HaasUtterance(self._connect_stream(), on_text, self.recognize)

    async def _connect_stream(self) -> aiohttp.ClientWebSocketResponse:
        return await self._session.ws_connect(
            f"{self._url}/v1/stream", params={"mode": self._style}, headers=await self._headers(), timeout=STREAM_TIMEOUT
        )


class HaasUtterance:
    """One utterance on haas-asr-server's `/v1/stream` WebSocket. Audio sent before the socket opens waits
    in a queue, so the utterance starts at once. When the server has no stream to spare (503), the utterance
    has no text so far and goes to `recognize` whole once it ends."""

    def __init__(
        self,
        connect: Awaitable[aiohttp.ClientWebSocketResponse],
        on_text: Callable[[str], Awaitable[None]],
        recognize: Callable[[bytes], Awaitable[str]],
    ):
        self._chunks: asyncio.Queue[bytes | None] = asyncio.Queue()
        self._recognize = recognize
        self._final = asyncio.ensure_future(self._run(connect, on_text))

    def send(self, pcm: bytes) -> None:
        if pcm:
            self._chunks.put_nowait(pcm)

    def end(self) -> None:
        self._chunks.put_nowait(None)

    async def final(self) -> str:
        return await asyncio.shield(self._final)

    def cancel(self) -> None:
        self._final.cancel()

    async def _run(
        self, connect: Awaitable[aiohttp.ClientWebSocketResponse], on_text: Callable[[str], Awaitable[None]]
    ) -> str:
        try:
            socket = await connect
        except aiohttp.WSServerHandshakeError as error:
            if error.status != 503:
                raise
            return await self._recognize(await self._whole())
        async with socket:
            reading = asyncio.ensure_future(self._read(socket, on_text))
            try:
                while (chunk := await self._chunks.get()) is not None:
                    await socket.send_bytes(chunk)
                await socket.send_json({"type": "end"})
                return await reading
            finally:
                reading.cancel()

    async def _whole(self) -> bytes:
        audio = bytearray()
        while (chunk := await self._chunks.get()) is not None:
            audio += chunk
        return bytes(audio)

    async def _read(self, socket: aiohttp.ClientWebSocketResponse, on_text: Callable[[str], Awaitable[None]]) -> str:
        async for message in socket:
            if message.type != aiohttp.WSMsgType.TEXT:
                break
            body = message.json()
            if body.get("type") == "done":
                return body["text"]
            await on_text(body["text"])
        raise ConnectionError(f"the stream closed before its final text ({socket.close_code})")


class GraniteSpeechRecognizer(HttpRecognizer):
    """Granite Speech 5.0 2b served by vLLM. vLLM's transcription API gives the model a prompt that
    names no language, so the recognizer asks through the chat API with the model card's prompt."""

    async def recognize(self, pcm: bytes) -> str:
        audio = base64.b64encode(_wav(pcm)).decode()
        content = [
            {"type": "audio_url", "audio_url": {"url": f"data:audio/wav;base64,{audio}"}},
            {"type": "text", "text": GRANITE_SPEECH_PROMPT},
        ]
        body = {"model": self.name, "temperature": 0, "messages": [{"role": "user", "content": content}]}
        async with self._session.post(
            f"{self._url}/v1/chat/completions", json=body, headers=await self._headers(), timeout=REQUEST_TIMEOUT
        ) as response:
            response.raise_for_status()
            return (await response.json())["choices"][0]["message"]["content"]


def _wav(pcm: bytes) -> bytes:
    buffer = io.BytesIO()
    with wave.open(buffer, "wb") as file:
        file.setnchannels(1)
        file.setsampwidth(2)
        file.setframerate(SAMPLE_RATE)
        file.writeframes(pcm)
    return buffer.getvalue()

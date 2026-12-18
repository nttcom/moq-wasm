import asyncio

import aiohttp
import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer

from moq_bot_job.identity_token import IdentityToken
from moq_meeting_transcriber.asr import (
    GRANITE_SPEECH,
    GRANITE_SPEECH_PROMPT,
    GraniteSpeechRecognizer,
    HaasRecognizer,
    HttpRecognizer,
)

STREAM_TEXTS = ["こん", "こんにちは"]


class FakeAsrService:
    """Answers like vLLM's OpenAI-compatible server, unhealthy for its first `cold_checks` checks."""

    def __init__(self, cold_checks: int = 0, text: str = " こんにちは "):
        self.cold_checks = cold_checks
        self.text = text
        self.health_checks = 0
        self.requests: list[dict] = []
        self.stream_texts = STREAM_TEXTS
        self.close_before_done = False
        self.streams_full = False

    async def health(self, request: web.Request) -> web.Response:
        self.health_checks += 1
        return web.Response(status=503 if self.health_checks <= self.cold_checks else 200)

    async def transcribe(self, request: web.Request) -> web.Response:
        form = await request.post()
        self.requests.append(
            {
                "authorization": request.headers.get("Authorization"),
                "model": form["model"],
                "language": form["language"],
                "wav": form["file"].file.read()[:4],
                **({"mode": form["mode"]} if "mode" in form else {}),
            }
        )
        return web.json_response({"text": self.text})

    async def stream(self, request: web.Request) -> web.WebSocketResponse:
        """Answers like haas-asr-server: one text per binary message, then the final text after the end."""
        if self.streams_full:
            raise web.HTTPServiceUnavailable()
        socket = web.WebSocketResponse()
        await socket.prepare(request)
        self.requests.append(
            {"authorization": request.headers.get("Authorization"), "mode": request.query.get("mode"), "audio": b""}
        )
        texts = iter(self.stream_texts)
        async for message in socket:
            if message.type == web.WSMsgType.BINARY:
                self.requests[-1]["audio"] += message.data
                await socket.send_json({"type": "text", "text": next(texts)})
            elif message.json() == {"type": "end"}:
                if self.close_before_done:
                    await socket.close()
                    break
                await socket.send_json({"type": "done", "text": "こんにちは。"})
                await socket.close()
        return socket

    async def chat(self, request: web.Request) -> web.Response:
        body = await request.json()
        audio, prompt = body["messages"][0]["content"]
        self.requests.append(
            {
                "model": body["model"],
                "temperature": body["temperature"],
                "audio": audio["audio_url"]["url"][: len("data:audio/wav;base64,UklGR")],
                "prompt": prompt["text"],
            }
        )
        return web.json_response({"choices": [{"message": {"role": "assistant", "content": self.text}}]})


@pytest.fixture
async def asr_service():
    service = FakeAsrService(cold_checks=2)
    app = web.Application()
    app.router.add_get("/health", service.health)
    app.router.add_post("/v1/audio/transcriptions", service.transcribe)
    app.router.add_post("/v1/chat/completions", service.chat)
    app.router.add_get("/v1/stream", service.stream)
    async with TestServer(app) as server:
        service.url = str(server.make_url(""))
        yield service


async def static_token() -> str:
    return "identity-token"


async def test_recognize_posts_the_utterance_as_wav_with_the_identity_token(asr_service):
    # Arrange
    async with aiohttp.ClientSession() as session:
        recognizer = HttpRecognizer("qwen3-asr", asr_service.url, session, IdentityToken(static_token))

        # Act
        text = await recognizer.recognize(bytes(3200))

    # Assert
    assert text == " こんにちは "
    assert asr_service.requests == [
        {"authorization": "Bearer identity-token", "model": "qwen3-asr", "language": "ja", "wav": b"RIFF"}
    ]


async def test_haas_ja_asks_for_its_style(asr_service):
    # Arrange
    async with aiohttp.ClientSession() as session:
        recognizer = HaasRecognizer("haas-ja", asr_service.url, session, None, "intended")

        # Act
        await recognizer.recognize(bytes(3200))

    # Assert
    assert asr_service.requests == [
        {"authorization": None, "model": "haas-ja", "language": "ja", "wav": b"RIFF", "mode": "intended"}
    ]


async def test_ready_waits_until_the_service_answers_its_health_check(asr_service):
    # Arrange
    async with aiohttp.ClientSession() as session:
        recognizer = HttpRecognizer("qwen3-asr", asr_service.url, session, None, health_interval_seconds=0.01)

        # Act
        await recognizer.ready()

    # Assert
    assert asr_service.health_checks == 3


async def test_granite_speech_asks_the_chat_api_for_japanese_with_the_utterance_as_wav(asr_service):
    # Arrange
    async with aiohttp.ClientSession() as session:
        recognizer = GraniteSpeechRecognizer(GRANITE_SPEECH, asr_service.url, session, None)

        # Act
        text = await recognizer.recognize(bytes(3200))

    # Assert
    assert text == " こんにちは "
    assert asr_service.requests == [
        {
            "model": GRANITE_SPEECH,
            "temperature": 0,
            "audio": "data:audio/wav;base64,UklGR",
            "prompt": GRANITE_SPEECH_PROMPT,
        }
    ]


async def test_haas_ja_streams_an_utterance_and_hands_over_its_text_as_it_grows(asr_service):
    # Arrange
    texts: list[str] = []

    async def on_text(text: str) -> None:
        texts.append(text)

    async with aiohttp.ClientSession() as session:
        recognizer = HaasRecognizer("haas-ja", asr_service.url, session, IdentityToken(static_token), "intended")

        # Act: the audio is queued before the socket opens
        utterance = recognizer.open(on_text)
        utterance.send(b"\x01\x00")
        utterance.send(b"\x02\x00")
        utterance.end()
        final = await asyncio.wait_for(utterance.final(), 5)

    # Assert
    assert final == "こんにちは。"
    assert texts == STREAM_TEXTS
    assert asr_service.requests == [
        {"authorization": "Bearer identity-token", "mode": "intended", "audio": b"\x01\x00\x02\x00"}
    ]


async def test_a_stream_that_closes_before_its_final_text_fails(asr_service):
    # Arrange
    asr_service.close_before_done = True

    async def on_text(text: str) -> None:
        pass

    async with aiohttp.ClientSession() as session:
        utterance = HaasRecognizer("haas-ja", asr_service.url, session, None, "verbatim").open(on_text)
        utterance.end()

        # Act / Assert
        with pytest.raises(ConnectionError):
            await asyncio.wait_for(utterance.final(), 5)


async def test_haas_ja_sends_the_utterance_whole_when_the_server_has_no_stream_to_spare(asr_service):
    # Arrange
    asr_service.streams_full = True
    texts: list[str] = []

    async def on_text(text: str) -> None:
        texts.append(text)

    async with aiohttp.ClientSession() as session:
        utterance = HaasRecognizer("haas-ja", asr_service.url, session, None, "intended").open(on_text)

        # Act
        utterance.send(bytes(3200))
        utterance.end()
        final = await asyncio.wait_for(utterance.final(), 5)

    # Assert
    assert final == " こんにちは "
    assert texts == []
    assert asr_service.requests == [
        {"authorization": None, "model": "haas-ja", "language": "ja", "wav": b"RIFF", "mode": "intended"}
    ]

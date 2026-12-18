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


class FakeAsrService:
    """Answers like vLLM's OpenAI-compatible server, unhealthy for its first `cold_checks` checks."""

    def __init__(self, cold_checks: int = 0, text: str = " こんにちは "):
        self.cold_checks = cold_checks
        self.text = text
        self.health_checks = 0
        self.requests: list[dict] = []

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

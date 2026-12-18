import io
import wave

import aiohttp
import numpy as np
import pytest
from aiohttp.test_utils import TestClient, TestServer

from haas_asr_server.server import SAMPLE_RATE, app


class FakeStream:
    """Writes one "あ" per 160 samples pushed."""

    def __init__(self):
        self.samples: list[float] = []
        self.finished = False

    async def push(self, audio: np.ndarray) -> str:
        self.samples.extend(audio.tolist())
        return "あ" * (len(self.samples) // 160)

    async def finish(self) -> str:
        self.finished = True
        return "あ" * (len(self.samples) // 160) + "。"


class FakeTranscriber:
    def __init__(self):
        self.audios: list[np.ndarray] = []
        self.modes: list[str] = []
        self.streams: list[FakeStream] = []

    async def open_stream(self, mode: str) -> FakeStream:
        self.modes.append(mode)
        self.streams.append(FakeStream())
        return self.streams[-1]

    async def transcribe(self, audio: np.ndarray, mode: str) -> str:
        self.audios.append(audio)
        self.modes.append(mode)
        return "こんにちは"


def wav(samples: list[int], sample_rate: int = SAMPLE_RATE, channels: int = 1) -> bytes:
    """The WAV format moq-meeting-transcriber's `HttpRecognizer` writes."""
    buffer = io.BytesIO()
    with wave.open(buffer, "wb") as file:
        file.setnchannels(channels)
        file.setsampwidth(2)
        file.setframerate(sample_rate)
        file.writeframes(np.array(samples, dtype="<i2").tobytes())
    return buffer.getvalue()


def form(audio: bytes | None, mode: str | None = None) -> aiohttp.FormData:
    data = aiohttp.FormData()
    if audio is not None:
        data.add_field("file", audio, filename="utterance.wav", content_type="audio/wav")
    if mode is not None:
        data.add_field("mode", mode)
    data.add_field("model", "haas-ja")
    data.add_field("language", "ja")
    data.add_field("response_format", "json")
    return data


@pytest.fixture
async def served():
    transcriber = FakeTranscriber()
    async with TestClient(TestServer(app(transcriber))) as client:
        yield client, transcriber


async def test_health_answers_ok(served):
    # Arrange
    client, _ = served

    # Act
    response = await client.get("/health")

    # Assert
    assert response.status == 200


async def test_transcriptions_hand_the_wav_to_the_model_as_float32(served):
    # Arrange
    client, transcriber = served

    # Act
    response = await client.post("/v1/audio/transcriptions", data=form(wav([0, 16384, -32768])))

    # Assert
    assert response.status == 200
    assert await response.json() == {"text": "こんにちは"}
    [audio] = transcriber.audios
    assert audio.dtype == np.float32
    assert audio.tolist() == [0.0, 0.5, -1.0]
    assert transcriber.modes == ["verbatim"]


async def test_transcriptions_pass_the_requested_mode_to_the_model(served):
    # Arrange
    client, transcriber = served

    # Act
    response = await client.post("/v1/audio/transcriptions", data=form(wav([0]), mode="intended"))

    # Assert
    assert response.status == 200
    assert transcriber.modes == ["intended"]


async def test_transcriptions_refuse_an_unknown_mode(served):
    # Arrange
    client, transcriber = served

    # Act
    response = await client.post("/v1/audio/transcriptions", data=form(wav([0]), mode="summary"))

    # Assert
    assert response.status == 400
    assert transcriber.audios == []


@pytest.mark.parametrize(
    "audio",
    [None, b"not audio", wav([0], sample_rate=48_000), wav([0, 0], channels=2)],
    ids=["no file", "unreadable", "not 16 kHz", "stereo"],
)
async def test_transcriptions_refuse_audio_the_model_cannot_take(served, audio):
    # Arrange
    client, transcriber = served

    # Act
    response = await client.post("/v1/audio/transcriptions", data=form(audio))

    # Assert
    assert response.status == 400
    assert transcriber.audios == []


async def test_transcriptions_take_an_utterance_longer_than_a_mebibyte(served):
    # Arrange: 45 s of 16-bit samples, over aiohttp's default 1 MiB body limit
    client, transcriber = served
    samples = [0] * (45 * SAMPLE_RATE)

    # Act
    response = await client.post("/v1/audio/transcriptions", data=form(wav(samples)))

    # Assert
    assert response.status == 200
    assert len(transcriber.audios[0]) == len(samples)


def pcm(samples: list[int]) -> bytes:
    return np.array(samples, dtype="<i2").tobytes()


async def test_stream_sends_the_text_as_it_grows_then_the_final_text(served):
    # Arrange
    client, transcriber = served
    socket = await client.ws_connect("/v1/stream?mode=intended")

    # Act
    await socket.send_bytes(pcm([16384] * 100))
    await socket.send_bytes(pcm([0] * 100))
    await socket.send_bytes(pcm([0] * 50))
    await socket.send_json({"type": "end"})
    messages = [message.json() async for message in socket]

    # Assert: the third chunk does not grow the text, so it sends nothing
    assert messages == [{"type": "text", "text": "あ"}, {"type": "done", "text": "あ。"}]
    assert transcriber.modes == ["intended"]
    [stream] = transcriber.streams
    assert stream.samples[0] == 0.5
    assert stream.finished


async def test_stream_refuses_an_unknown_mode(served):
    # Arrange
    client, transcriber = served

    # Act
    response = await client.get("/v1/stream?mode=summary")

    # Assert
    assert response.status == 400
    assert transcriber.streams == []


@pytest.mark.parametrize(
    "send", [lambda s: s.send_bytes(b"\x00"), lambda s: s.send_str("end")], ids=["odd bytes", "unknown text"]
)
async def test_stream_closes_on_a_message_it_cannot_take(served, send):
    # Arrange
    client, transcriber = served
    socket = await client.ws_connect("/v1/stream")

    # Act
    await send(socket)
    messages = [message async for message in socket]

    # Assert
    assert messages == []
    assert socket.close_code == 1003
    assert not transcriber.streams[0].finished


async def test_stream_refuses_one_more_than_its_limit_and_takes_one_again_once_another_closes():
    # Arrange
    transcriber = FakeTranscriber()
    async with TestClient(TestServer(app(transcriber, max_streams=1))) as client:
        first = await client.ws_connect("/v1/stream")

        # Act
        refused = await client.get("/v1/stream")
        await first.send_json({"type": "end"})
        [message async for message in first]
        second = await client.ws_connect("/v1/stream")

        # Assert
        assert refused.status == 503
        assert not second.closed
        await second.close()

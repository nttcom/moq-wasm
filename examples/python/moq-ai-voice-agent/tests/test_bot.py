import sys

import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer
from pipecat.frames.frames import BotStartedSpeakingFrame, LLMAssistantPushAggregationFrame, TTSSpeakFrame
from pipecat.tests.utils import SleepFrame

from moq_ai_voice_agent import bot
from moq_ai_voice_agent.bot import greet_first_participant, handle_client_disconnected
from moq_ai_voice_agent.listener import Listener
from moq_ai_voice_agent.options import BotOptions
from moq_ai_voice_agent.transcript import AnswerTranscript
from tests.helpers import RecordingTimeline, answers, sentence


class FakeUserTranscript:
    def __init__(self):
        self.left = 0

    async def speaker_left(self) -> None:
        self.left += 1


async def test_a_non_listened_participant_leaving_does_not_retract_the_listened_turn():
    # Arrange
    listener = Listener()
    listener.joined("alice")
    listener.joined("bob")
    user_transcript = FakeUserTranscript()

    # Act
    await handle_client_disconnected(listener, user_transcript, "bob")

    # Assert
    assert user_transcript.left == 0
    assert listener.current == "alice"


async def test_the_listened_participant_leaving_retracts_their_open_turn():
    # Arrange
    listener = Listener()
    listener.joined("alice")
    listener.joined("bob")
    user_transcript = FakeUserTranscript()

    # Act
    await handle_client_disconnected(listener, user_transcript, "alice")

    # Assert
    assert user_transcript.left == 1
    assert listener.current == "bob"


async def test_the_first_participant_joining_queues_a_greeting_recorded_as_one_turn():
    # Arrange
    listener = Listener()
    queued = []
    greeting_text = BotOptions().greeting

    async def queue_frame(frame) -> None:
        queued.append(frame)

    # Act
    await greet_first_participant(listener, "alice", queue_frame, greeting_text)

    # Assert: the greeting is spoken directly, and TTS speaking it records one assistant turn
    assert len(queued) == 1
    greeting = queued[0]
    assert isinstance(greeting, TTSSpeakFrame)
    assert greeting.text == greeting_text
    assert greeting.append_to_context
    timeline = RecordingTimeline()
    answer = AnswerTranscript()
    await timeline.run(answer.synthesized, [sentence(greeting.text), LLMAssistantPushAggregationFrame()])
    await timeline.run(
        answer.spoken,
        [BotStartedSpeakingFrame(), SleepFrame(), sentence(greeting.text), LLMAssistantPushAggregationFrame()],
    )
    assert answers(timeline) == [(1, greeting_text)]


@pytest.fixture
async def recording_dispatcher():
    heartbeats = []

    async def handle(request):
        body = await request.json() if request.can_read_body else None
        if request.path.endswith("/heartbeat"):
            heartbeats.append((body["state"], body["error"]))
        return web.json_response({"token": "jwt", "stop": False})

    app = web.Application()
    app.router.add_post("/bots/{type}/{id}/{call}", handle)
    server = TestServer(app)
    await server.start_server()
    try:
        yield str(server.make_url("")).rstrip("/"), heartbeats
    finally:
        await server.close()


@pytest.mark.parametrize(
    ("raw_options", "error"),
    [
        ('{"situation": "pirate"}', "unknown situation 'pirate'"),
        ('["assistant"]', "options must be a JSON object"),
        ('{"stt": "whisper"}', "unknown stt 'whisper'"),
    ],
)
async def test_main_reports_bad_options_to_the_dispatcher(
    raw_options, error, monkeypatch, recording_dispatcher
):
    # Arrange
    dispatcher_url, heartbeats = recording_dispatcher
    monkeypatch.setenv("BOT_DISPATCHER_BOT_KEY", "key")
    monkeypatch.setattr(
        sys,
        "argv",
        [
            "moq-ai-voice-agent",
            "--bot-type",
            "voice-agent",
            "--bot-id",
            "bot-1",
            "--bot-dispatcher-url",
            dispatcher_url,
            "--namespace-prefix",
            "app/room",
            "--grace-seconds",
            "30",
            "--no-telemetry",
            "--options",
            raw_options,
        ],
    )

    def fail_if_built(*args, **kwargs):
        raise AssertionError("services must not be built for invalid options")

    monkeypatch.setattr(bot, "GeminiServices", fail_if_built)

    # Act
    with pytest.raises((TypeError, ValueError)) as error_info:
        await bot.main()

    # Assert: the dispatcher gets the reason instead of waiting for the startup timeout
    assert error in str(error_info.value)
    assert heartbeats[-1][0] == "failed"
    assert error in heartbeats[-1][1]


async def test_main_reports_a_missing_gemini_key_to_the_dispatcher(monkeypatch, recording_dispatcher):
    # Arrange
    dispatcher_url, heartbeats = recording_dispatcher
    monkeypatch.setenv("BOT_DISPATCHER_BOT_KEY", "key")
    monkeypatch.delenv("GOOGLE_API_KEY", raising=False)
    monkeypatch.setattr(
        sys,
        "argv",
        [
            "moq-ai-voice-agent",
            "--bot-type",
            "voice-agent",
            "--bot-id",
            "bot-1",
            "--bot-dispatcher-url",
            dispatcher_url,
            "--namespace-prefix",
            "app/room",
            "--grace-seconds",
            "30",
            "--no-telemetry",
            "--options",
            "{}",
        ],
    )

    def fail_if_built(*args, **kwargs):
        raise AssertionError("services must not be built without a Gemini key")

    monkeypatch.setattr(bot, "GeminiServices", fail_if_built)

    # Act
    with pytest.raises(ValueError) as error_info:
        await bot.main()

    # Assert: the dispatcher gets the reason instead of waiting for the startup timeout
    assert "GOOGLE_API_KEY" in str(error_info.value)
    assert heartbeats[-1][0] == "failed"
    assert "GOOGLE_API_KEY" in heartbeats[-1][1]

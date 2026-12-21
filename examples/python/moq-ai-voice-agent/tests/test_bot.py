from pipecat.frames.frames import BotStartedSpeakingFrame, LLMAssistantPushAggregationFrame, TTSSpeakFrame
from pipecat.tests.utils import SleepFrame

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

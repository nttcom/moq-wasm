from pipecat.frames.frames import TTSSpeakFrame

from moq_ai_voice_agent.bot import GREETING, greet_first_participant, handle_client_disconnected
from moq_ai_voice_agent.listener import Listener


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


async def test_the_first_participant_joining_queues_the_fixed_greeting_without_an_llm_run():
    # Arrange
    listener = Listener()
    queued = []

    async def queue_frame(frame) -> None:
        queued.append(frame)

    # Act
    await greet_first_participant(listener, "alice", queue_frame)

    # Assert: the greeting is spoken directly and no LLM frame asks for a reply
    assert len(queued) == 1
    assert isinstance(queued[0], TTSSpeakFrame)
    assert queued[0].text == GREETING
    assert queued[0].append_to_context

from moq_ai_voice_agent.bot import handle_client_disconnected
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

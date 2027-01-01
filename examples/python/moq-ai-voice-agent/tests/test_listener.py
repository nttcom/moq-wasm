from pipecat.frames.frames import TextFrame, UserAudioRawFrame

from moq_ai_voice_agent.listener import Listener


def audio_of(participant_id: str) -> UserAudioRawFrame:
    return UserAudioRawFrame(audio=b"\0\0", sample_rate=16000, num_channels=1, user_id=participant_id)


async def test_listens_to_the_earliest_participant_only():
    listener = Listener()
    listener.joined("alice")
    listener.joined("bob")

    accepted = [await listener.accepts(audio_of("alice")), await listener.accepts(audio_of("bob"))]

    assert accepted == [True, False]


async def test_listens_to_the_next_participant_once_the_earliest_leaves():
    listener = Listener()
    listener.joined("alice")
    listener.joined("bob")

    listener.left("alice")

    assert listener.current == "bob"
    assert await listener.accepts(audio_of("bob"))


def test_tells_whether_the_room_had_nobody_else():
    listener = Listener()

    first, second = listener.joined("alice"), listener.joined("bob")

    assert (first, second) == (True, False)


def test_tells_that_a_participant_joining_an_emptied_room_is_the_first():
    listener = Listener()
    listener.joined("alice")
    listener.left("alice")

    assert listener.joined("bob")


async def test_passes_frames_other_than_participant_audio():
    listener = Listener()

    assert await listener.accepts(TextFrame("hello"))

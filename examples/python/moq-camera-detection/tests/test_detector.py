import asyncio
import contextlib
import json
from dataclasses import dataclass, field

from moq_wasm import Location
from moq_wasm.pipecat import MoqWasmTrackMessage
from pipecat.frames.frames import (
    EndWorkerFrame,
    InputTransportMessageFrame,
    UserImageRawFrame,
    UserImageRequestFrame,
)
from pipecat.processors.frame_processor import FrameDirection
from pipecat.tests.utils import SleepFrame, run_test

from moq_camera_detection.detector import EVENT_TIMELINE_TRACK, CameraDetector
from moq_system_one_bot.testing import records
from moq_system_one_bot.video import rgb_to_jpeg
from moq_camera_detection.prompt import Prompt
from tests.helpers import StubVision

SIZE = (16, 16)
PROMPT = json.dumps({"questions": [{"type": "choice", "question": "Is there a person?", "choices": ["yes", "no"]}]}).encode()


def prompt_message(location: tuple[int, int] = (7, 0)) -> InputTransportMessageFrame:
    return InputTransportMessageFrame(message=MoqWasmTrackMessage("camera", "prompt", PROMPT, Location(*location)))


def camera_picture(location: tuple[int, int], value: int = 0) -> UserImageRawFrame:
    frame = UserImageRawFrame(
        image=bytes([value]) * (SIZE[0] * SIZE[1] * 3),
        size=SIZE,
        format="RGB",
        user_id="camera",
        request=UserImageRequestFrame(user_id="camera"),
    )
    frame.metadata["location"] = Location(*location)
    return frame


@dataclass
class LateFirstAnswerVision:
    """Answers the first picture (value 0) only after it answered any other."""

    first_jpeg: bytes
    other_answered: asyncio.Event = field(default_factory=asyncio.Event)

    async def answer(self, jpeg: bytes, prompt: Prompt) -> list[str]:
        if jpeg == self.first_jpeg:
            await self.other_answered.wait()
            return ["yes"]
        self.other_answered.set()
        return ["no"]


async def test_a_pictures_answer_is_recorded_at_its_location_with_the_prompts():
    # Arrange
    vision = StubVision(answers=["yes"])

    # Act
    down, _ = await run_test(
        CameraDetector(vision),
        frames_to_send=[prompt_message(), camera_picture((42, 3)), SleepFrame(0.1)],
    )

    # Assert
    assert records(down) == [{"L": [42, 3], "data": {"prompt": (7, 0), "answers": ["yes"]}}]
    assert down[-1].message.track == EVENT_TIMELINE_TRACK


async def requests_around(detector: CameraDetector, fail_request, within: float) -> list[UserImageRequestFrame]:
    """The first picture `detector` asks for after a prompt and, if it asks for one within `within` seconds
    of `fail_request`, run on the first, the next one."""
    requests = asyncio.Queue()
    push_frame = detector.push_frame

    async def push_and_note(frame, direction=FrameDirection.DOWNSTREAM):
        if isinstance(frame, UserImageRequestFrame):
            requests.put_nowait(frame)
        await push_frame(frame, direction)

    detector.push_frame = push_and_note

    async def take_requests() -> list[UserImageRequestFrame]:
        try:
            asked = [await asyncio.wait_for(requests.get(), 5)]
            await fail_request()
            with contextlib.suppress(TimeoutError):
                asked.append(await asyncio.wait_for(requests.get(), within))
            return asked
        finally:
            await detector.push_frame(EndWorkerFrame())

    # A failure in `take_requests` is raised once the pipeline has ended; raised earlier, as
    # `asyncio.gather` would, it leaves the pipeline running and pytest hangs closing the loop.
    taking = asyncio.create_task(take_requests())
    await run_test(detector, frames_to_send=[prompt_message()], send_end_frame=False)
    return await taking


async def test_pictures_are_asked_for_only_once_a_prompt_came():
    async def leave_unanswered():
        pass

    # Act
    _, up_without = await run_test(CameraDetector(StubVision(answers=["yes"])), frames_to_send=[SleepFrame(0.3)])
    requests = await requests_around(CameraDetector(StubVision(answers=["yes"])), leave_unanswered, within=0.3)

    # Assert: one request waits for its picture before the next is made
    assert not [frame for frame in up_without if isinstance(frame, UserImageRequestFrame)]
    assert [frame.user_id for frame in requests] == ["camera"]


async def test_an_answer_returned_after_a_newer_one_is_not_recorded():
    # Act
    down, _ = await run_test(
        CameraDetector(LateFirstAnswerVision(rgb_to_jpeg(camera_picture((0, 0)).image, SIZE))),
        frames_to_send=[prompt_message(), camera_picture((44, 0)), camera_picture((44, 1), 10), SleepFrame(0.1)],
    )

    # Assert
    assert records(down) == [{"L": [44, 1], "data": {"prompt": (7, 0), "answers": ["no"]}}]


async def test_a_request_no_picture_answers_is_asked_again():
    # Arrange
    detector = CameraDetector(StubVision(answers=["yes"]))

    async def time_out():
        await detector._request_failed({"error": "no picture of camera of camera came in time"})

    # Act
    requests = await requests_around(detector, time_out, within=5)

    # Assert: the prompt is kept while the camera is paused
    assert len(requests) == 2


async def test_a_camera_that_left_is_asked_for_no_more_pictures():
    # Arrange
    detector = CameraDetector(StubVision(answers=["yes"]))

    async def leave():
        detector.camera_left()
        await detector._request_failed({"error": "camera left"})

    # Act
    requests = await requests_around(detector, leave, within=0.5)

    # Assert
    assert len(requests) == 1

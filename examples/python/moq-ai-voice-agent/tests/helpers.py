from pipecat.frames.frames import OutputTransportMessageUrgentFrame, TTSTextFrame
from pipecat.processors.frame_processor import FrameDirection
from pipecat.tests.utils import run_test


class RecordingTimeline:
    """The records the taps send toward the output transport, in order."""

    def __init__(self):
        self.records: list[dict] = []

    def add(self, frame) -> None:
        if isinstance(frame, OutputTransportMessageUrgentFrame):
            self.records.append(frame.message.record)

    async def run(self, tap, frames, direction: FrameDirection = FrameDirection.DOWNSTREAM) -> None:
        downstream, upstream = await run_test(tap, frames_to_send=frames, frames_to_send_direction=direction)
        for frame in [*downstream, *upstream]:
            self.add(frame)


def sentence(text: str) -> TTSTextFrame:
    return TTSTextFrame(text, text_type="sentence")


def answers(timeline: RecordingTimeline) -> list[tuple[int, str]]:
    """Each record's text with the index of its answer, in order of appearance."""
    turns: list[int] = []
    for record in timeline.records:
        if record["data"]["turn"] not in turns:
            turns.append(record["data"]["turn"])
    return [(turns.index(record["data"]["turn"]) + 1, record["data"]["text"]) for record in timeline.records]

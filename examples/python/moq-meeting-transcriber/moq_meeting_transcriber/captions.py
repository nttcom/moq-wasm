import json

from moq_wasm import TrackWriter
from pipecat.frames.frames import Frame
from pipecat.processors.frame_processor import FrameDirection, FrameProcessor

from moq_meeting_transcriber.stt import UtteranceInterimFrame

TRACK_NAME = "captions"
# Only the latest text matters: a page that joins takes the current group, and an utterance's final text goes
# to the transcript.
RETENTION_SECONDS = 10


class CaptionsWriter(FrameProcessor):
    """Writes the text so far of each utterance being spoken to the `captions` track, one object per group:
    `{"T": <utterance start, ms>, "speaker": <name>, "text": <text so far>}`, `T` and `speaker` as in the
    utterance's transcript record."""

    def __init__(self, track: TrackWriter):
        super().__init__()
        self._track = track

    async def process_frame(self, frame: Frame, direction: FrameDirection):
        await super().process_frame(frame, direction)
        if isinstance(frame, UtteranceInterimFrame):
            caption = {"T": frame.started_at_ms, "speaker": frame.user_id, "text": frame.text}
            await self._track.write(json.dumps(caption, ensure_ascii=False, separators=(",", ":")).encode(), new_group=True)
        await self.push_frame(frame, direction)

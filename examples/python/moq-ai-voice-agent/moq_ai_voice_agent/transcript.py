import time
from collections import deque
from collections.abc import Awaitable, Callable

from moq_wasm.pipecat import MoqWasmEventRecord
from pipecat.frames.frames import (
    BotStartedSpeakingFrame,
    Frame,
    InterimTranscriptionFrame,
    InterruptionFrame,
    LLMAssistantPushAggregationFrame,
    LLMFullResponseEndFrame,
    OutputTransportMessageUrgentFrame,
    TranscriptionFrame,
    TTSTextFrame,
)
from pipecat.processors.aggregators.llm_response_universal import LLMUserAggregator, UserTurnStoppedMessage
from pipecat.processors.frame_processor import FrameDirection, FrameProcessor
from pipecat.utils.string import TextPartForConcatenation, concatenate_aggregated_text

TRACK_NAME = "transcript"
USER = "user"
ASSISTANT = "assistant"
# An answer ends with LLMFullResponseEndFrame; TTS ends a standalone TTSSpeakFrame with this instead.
_ANSWER_END_FRAMES = (LLMFullResponseEndFrame, LLMAssistantPushAggregationFrame)


def transcript_record(
    role: str, text: str, at_ms: int, turn: int | None = None, *, interim: bool = False
) -> dict:
    """A draft-ietf-moq-msf-02 §8 record of the conversation. The records of one answer of the bot
    share `turn`, the time of its first record, each with the answer so far. The fragments of a user
    turn share `turn`, the time of its first fragment, and carry `interim`, until the final record
    without `interim` closes the turn. A final user record with empty text retracts the fragments
    of its `turn` when the turn stopped without finalized text."""
    data: dict = {"role": role, "text": text}
    if turn is not None:
        data["turn"] = turn
    if interim:
        data["interim"] = True
    return {"T": at_ms, "data": data}


def _now_ms() -> int:
    return int(time.time() * 1000)


def _record_frame(
    role: str, text: str, turn: int | None = None, *, interim: bool = False
) -> OutputTransportMessageUrgentFrame:
    """The output transport appends the record to its `transcript` event timeline. Urgent, so it does
    not wait behind the speech queued there, and is written from either direction."""
    return OutputTransportMessageUrgentFrame(
        message=MoqWasmEventRecord(TRACK_NAME, transcript_record(role, text, _now_ms(), turn, interim=interim))
    )


Send = Callable[[Frame], Awaitable[None]]


class _Tap(FrameProcessor):
    """Hands each downstream frame to `on_frame` with a way to send a frame toward the output
    transport."""

    def __init__(self, on_frame: Callable[[Frame, Send], Awaitable[None]], toward_output: FrameDirection):
        super().__init__()
        self._on_frame = on_frame
        self._toward_output = toward_output

    async def _send(self, frame: Frame) -> None:
        await self.push_frame(frame, self._toward_output)

    async def process_frame(self, frame: Frame, direction: FrameDirection):
        await super().process_frame(frame, direction)
        if direction == FrameDirection.DOWNSTREAM:
            await self._on_frame(frame, self._send)
        await self.push_frame(frame, direction)


class _AggregatorTap(_Tap):
    """Sends the user's records through the aggregator's downstream push, the same path its turn
    final and retraction take, so all of them queue on the same processor in order."""

    def __init__(self, on_frame: Callable[[Frame, Send], Awaitable[None]], aggregator: LLMUserAggregator):
        super().__init__(on_frame, FrameDirection.DOWNSTREAM)
        self._aggregator = aggregator

    async def _send(self, frame: Frame) -> None:
        await self._aggregator.push_frame(frame)


class UserTranscript:
    """Sends the user's speech as it is recognized: each fragment carries the turn's finalized
    segments so far plus the current interim hypothesis, and the final text of the turn replaces it
    when `on_user_turn_stopped` fires. A turn that sent fragments and stops with no text is
    retracted by a final record of empty text. `tap` sits right after the speech-to-text service,
    so the turn starts at its first fragment and ends with the final record."""

    def __init__(self, aggregator: LLMUserAggregator):
        self._aggregator = aggregator
        self._turn: int | None = None
        self._last_turn = 0
        self._finalized: list[TextPartForConcatenation] = []
        self._interim: TextPartForConcatenation | None = None
        self._last_text: str | None = None
        self.tap = _AggregatorTap(self._on_frame, aggregator)
        aggregator.event_handler("on_user_turn_stopped")(self._on_user_turn_stopped)

    async def _on_frame(self, frame: Frame, send: Send) -> None:
        if isinstance(frame, InterimTranscriptionFrame):
            if not frame.text.strip():
                return
            if self._turn is None:
                self._start_turn()
            self._interim = TextPartForConcatenation(frame.text, frame.includes_inter_frame_spaces)
            await self._send_fragment(send)
        elif isinstance(frame, TranscriptionFrame):
            if not frame.text.strip():
                return
            if self._turn is None:
                self._start_turn()
            self._finalized.append(TextPartForConcatenation(frame.text, frame.includes_inter_frame_spaces))
            self._interim = None
            await self._send_fragment(send)

    async def _send_fragment(self, send: Send) -> None:
        parts = [*self._finalized]
        if self._interim is not None:
            parts.append(self._interim)
        text = concatenate_aggregated_text(parts)
        if not text or text == self._last_text:
            return
        self._last_text = text
        await send(_record_frame(USER, text, self._turn, interim=True))

    async def _on_user_turn_stopped(
        self, aggregator: LLMUserAggregator, _strategy, message: UserTurnStoppedMessage
    ) -> None:
        content = (message.content or "").strip()
        turn = self._turn
        if content and turn is None:
            self._start_turn()
            turn = self._turn
        self._reset()
        if content:
            await aggregator.push_frame(_record_frame(USER, content, turn))
        elif turn is not None:
            await aggregator.push_frame(_record_frame(USER, "", turn))

    async def speaker_left(self) -> None:
        """Retracts the open turn when its speaker leaves before the turn stopped; the next
        speaker's speech starts a fresh turn."""
        turn = self._turn
        if turn is None:
            return
        self._reset()
        await self._aggregator.push_frame(_record_frame(USER, "", turn))

    def _start_turn(self) -> None:
        # Wall-clock milliseconds, so a page that stays across a bot reconnect still tells turns apart.
        self._turn = max(_now_ms(), self._last_turn + 1)
        self._last_turn = self._turn
        self._finalized = []
        self._interim = None
        self._last_text = None

    def _reset(self) -> None:
        self._turn = None
        self._finalized = []
        self._interim = None
        self._last_text = None


class AnswerTranscript:
    """Appends the bot's answer sentence by sentence as each starts to play.

    The TTS hands over a sentence's text right after synthesizing its audio, faster than it plays,
    and the output transport passes that text on once the audio has played. So `synthesized`, put
    before the output transport, learns the sentences ahead; `spoken`, put after it, shows each
    sentence as the one before it finishes playing, or as soon as it is synthesized if that one has
    already played."""

    def __init__(self):
        # The sentences of the answer now playing, then of each answer synthesized after it.
        self._answers: deque[list[TextPartForConcatenation]] = deque([[]])
        self._shown = 0
        self._played = 0
        self._turn = 0
        self.synthesized = _Tap(self._on_synthesized, FrameDirection.DOWNSTREAM)
        self.spoken = _Tap(self._on_spoken, FrameDirection.UPSTREAM)

    async def _on_synthesized(self, frame: Frame, send: Send) -> None:
        if isinstance(frame, TTSTextFrame) and frame.text.strip():
            self._answers[-1].append(TextPartForConcatenation(frame.text, frame.includes_inter_frame_spaces))
            # Everything shown has played, so this sentence plays as soon as its audio arrives.
            if len(self._answers) == 1 and 0 < self._shown == self._played:
                await self._show_through(self._shown + 1, send)
        elif isinstance(frame, _ANSWER_END_FRAMES):
            self._answers.append([])
        elif isinstance(frame, InterruptionFrame):
            self._forget()

    async def _on_spoken(self, frame: Frame, send: Send) -> None:
        if isinstance(frame, BotStartedSpeakingFrame):
            await self._show_through(self._played + 1, send)
        elif isinstance(frame, TTSTextFrame) and frame.text.strip():
            self._played += 1
            await self._show_through(self._played + 1, send)
        elif isinstance(frame, _ANSWER_END_FRAMES):
            if len(self._answers) > 1:
                self._answers.popleft()
            self._shown = self._played = 0
        elif isinstance(frame, InterruptionFrame):
            self._forget()

    async def _show_through(self, count: int, send: Send) -> None:
        sentences = self._answers[0]
        count = min(count, len(sentences))
        if count <= self._shown:
            return
        if self._shown == 0:
            # Wall-clock milliseconds, so a page that stays across a bot reconnect still tells answers apart.
            self._turn = max(_now_ms(), self._turn + 1)
        self._shown = count
        await send(_record_frame(ASSISTANT, concatenate_aggregated_text(sentences[:count]), self._turn))

    def _forget(self) -> None:
        self._answers = deque([[]])
        self._shown = self._played = 0

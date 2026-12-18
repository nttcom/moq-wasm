import asyncio
import time
from collections import deque
from collections.abc import Awaitable, Callable
from dataclasses import dataclass, field
from typing import Protocol, runtime_checkable

import numpy as np
from faster_whisper import WhisperModel
from loguru import logger
from pipecat.frames.frames import (
    CancelFrame,
    EndFrame,
    Frame,
    InputAudioRawFrame,
    InterimTranscriptionFrame,
    TranscriptionFrame,
    VADUserStartedSpeakingFrame,
    VADUserStoppedSpeakingFrame,
)
from pipecat.processors.frame_processor import FrameDirection
from pipecat.services.settings import STTSettings
from pipecat.services.stt_service import SegmentedSTTService, STTService
from pipecat.transcriptions.language import Language
from pipecat.utils.time import time_now_iso8601

from moq_meeting_transcriber.audio import SAMPLE_RATE

LANGUAGE = Language.JA
# The no-speech probability at or above which pipecat's WhisperSTTService drops a segment.
NO_SPEECH_PROB = 0.4
TRAILING_SILENCE_SECONDS = 0.5
# The audio kept from before the voice activity detector reports speech, which it reports late (as pipecat's
# SpeechSegmentBuffer keeps).
PRE_SPEECH_SECONDS = 1.0


class Recognizer(Protocol):
    """Turns one utterance of 16 kHz mono 16-bit PCM into text."""

    name: str

    async def ready(self) -> None:
        """Returns once the recognizer answers; a GPU service scaled to zero takes minutes."""

    async def recognize(self, pcm: bytes) -> str: ...


class Utterance(Protocol):
    """One utterance a streaming recognizer transcribes while it is spoken."""

    def send(self, pcm: bytes) -> None:
        """Queues 16 kHz mono 16-bit PCM."""

    def end(self) -> None:
        """Marks the end of the audio."""

    async def final(self) -> str:
        """The final text, once the recognizer has heard the end; raises if the recognizer failed."""
        ...

    def cancel(self) -> None: ...


@runtime_checkable
class StreamingRecognizer(Recognizer, Protocol):
    """A recognizer that also transcribes an utterance while it is spoken."""

    def open(self, on_text: Callable[[str], Awaitable[None]]) -> Utterance:
        """Starts an utterance; `on_text` gets its text so far each time it grows."""
        ...


@dataclass
class SharedWhisper:
    """The process's one faster-whisper model on the CPU, which the participants' pipelines take turns on."""

    model: asyncio.Future[WhisperModel]
    name: str = "whisper"
    lock: asyncio.Lock = field(default_factory=asyncio.Lock)

    async def ready(self) -> None:
        await asyncio.shield(self.model)

    async def recognize(self, pcm: bytes) -> str:
        model = await asyncio.shield(self.model)
        samples = np.frombuffer(pcm, dtype=np.int16).astype(np.float32) / 32768.0
        async with self.lock:
            return await asyncio.to_thread(self._transcribe, model, samples)

    def _transcribe(self, model: WhisperModel, samples: np.ndarray) -> str:
        # faster-whisper decodes lazily while the segments are iterated, so they are read here, off the loop.
        segments, _ = model.transcribe(samples, language=LANGUAGE.value)
        return "".join(segment.text for segment in segments if segment.no_speech_prob < NO_SPEECH_PROB).strip()


@dataclass
class UtteranceTranscriptionFrame(TranscriptionFrame):
    """A transcription with the wall-clock time, in ms, at which its utterance began."""

    started_at_ms: int = 0


@dataclass
class UtteranceInterimFrame(InterimTranscriptionFrame):
    """The text so far of an utterance still being spoken, dated like its `UtteranceTranscriptionFrame`."""

    started_at_ms: int = 0


class UtteranceSTTService(SegmentedSTTService):
    """Hands each utterance of one participant to the room's recognizer and dates it. Once `dropped`
    is set, the utterance being recognized and those still queued end without text."""

    def __init__(self, recognizer: Recognizer, speaker: str, dropped: asyncio.Event):
        super().__init__(
            sample_rate=SAMPLE_RATE,
            trailing_silence_secs=TRAILING_SILENCE_SECONDS,
            settings=STTSettings(model=recognizer.name, language=LANGUAGE),
        )
        self._recognizer = recognizer
        self._speaker = speaker
        self._dropped = dropped
        # One entry per queued segment: segments are transcribed in order, after the stop that closed them.
        self._stopped_at: deque[float] = deque()

    @property
    def wants_wav_segments(self) -> bool:
        return False

    async def process_frame(self, frame: Frame, direction: FrameDirection):
        if isinstance(frame, VADUserStoppedSpeakingFrame) and self.is_usable:
            self._stopped_at.append(time.time())
        await super().process_frame(frame, direction)

    async def run_stt(self, audio: bytes):
        stopped_at = self._stopped_at.popleft()
        speech_seconds = len(audio) / (2 * SAMPLE_RATE) - TRAILING_SILENCE_SECONDS
        text = await self._recognize(audio)
        if text:
            yield UtteranceTranscriptionFrame(
                text,
                self._speaker,
                time_now_iso8601(),
                LANGUAGE,
                started_at_ms=int((stopped_at - speech_seconds) * 1000),
            )

    async def _recognize(self, audio: bytes) -> str:
        # A graceful stop of the pipeline waits for every queued utterance, and a CancelFrame queued
        # after it waits too, so dropping the utterances is what ends such a stop at once.
        # Checked before the recognizer is called: an in-process model's thread runs on once its
        # call is cancelled, and the lock it took is then released for the next call.
        if self._dropped.is_set():
            return ""
        recognition = asyncio.ensure_future(self._recognizer.recognize(audio))
        dropped = asyncio.ensure_future(self._dropped.wait())
        try:
            await asyncio.wait([recognition, dropped], return_when=asyncio.FIRST_COMPLETED)
        finally:
            recognition.cancel()
            dropped.cancel()
        if self._dropped.is_set():
            return ""
        return recognition.result().strip()


class StreamingUtteranceSTTService(STTService):
    """Streams each utterance of one participant to the room's streaming recognizer as it is spoken,
    pushing its text so far as `UtteranceInterimFrame`s and its final text as an
    `UtteranceTranscriptionFrame`. Once `dropped` is set, utterances still being recognized end without
    text."""

    def __init__(self, recognizer: StreamingRecognizer, speaker: str, dropped: asyncio.Event):
        super().__init__(sample_rate=SAMPLE_RATE, settings=STTSettings(model=recognizer.name, language=LANGUAGE))
        self._recognizer = recognizer
        self._speaker = speaker
        self._dropped = dropped
        self._pre_speech = bytearray()
        self._utterance: Utterance | None = None
        self._started_at_ms = 0
        # The utterances heard to their end whose final text is still to come, in the order they were spoken.
        self._finishing: set[asyncio.Task] = set()

    async def run_stt(self, audio: bytes):
        # Audio goes to the utterance in process_audio_frame instead.
        yield None

    async def process_audio_frame(self, frame: InputAudioRawFrame, direction: FrameDirection):
        if self._muted:
            return
        if self._utterance is not None:
            self._utterance.send(frame.audio)
            return
        self._pre_speech += frame.audio
        del self._pre_speech[: max(0, len(self._pre_speech) - int(PRE_SPEECH_SECONDS * SAMPLE_RATE) * 2)]

    async def process_frame(self, frame: Frame, direction: FrameDirection):
        await super().process_frame(frame, direction)
        if isinstance(frame, VADUserStartedSpeakingFrame) and self._utterance is None and self.is_usable:
            self._start_utterance()
        elif isinstance(frame, VADUserStoppedSpeakingFrame) and self._utterance is not None:
            self._end_utterance()

    async def stop(self, frame: EndFrame):
        # A graceful stop, as when the participant leaves, waits for what they already said.
        if self._utterance is not None:
            self._end_utterance()
        if self._finishing:
            await asyncio.wait(self._finishing)
        await super().stop(frame)

    async def cancel(self, frame: CancelFrame):
        self._cancel_utterances()
        await super().cancel(frame)

    async def cleanup(self):
        await super().cleanup()
        self._cancel_utterances()

    def _start_utterance(self) -> None:
        started_at_ms = int((time.time() - len(self._pre_speech) / (2 * SAMPLE_RATE)) * 1000)

        async def on_text(text: str) -> None:
            if text and not self._dropped.is_set():
                await self.push_frame(
                    UtteranceInterimFrame(
                        text, self._speaker, time_now_iso8601(), LANGUAGE, started_at_ms=started_at_ms
                    )
                )

        self._utterance = self._recognizer.open(on_text)
        self._utterance.send(bytes(self._pre_speech))
        self._pre_speech.clear()
        self._started_at_ms = started_at_ms

    def _end_utterance(self) -> None:
        utterance, self._utterance = self._utterance, None
        assert utterance is not None
        # Models tend to drop the final word of audio that ends abruptly, as SegmentedSTTService notes.
        utterance.send(bytes(int(TRAILING_SILENCE_SECONDS * SAMPLE_RATE) * 2))
        utterance.end()
        finishing = self.create_task(self._finish(utterance, self._started_at_ms, list(self._finishing)))
        self._finishing.add(finishing)
        finishing.add_done_callback(self._finishing.discard)

    async def _finish(self, utterance: Utterance, started_at_ms: int, earlier: list[asyncio.Task]) -> None:
        final = asyncio.ensure_future(utterance.final())
        dropped = asyncio.ensure_future(self._dropped.wait())
        try:
            await asyncio.wait([final, dropped], return_when=asyncio.FIRST_COMPLETED)
            if earlier:
                # The transcript keeps a participant's utterances in the order they were spoken.
                await asyncio.wait(earlier)
        finally:
            dropped.cancel()
            if not final.done():
                utterance.cancel()
                final.cancel()
        if self._dropped.is_set() or final.cancelled():
            return
        if final.exception() is not None:
            logger.warning(f"{self._speaker}: {self._recognizer.name} failed an utterance: {final.exception()}")
            return
        if text := final.result().strip():
            await self.push_frame(
                UtteranceTranscriptionFrame(text, self._speaker, time_now_iso8601(), LANGUAGE, started_at_ms=started_at_ms)
            )

    def _cancel_utterances(self) -> None:
        if self._utterance is not None:
            self._utterance.cancel()
            self._utterance = None
        for finishing in self._finishing:
            finishing.cancel()

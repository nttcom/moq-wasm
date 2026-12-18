import asyncio
from dataclasses import dataclass

from pipecat.frames.frames import (
    BotStartedSpeakingFrame,
    EndFrame,
    Frame,
    InterimTranscriptionFrame,
    InterruptionFrame,
    LLMFullResponseEndFrame,
    OutputTransportMessageUrgentFrame,
    SystemFrame,
    TranscriptionFrame,
    TTSTextFrame,
)
from pipecat.pipeline.pipeline import Pipeline
from pipecat.pipeline.worker import PipelineWorker
from pipecat.processors.aggregators.llm_response_universal import UserTurnStoppedMessage
from pipecat.processors.frame_processor import FrameDirection, FrameProcessor
from pipecat.tests.utils import SleepFrame, run_test
from pipecat.workers.runner import WorkerRunner

import moq_ai_voice_agent.transcript as transcript_module
from moq_ai_voice_agent.transcript import ASSISTANT, USER, AnswerTranscript, UserTranscript, transcript_record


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


class FakeUserAggregator:
    """Captures the user turn stopped handler and the frames it pushes toward the output transport."""

    def __init__(self, timeline: RecordingTimeline):
        self._timeline = timeline
        self._on_user_turn_stopped = None

    def event_handler(self, name: str):
        assert name == "on_user_turn_stopped"

        def register(handler):
            self._on_user_turn_stopped = handler
            return handler

        return register

    async def push_frame(self, frame) -> None:
        self._timeline.add(frame)

    async def stop_turn(self, content: str | None) -> None:
        await self._on_user_turn_stopped(self, None, UserTurnStoppedMessage(content=content, timestamp=""))


class BlockingUserAggregator(FakeUserAggregator):
    """Holds the final record's push until released, so another fragment can arrive meanwhile."""

    def __init__(self, timeline: RecordingTimeline):
        super().__init__(timeline)
        self.entered = asyncio.Event()
        self.release = asyncio.Event()

    async def push_frame(self, frame) -> None:
        record = frame.message.record
        if record["data"]["role"] == USER and "interim" not in record["data"] and record["data"]["text"]:
            self.entered.set()
            await self.release.wait()
        await super().push_frame(frame)


@dataclass
class HoldFrame(SystemFrame):
    """A system frame that holds a real processor's input queue until the test releases it."""


class HeldFrameAggregator(FrameProcessor):
    """A real processor whose input queue is held on a HoldFrame, while records can still be pushed
    downstream."""

    def __init__(self):
        super().__init__()
        self.entered = asyncio.Event()
        self.release = asyncio.Event()
        self.interim_forwarded = asyncio.Event()
        self._register_event_handler("on_user_turn_stopped")

    async def queue_frame(self, frame, direction=FrameDirection.DOWNSTREAM, callback=None):
        if isinstance(frame, InterimTranscriptionFrame):
            self.interim_forwarded.set()
        await super().queue_frame(frame, direction, callback)

    async def process_frame(self, frame: Frame, direction: FrameDirection):
        await super().process_frame(frame, direction)
        if isinstance(frame, HoldFrame):
            self.entered.set()
            await self.release.wait()
        await self.push_frame(frame, direction)


class RecordSink(FrameProcessor):
    """Collects the records forwarded downstream and signals when both have arrived."""

    def __init__(self, timeline: RecordingTimeline, two_records: asyncio.Event):
        super().__init__(enable_direct_mode=True)
        self._timeline = timeline
        self._two_records = two_records

    async def process_frame(self, frame: Frame, direction: FrameDirection):
        await super().process_frame(frame, direction)
        if isinstance(frame, OutputTransportMessageUrgentFrame):
            self._timeline.add(frame)
            if len(self._timeline.records) >= 2:
                self._two_records.set()
        await self.push_frame(frame, direction)


def interim(text: str) -> InterimTranscriptionFrame:
    return InterimTranscriptionFrame(text, "alice", "2026-01-01T00:00:00Z")


def transcription(text: str) -> TranscriptionFrame:
    return TranscriptionFrame(text, "alice", "2026-01-01T00:00:00Z")


def sentence(text: str) -> TTSTextFrame:
    return TTSTextFrame(text, text_type="sentence")


def answers(timeline: RecordingTimeline) -> list[tuple[int, str]]:
    """Each record's text with the index of its answer, in order of appearance."""
    turns: list[int] = []
    for record in timeline.records:
        if record["data"]["turn"] not in turns:
            turns.append(record["data"]["turn"])
    return [(turns.index(record["data"]["turn"]) + 1, record["data"]["text"]) for record in timeline.records]


def test_a_record_of_an_answer_carries_its_turn():
    # Act
    record = transcript_record(ASSISTANT, "こんにちは", 1_700_000_000_000, turn=2)

    # Assert: the shape examples/browser/examples/moq-ai-voice-agent/transcript.ts reads
    assert record == {"T": 1_700_000_000_000, "data": {"role": "assistant", "text": "こんにちは", "turn": 2}}


def test_a_user_fragment_carries_its_turn_and_interim_flag():
    # Act
    record = transcript_record(USER, "こんに", 1_700_000_000_000, turn=1_700_000_000_000, interim=True)

    # Assert
    assert record == {
        "T": 1_700_000_000_000,
        "data": {"role": "user", "text": "こんに", "turn": 1_700_000_000_000, "interim": True},
    }


def test_an_empty_final_user_record_retracts_its_turn():
    # Act
    record = transcript_record(USER, "", 1_700_000_000_000, turn=1_700_000_000_000)

    # Assert
    assert record == {
        "T": 1_700_000_000_000,
        "data": {"role": "user", "text": "", "turn": 1_700_000_000_000},
    }


def upcoming_times():
    return iter(range(1_700_000_000_000, 1_700_000_001_000))


async def test_user_fragments_share_a_turn_and_the_final_replaces_them(monkeypatch):
    # Arrange
    times = upcoming_times()
    monkeypatch.setattr(transcript_module, "_now_ms", lambda: next(times))
    timeline = RecordingTimeline()
    aggregator = FakeUserAggregator(timeline)
    user = UserTranscript(aggregator)

    # Act: Gemini reports the utterance as a growing hypothesis, then finalizes the same text
    await timeline.run(user.tap, [interim("こんに"), interim("こんにちは"), transcription("こんにちは")])
    await aggregator.stop_turn("こんにちは")

    # Assert: the finalized segment adds no duplicate interim record
    turn = 1_700_000_000_000
    assert timeline.records == [
        {"T": turn + 1, "data": {"role": "user", "text": "こんに", "turn": turn, "interim": True}},
        {"T": turn + 2, "data": {"role": "user", "text": "こんにちは", "turn": turn, "interim": True}},
        {"T": turn + 3, "data": {"role": "user", "text": "こんにちは", "turn": turn}},
    ]


async def test_a_fragment_adds_the_interim_hypothesis_to_its_finalized_segments(monkeypatch):
    # Arrange
    times = upcoming_times()
    monkeypatch.setattr(transcript_module, "_now_ms", lambda: next(times))
    timeline = RecordingTimeline()
    aggregator = FakeUserAggregator(timeline)
    user = UserTranscript(aggregator)

    # Act
    await timeline.run(user.tap, [transcription("こんにちは"), transcription("元気ですか"), interim("はい")])
    await aggregator.stop_turn("こんにちは 元気ですか はい")

    # Assert
    turn = 1_700_000_000_000
    assert [record["data"]["text"] for record in timeline.records] == [
        "こんにちは",
        "こんにちは 元気ですか",
        "こんにちは 元気ですか はい",
        "こんにちは 元気ですか はい",
    ]
    assert [record["data"].get("interim") for record in timeline.records] == [True, True, True, None]
    assert {record["data"]["turn"] for record in timeline.records} == {turn}


async def test_a_turn_that_stops_with_no_fragments_sends_nothing(monkeypatch):
    # Arrange
    times = upcoming_times()
    monkeypatch.setattr(transcript_module, "_now_ms", lambda: next(times))
    timeline = RecordingTimeline()
    aggregator = FakeUserAggregator(timeline)
    user = UserTranscript(aggregator)

    # Act
    await aggregator.stop_turn(None)

    # Assert
    assert timeline.records == []

    # Act: the next fragment starts a fresh turn
    await timeline.run(user.tap, [interim("こんにちは")])

    # Assert
    assert timeline.records == [
        {
            "T": 1_700_000_000_001,
            "data": {"role": "user", "text": "こんにちは", "turn": 1_700_000_000_000, "interim": True},
        }
    ]


async def test_an_empty_stop_after_fragments_retracts_the_turn(monkeypatch):
    # Arrange
    times = upcoming_times()
    monkeypatch.setattr(transcript_module, "_now_ms", lambda: next(times))
    timeline = RecordingTimeline()
    aggregator = FakeUserAggregator(timeline)
    user = UserTranscript(aggregator)

    # Act: the speech-to-text service showed fragments, then the turn stopped with only whitespace
    await timeline.run(user.tap, [interim("こんに")])
    await aggregator.stop_turn("   ")

    # Assert: a final record of empty text retracts the same turn
    turn = 1_700_000_000_000
    assert timeline.records == [
        {"T": turn + 1, "data": {"role": "user", "text": "こんに", "turn": turn, "interim": True}},
        {"T": turn + 2, "data": {"role": "user", "text": "", "turn": turn}},
    ]

    # Act: the next utterance starts a fresh turn
    await timeline.run(user.tap, [interim("おはよう")])

    # Assert
    assert timeline.records[-1]["data"]["turn"] != turn


async def test_a_fragment_arriving_while_the_final_is_pushed_gets_its_own_turn(monkeypatch):
    # Arrange
    times = upcoming_times()
    monkeypatch.setattr(transcript_module, "_now_ms", lambda: next(times))
    timeline = RecordingTimeline()
    aggregator = BlockingUserAggregator(timeline)
    user = UserTranscript(aggregator)
    await timeline.run(user.tap, [interim("一つ目")])

    # Act: while the final record of the first turn is being pushed, the next turn starts speaking
    stopping = asyncio.create_task(aggregator.stop_turn("一つ目"))
    await aggregator.entered.wait()
    await timeline.run(user.tap, [interim("二つ目")])
    aggregator.release.set()
    await stopping

    # Assert: the final keeps the first turn and the fragment starts a second turn
    records = timeline.records
    first_turn = records[0]["data"]["turn"]
    final = next(
        record for record in records if record["data"]["text"] == "一つ目" and "interim" not in record["data"]
    )
    second = next(record for record in records if record["data"]["text"] == "二つ目")
    assert final["data"]["turn"] == first_turn
    assert second["data"]["turn"] != first_turn


async def test_user_fragments_and_final_keep_their_order_through_the_aggregator(monkeypatch):
    # Arrange
    times = upcoming_times()
    monkeypatch.setattr(transcript_module, "_now_ms", lambda: next(times))
    timeline = RecordingTimeline()
    aggregator = HeldFrameAggregator()
    two_records = asyncio.Event()
    sink = RecordSink(timeline, two_records)
    user = UserTranscript(aggregator)
    worker = PipelineWorker(Pipeline([user.tap, aggregator, sink]), cancel_on_idle_timeout=False, enable_rtvi=False)
    started = asyncio.Event()

    @worker.event_handler("on_pipeline_started")
    async def _on_pipeline_started(_worker, _frame):
        started.set()

    runner = WorkerRunner()
    await runner.add_workers(worker)

    async def drive():
        await asyncio.wait_for(started.wait(), timeout=1.0)
        await worker.queue_frame(HoldFrame())
        await asyncio.wait_for(aggregator.entered.wait(), timeout=1.0)
        await worker.queue_frame(interim("こんに"))
        await asyncio.wait_for(aggregator.interim_forwarded.wait(), timeout=1.0)
        await user._on_user_turn_stopped(
            aggregator, None, UserTurnStoppedMessage(content="こんにちは", timestamp="")
        )
        aggregator.release.set()
        await asyncio.wait_for(two_records.wait(), timeout=1.0)
        await worker.queue_frame(EndFrame())

    # Act
    await asyncio.gather(runner.run(), drive())

    # Assert: the final cannot overtake the fragment still queued at the held aggregator
    assert [(record["data"]["text"], record["data"].get("interim")) for record in timeline.records] == [
        ("こんに", True),
        ("こんにちは", None),
    ]


async def test_consecutive_turns_get_distinct_ids_even_when_the_clock_stands_still(monkeypatch):
    # Arrange
    monkeypatch.setattr(transcript_module, "_now_ms", lambda: 1_700_000_000_000)
    timeline = RecordingTimeline()
    aggregator = FakeUserAggregator(timeline)
    user = UserTranscript(aggregator)

    # Act
    await timeline.run(user.tap, [interim("一つ目")])
    await aggregator.stop_turn("一つ目")
    await timeline.run(user.tap, [interim("二つ目")])
    await aggregator.stop_turn("二つ目")

    # Assert
    assert [record["data"]["turn"] for record in timeline.records] == [
        1_700_000_000_000,
        1_700_000_000_000,
        1_700_000_000_001,
        1_700_000_000_001,
    ]


async def test_speaker_leaving_mid_turn_retracts_the_open_turn(monkeypatch):
    # Arrange
    times = upcoming_times()
    monkeypatch.setattr(transcript_module, "_now_ms", lambda: next(times))
    timeline = RecordingTimeline()
    user = UserTranscript(FakeUserAggregator(timeline))

    # Act
    await timeline.run(user.tap, [interim("こんに")])
    await user.speaker_left()

    # Assert: the interim fragment is retracted with the same turn
    turn = 1_700_000_000_000
    assert timeline.records == [
        {"T": turn + 1, "data": {"role": "user", "text": "こんに", "turn": turn, "interim": True}},
        {"T": turn + 2, "data": {"role": "user", "text": "", "turn": turn}},
    ]

    # Act: the next speaker starts a new turn
    await timeline.run(user.tap, [interim("おはよう")])

    # Assert
    assert timeline.records[-1]["data"]["turn"] != turn


async def test_speaker_leaving_without_an_open_turn_sends_nothing():
    # Arrange
    timeline = RecordingTimeline()
    user = UserTranscript(FakeUserAggregator(timeline))

    # Act
    await user.speaker_left()

    # Assert
    assert timeline.records == []


async def test_each_sentence_shows_as_it_starts_to_play():
    # Arrange: the TTS synthesized the whole answer before any of it played
    timeline = RecordingTimeline()
    answer = AnswerTranscript()
    await timeline.run(answer.synthesized, [sentence("こんにちは。"), sentence("いい天気ですね。"), LLMFullResponseEndFrame()])
    shown_before_playing = list(timeline.records)

    # Act: the output transport plays it; a sentence's text passes once its audio has played
    await timeline.run(
        answer.spoken,
        [BotStartedSpeakingFrame(), SleepFrame(), sentence("こんにちは。"), sentence("いい天気ですね。"), LLMFullResponseEndFrame()],
    )

    # Assert
    assert shown_before_playing == []
    assert answers(timeline) == [(1, "こんにちは。"), (1, "こんにちは。 いい天気ですね。")]


async def test_a_sentence_synthesized_after_the_one_before_played_shows_at_once():
    # Arrange: the first sentence played before the TTS finished the second
    timeline = RecordingTimeline()
    answer = AnswerTranscript()
    await timeline.run(answer.synthesized, [sentence("こんにちは。")])
    await timeline.run(answer.spoken, [BotStartedSpeakingFrame(), SleepFrame(), sentence("こんにちは。")])

    # Act
    await timeline.run(answer.synthesized, [sentence("長い二つ目の文です。")])

    # Assert
    assert answers(timeline) == [(1, "こんにちは。"), (1, "こんにちは。 長い二つ目の文です。")]


async def test_the_next_answer_starts_a_new_turn():
    # Arrange
    timeline = RecordingTimeline()
    answer = AnswerTranscript()
    await timeline.run(
        answer.synthesized, [sentence("一つ目。"), LLMFullResponseEndFrame(), sentence("二つ目。"), LLMFullResponseEndFrame()]
    )

    # Act
    await timeline.run(
        answer.spoken,
        [
            BotStartedSpeakingFrame(),
            SleepFrame(),
            sentence("一つ目。"),
            LLMFullResponseEndFrame(),
            BotStartedSpeakingFrame(),
            SleepFrame(),
            sentence("二つ目。"),
        ],
    )

    # Assert
    assert answers(timeline) == [(1, "一つ目。"), (2, "二つ目。")]


async def test_an_interruption_drops_the_sentences_not_yet_shown():
    # Arrange
    timeline = RecordingTimeline()
    answer = AnswerTranscript()
    await timeline.run(answer.synthesized, [sentence("途中まで。"), sentence("言わなかった文。")])

    # Act: the interruption is a system frame, which would overtake a sentence still queued
    await timeline.run(answer.spoken, [BotStartedSpeakingFrame(), SleepFrame(), InterruptionFrame(), sentence("途中まで。")])

    # Assert
    assert answers(timeline) == [(1, "途中まで。")]

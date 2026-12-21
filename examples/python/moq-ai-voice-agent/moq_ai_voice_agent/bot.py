import argparse
import asyncio
import os
from collections.abc import Awaitable, Callable
from functools import partial

import moq_wasm
from moq_bot_job.bot_job import BotDispatcher, BotJob, add_bot_job_arguments, serve_bot_job
from moq_system_one_bot.relay import stay_connected
from moq_wasm.pipecat import MoqWasmParams, MoqWasmTransport
from pipecat.audio.vad.silero import SileroVADAnalyzer
from pipecat.frames.frames import Frame, TTSSpeakFrame
from pipecat.pipeline.pipeline import Pipeline
from pipecat.pipeline.worker import PipelineWorker, ProcessorUnusablePolicy
from pipecat.processors.aggregators.llm_context import LLMContext
from pipecat.processors.aggregators.llm_response_universal import LLMContextAggregatorPair, LLMUserAggregatorParams
from pipecat.processors.filters.function_filter import FunctionFilter
from pipecat.transcriptions.language import Language
from pipecat.workers.runner import WorkerRunner

from moq_ai_voice_agent import transcript
from moq_ai_voice_agent.gemini import GeminiServices, VertexProject
from moq_ai_voice_agent.listener import Listener

# The transcript is kept for FETCH as long as the bot service lets a room's bot run.
TRANSCRIPT_RETENTION_SECONDS = 60 * 60
LANGUAGE = Language.JA_JP
VOICE = "Kore"
# Gemini Live closes a session that gets no audio for a minute, and pipecat's Gemini STT gives up after
# three such closes in a row. Nobody may speak for longer than that: before the first participant
# joins, or while the one the bot listens to is muted. Silence sent after this many seconds without
# audio keeps the session open.
STT_KEEPALIVE_SECONDS = 10.0
SYSTEM_INSTRUCTION = (
    "あなたはユーザーと音声で会話するアシスタントです。"
    "あなたの返答は音声合成で読み上げられるので、記号、箇条書き、Markdown、絵文字を使わず、"
    "話し言葉の短い文で、1 回に 2、3 文までで答えてください。"
)
# Spoken by TTS when someone joins a room the bot is alone in, so the bot greets first and the
# person knows they can talk. The page shows it as the bot's turn, and pipecat adds it to the LLM
# context as an assistant message.
GREETING = "こんにちは。何でも気軽に話しかけてくださいね。"


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Talk through Gemini in the MoQ AI Voice Agent room the bot service launched the bot for"
    )
    parser.set_defaults(bot="moq-ai-voice-agent")
    add_bot_job_arguments(parser)
    parser.add_argument(
        "--vertex-project",
        help="call Gemini on this Google Cloud project's Vertex AI with the application default credentials "
        "instead of the Gemini API with GOOGLE_API_KEY",
    )
    return parser.parse_args()


def voice_pipeline(
    gemini: GeminiServices, transport: MoqWasmTransport, listener: Listener
) -> tuple[Pipeline, transcript.UserTranscript]:
    stt = gemini.stt(keepalive_timeout=STT_KEEPALIVE_SECONDS)
    llm = gemini.llm(SYSTEM_INSTRUCTION)
    tts = gemini.tts(VOICE)
    aggregators = LLMContextAggregatorPair(
        LLMContext(), user_params=LLMUserAggregatorParams(vad_analyzer=SileroVADAnalyzer())
    )
    user = transcript.UserTranscript(aggregators.user())
    answer = transcript.AnswerTranscript()
    pipeline = Pipeline(
        [
            transport.input(),
            FunctionFilter(listener.accepts, filter_system_frames=True),
            stt,
            user.tap,
            aggregators.user(),
            llm,
            tts,
            answer.synthesized,
            transport.output(),
            answer.spoken,
            aggregators.assistant(),
        ]
    )
    return pipeline, user


async def handle_client_disconnected(
    listener: Listener, user_transcript: transcript.UserTranscript, participant_id: str
) -> None:
    was_listened = listener.current == participant_id
    listener.left(participant_id)
    if was_listened:
        await user_transcript.speaker_left()


async def greet_first_participant(
    listener: Listener, participant_id: str, queue_frame: Callable[[Frame], Awaitable[None]]
) -> None:
    if listener.joined(participant_id):
        await queue_frame(TTSSpeakFrame(GREETING))


async def talk_in_session(gemini: GeminiServices, job: BotJob, session: moq_wasm.Session) -> None:
    # The page publishes its microphone one level under the room, and the bot its voice and transcript
    # at `<room>/bots/voice-agent` (examples/browser/examples/moq-ai-voice-agent/main.ts).
    transport = MoqWasmTransport(
        session,
        MoqWasmParams(
            room=job.namespace_prefix,
            broadcast=job.broadcast,
            audio_in_enabled=True,
            audio_out_enabled=True,
            event_timelines_out={transcript.TRACK_NAME: TRANSCRIPT_RETENTION_SECONDS},
            empty_timeout=job.grace_seconds,
        ),
    )
    listener = Listener()
    pipeline, user_transcript = voice_pipeline(gemini, transport, listener)
    worker = PipelineWorker(
        pipeline,
        enable_rtvi=False,
        idle_timeout_secs=None,
        # A room the relay refuses leaves the transport unusable: end the pipeline, not idle in it.
        processor_unusable_policy=ProcessorUnusablePolicy.CANCEL,
    )

    @transport.event_handler("on_client_connected")
    async def on_client_connected(_, participant_id: str):
        await greet_first_participant(listener, participant_id, worker.queue_frame)

    @transport.event_handler("on_client_disconnected")
    async def on_client_disconnected(_, participant_id: str):
        await handle_client_disconnected(listener, user_transcript, participant_id)
    # serve_bot_job owns SIGINT and SIGTERM.
    runner = WorkerRunner(handle_sigint=False)

    @transport.event_handler("on_room_empty")
    async def on_room_empty(_):
        await runner.cancel()

    await runner.add_workers(worker)
    await runner.run()


async def talk_in_room(args: argparse.Namespace, gemini: GeminiServices, job: BotJob, dispatcher: BotDispatcher) -> None:
    await stay_connected(args, dispatcher, partial(talk_in_session, gemini, job))


async def main():
    args = parse_args()
    if args.vertex_project:
        gemini = GeminiServices(LANGUAGE, vertex=VertexProject(args.vertex_project))
    elif api_key := os.environ.get("GOOGLE_API_KEY"):
        gemini = GeminiServices(LANGUAGE, api_key=api_key)
    else:
        raise SystemExit("set GOOGLE_API_KEY to a Gemini API key, or pass --vertex-project")
    await serve_bot_job(args, partial(talk_in_room, args, gemini))


if __name__ == "__main__":
    asyncio.run(main())

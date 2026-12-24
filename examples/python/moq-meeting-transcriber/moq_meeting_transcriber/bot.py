import argparse
import asyncio
from collections.abc import Callable
from functools import partial

import aiohttp
import moq_wasm
from faster_whisper import WhisperModel
from loguru import logger
from moq_bot_job.bot_job import BotDispatcher, BotJob, add_bot_job_arguments, serve_bot_job
from moq_bot_job.identity_token import add_identity_token_arguments, identity_token_from_arguments

from moq_meeting_transcriber.asr import (
    GRANITE_SPEECH,
    HAAS_JA,
    HAAS_JA_STYLES,
    GraniteSpeechRecognizer,
    HaasRecognizer,
    HttpRecognizer,
)
from moq_meeting_transcriber.cohere import NAME as COHERE
from moq_meeting_transcriber.cohere import load_cohere
from moq_meeting_transcriber.cpu_model import SharedCpuModel, Transcribe
from moq_meeting_transcriber.granite import NAME as GRANITE
from moq_meeting_transcriber.granite import load_granite
from moq_meeting_transcriber.haas_ternary import NAME as HAAS_TERNARY
from moq_meeting_transcriber.haas_ternary import load_haas_ternary
from moq_meeting_transcriber.kanaria import NAME as KANARIA
from moq_meeting_transcriber.kanaria import load_kanaria
from moq_meeting_transcriber.room import Room
from moq_meeting_transcriber.stt import Recognizer, SharedWhisper

DEFAULT_MODEL = "small"
DEFAULT_ASR = "whisper"
CPU_MODELS: dict[str, Callable[[], Transcribe]] = {
    GRANITE: load_granite,
    COHERE: load_cohere,
    KANARIA: load_kanaria,
    HAAS_TERNARY: load_haas_ternary,
}


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Transcribe every participant of the MoQ Meeting room the bot service launched the bot for"
    )
    parser.set_defaults(bot="moq-meeting-transcriber")
    add_bot_job_arguments(parser)
    parser.add_argument("--model", default=DEFAULT_MODEL, help="the faster-whisper model of `whisper`, such as small")
    parser.add_argument(
        "--asr",
        action="append",
        default=[],
        metavar="NAME=URL",
        help="a speech recognition service with the OpenAI-compatible API that serves the model NAME, "
        f"which a page picks with the option asr=NAME; {GRANITE_SPEECH} is called through the chat API, any other "
        "through the transcription API; repeatable",
    )
    add_identity_token_arguments(parser)
    return parser.parse_args()


def http_services(args: argparse.Namespace) -> dict[str, str]:
    services = {}
    for entry in args.asr:
        name, separator, url = entry.partition("=")
        if not separator or not name or not url:
            raise SystemExit(f"--asr wants NAME=URL, got {entry!r}")
        services[name] = url
    return services


def recognizer_named(
    args: argparse.Namespace, http: aiohttp.ClientSession, name: str, style: str | None = None
) -> Recognizer:
    """The recognizer the room's option `asr` names, writing in the option `style` (`haas-ja` only). Raises
    ValueError for a recognizer the bot was not started with, or a style it does not offer."""
    if style is not None and (name != HAAS_JA or style not in HAAS_JA_STYLES):
        raise ValueError(f"style {style!r} is not offered by asr {name!r}; {HAAS_JA} offers {list(HAAS_JA_STYLES)}")
    if name == DEFAULT_ASR:
        return SharedWhisper(asyncio.ensure_future(load_whisper(args.model)))
    if name in CPU_MODELS:
        return SharedCpuModel(name, CPU_MODELS[name])
    services = http_services(args)
    url = services.get(name)
    if url is None:
        offered = sorted({DEFAULT_ASR, *CPU_MODELS, *services})
        raise ValueError(f"unknown asr {name!r}; this transcriber offers {offered}")
    token = identity_token_from_arguments(args, http, url)
    if name == HAAS_JA:
        return HaasRecognizer(name, url, http, token, style or HAAS_JA_STYLES[0])
    recognizer = GraniteSpeechRecognizer if name == GRANITE_SPEECH else HttpRecognizer
    return recognizer(name, url, http, token)


async def transcribe_room(args: argparse.Namespace, job: BotJob, dispatcher: BotDispatcher) -> None:
    async with aiohttp.ClientSession() as http:
        recognizer = recognizer_named(args, http, job.options.get("asr", DEFAULT_ASR), job.options.get("style"))
        token = await dispatcher.token()

        async def connect() -> moq_wasm.Session:
            nonlocal token
            try:
                return await moq_wasm.connect(
                    args.relay_url,
                    verify_certificate=not args.insecure,
                    token=token,
                    refresh_token=dispatcher.refresh if token else None,
                )
            except RuntimeError:
                token = await dispatcher.token_to_reconnect(token)
                raise

        await Room(connect, job.namespace_prefix, recognizer, job.grace_seconds).run()


async def load_whisper(name: str) -> WhisperModel:
    logger.info(f"loading Whisper {name}")
    model = await asyncio.to_thread(WhisperModel, name, device="cpu", compute_type="int8")
    logger.info(f"Whisper {name} loaded")
    return model


async def main():
    args = parse_args()
    await serve_bot_job(args, partial(transcribe_room, args))


if __name__ == "__main__":
    asyncio.run(main())

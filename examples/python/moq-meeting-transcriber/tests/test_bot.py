import argparse

import aiohttp
import pytest

from moq_meeting_transcriber.asr import GRANITE_SPEECH, GraniteSpeechRecognizer, HaasRecognizer, HttpRecognizer
from moq_meeting_transcriber.bot import recognizer_named
from moq_meeting_transcriber.cpu_model import SharedCpuModel

ARGS = argparse.Namespace(
    asr=[f"{GRANITE_SPEECH}=https://granite.example", "qwen3-asr=https://qwen.example", "haas-ja=https://haas.example"],
    gcloud_auth=False,
    metadata_auth=False,
)


@pytest.mark.parametrize(
    ("name", "expected"),
    [
        ("granite-speech-5-470m", SharedCpuModel),
        ("cohere-transcribe-2.0-nano", SharedCpuModel),
        ("kanaria-v1.0", SharedCpuModel),
        ("haas-ja-ternary", SharedCpuModel),
        (GRANITE_SPEECH, GraniteSpeechRecognizer),
        ("qwen3-asr", HttpRecognizer),
        ("haas-ja", HaasRecognizer),
    ],
)
async def test_the_option_picks_the_recognizer(name, expected):
    async with aiohttp.ClientSession() as http:
        # Act
        recognizer = recognizer_named(ARGS, http, name)

    # Assert
    assert type(recognizer) is expected
    assert recognizer.name == name


async def test_a_recognizer_the_bot_was_not_started_with_is_refused():
    async with aiohttp.ClientSession() as http:
        # Act / Assert
        with pytest.raises(ValueError, match="unknown asr"):
            recognizer_named(ARGS, http, "https://elsewhere.example")


@pytest.mark.parametrize(
    ("name", "style"),
    [("qwen3-asr", "intended"), ("haas-ja", "summary")],
    ids=["recognizer without styles", "unknown style"],
)
async def test_a_style_the_recognizer_does_not_offer_is_refused(name, style):
    async with aiohttp.ClientSession() as http:
        # Act / Assert
        with pytest.raises(ValueError, match="style"):
            recognizer_named(ARGS, http, name, style)

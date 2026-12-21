import re

import pytest

from moq_ai_voice_agent.options import (
    DEFAULT_LLM,
    DEFAULT_STT,
    DEFAULT_TTS,
    LANGUAGES,
    LLM_MODELS,
    SITUATIONS,
    STT_MODELS,
    TTS_MODELS,
    VOICE_RULES,
    BotOptions,
    parse_options,
)


def test_defaults_match_todays_behaviour():
    # Act
    options = parse_options({})

    # Assert
    assert options == BotOptions()
    assert options.stt == "gemini-transcribe-live-1"
    assert options.llm == "gemini-4-hydrogen"
    assert options.tts == "gemini-3.8-flash-lite-tts"
    assert options.situation == "assistant"
    assert options.language == "ja"
    assert (DEFAULT_STT, DEFAULT_LLM, DEFAULT_TTS) == (options.stt, options.llm, options.tts)


@pytest.mark.parametrize("stt", list(STT_MODELS))
def test_every_stt_model_is_accepted(stt):
    # Act
    options = parse_options({"stt": stt})

    # Assert
    assert options.stt == stt


@pytest.mark.parametrize("llm", LLM_MODELS)
def test_every_llm_model_is_accepted(llm):
    # Act
    options = parse_options({"llm": llm})

    # Assert
    assert options.llm == llm


@pytest.mark.parametrize("tts", list(TTS_MODELS))
def test_every_tts_model_is_accepted(tts):
    # Act
    options = parse_options({"tts": tts})

    # Assert
    assert options.tts == tts


@pytest.mark.parametrize("situation", list(SITUATIONS))
def test_every_situation_is_accepted(situation):
    # Act
    options = parse_options({"situation": situation})

    # Assert
    assert options.situation == situation


@pytest.mark.parametrize("language", LANGUAGES)
def test_every_language_is_accepted(language):
    # Act
    options = parse_options({"language": language})

    # Assert
    assert options.language == language


def test_unknown_option_key_is_rejected():
    # Act / Assert
    with pytest.raises(ValueError, match="unknown option"):
        parse_options({"prompt": "you are a pirate"})


@pytest.mark.parametrize(
    ("raw", "match"),
    [
        ({"stt": "unknown-stt"}, "unknown stt"),
        ({"llm": "unknown-llm"}, "unknown llm"),
        ({"tts": "unknown-tts"}, "unknown tts"),
        ({"situation": "pirate"}, "unknown situation"),
        ({"language": "fr"}, "unknown language"),
        ({"stt": 1}, "unknown stt"),
    ],
)
def test_unknown_option_value_is_rejected(raw, match):
    # Act / Assert
    with pytest.raises(ValueError, match=match):
        parse_options(raw)


def test_non_object_options_are_rejected():
    # Act / Assert
    with pytest.raises(TypeError, match="JSON object"):
        parse_options(["assistant"])


@pytest.mark.parametrize("situation", list(SITUATIONS))
@pytest.mark.parametrize("language", LANGUAGES)
def test_each_situation_has_a_prompt_and_greeting_in_both_languages(situation, language):
    # Arrange
    options = BotOptions(situation=situation, language=language)

    # Act
    prompt = options.prompt
    greeting = options.greeting

    # Assert
    assert prompt.strip()
    assert greeting.strip()
    assert VOICE_RULES[language] in prompt
    assert 1 <= len(re.findall(r"[。．.!?？]", greeting)) <= 2
    assert SITUATIONS[situation]["prompt"]["ja"] != SITUATIONS[situation]["prompt"]["en"]
    assert SITUATIONS[situation]["greeting"]["ja"] != SITUATIONS[situation]["greeting"]["en"]

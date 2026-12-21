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


def test_default_prompt_and_greeting_match_the_original_assistant():
    # Act
    options = BotOptions()

    # Assert
    assert options.prompt == (
        "あなたはユーザーと音声で会話するアシスタントです。"
        "あなたの返答は音声合成で読み上げられるので、記号、箇条書き、Markdown、絵文字を使わず、"
        "話し言葉の短い文で、1 回に 2、3 文までで答えてください。"
    )
    assert options.greeting == "こんにちは。何でも気軽に話しかけてくださいね。"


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


@pytest.mark.parametrize("language", LANGUAGES)
def test_english_teacher_speaks_english_whatever_language_is_chosen(language):
    # Arrange / Act
    options = BotOptions(situation="english-teacher", language=language)

    # Assert: the learner speaks English, and language only chooses the prompt policy
    assert options.speech_language == "en"
    assert options.speech_language_code == "en-US"
    assert options.greeting == SITUATIONS["english-teacher"]["greeting"]["en"]


@pytest.mark.parametrize("situation", ["mental-health", "online-friend"])
@pytest.mark.parametrize("language", LANGUAGES)
def test_disclosed_ai_prompts_never_claim_to_be_human(situation, language):
    # Act
    prompt = BotOptions(situation=situation, language=language).prompt

    # Assert
    assert "AI" in prompt
    if language == "en":
        assert "Never claim to be human" in prompt
    else:
        assert "人間だと名乗" in prompt


def test_mental_health_prompt_is_a_supportive_listener_with_verified_crisis_numbers():
    # Arrange
    ja = BotOptions(situation="mental-health", language="ja").prompt
    en = BotOptions(situation="mental-health", language="en").prompt

    # Assert
    assert "カウンセラー" not in ja
    assert "counsellor" not in en
    assert "サポーティブリスナー" in ja
    assert "supportive listener" in en
    assert "専門家によるケアの代わりにはならない" in ja
    assert "not a substitute for professional care" in en
    assert "0570-783-556" in ja
    assert "0120-279-338" in ja
    assert "0800-300-8355" in en
    assert "119" in ja and "119" in en


def test_clinic_reception_greeting_says_demo_and_asks_for_no_real_personal_details():
    # Arrange
    ja = BotOptions(situation="clinic-reception", language="ja")
    en = BotOptions(situation="clinic-reception", language="en")

    # Assert
    assert "架空" in ja.greeting and "デモ" in ja.greeting and "実在の個人情報" in ja.greeting
    assert "fictional clinic" in en.greeting and "demo" in en.greeting
    assert "real personal details" in en.greeting
    assert "作り話" in ja.prompt
    assert "made-up" in en.prompt

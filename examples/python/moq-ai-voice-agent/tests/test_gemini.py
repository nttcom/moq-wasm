import pipecat.services.google.stt as stt_module
import pipecat.services.google.tts as tts_module
import pipecat.services.google.vertex.llm as vertex_llm_module
import pytest
from pipecat.processors.frame_processor import FrameProcessor
from pipecat.services.google.gemini_live.stt import GeminiSTTService
from pipecat.services.google.llm import GoogleLLMService
from pipecat.services.google.stt import GoogleSTTService
from pipecat.services.google.tts import GeminiTTSService, GoogleTTSService
from pipecat.transcriptions.language import Language

from moq_ai_voice_agent.bot import voice_pipeline
from moq_ai_voice_agent.gemini import STT_LOCATION, VERTEX_LOCATION, GeminiServices, VertexProject
from moq_ai_voice_agent.listener import Listener
from moq_ai_voice_agent.options import LLM_MODELS, STT_MODELS, TTS_MODELS, BotOptions


class OfflineVertexProject(VertexProject):
    def client(self, location: str = VERTEX_LOCATION):
        return location


class _FakeCredentials:
    pass


class FakeTransport:
    def input(self) -> FrameProcessor:
        return FrameProcessor()

    def output(self) -> FrameProcessor:
        return FrameProcessor()


@pytest.fixture
def offline_clients(monkeypatch):
    def fake_default(scopes=None):
        return _FakeCredentials(), "project"

    monkeypatch.setattr(stt_module, "default", fake_default)
    monkeypatch.setattr(stt_module.speech_v2, "SpeechAsyncClient", lambda **kwargs: object())
    monkeypatch.setattr(tts_module, "default", fake_default)
    monkeypatch.setattr(tts_module.texttospeech_v1, "TextToSpeechAsyncClient", lambda **kwargs: object())
    monkeypatch.setattr(vertex_llm_module, "_vertex_credentials", lambda *args, **kwargs: _FakeCredentials())
    monkeypatch.setattr(vertex_llm_module, "Client", lambda **kwargs: object())


@pytest.mark.parametrize(("language", "code"), [("ja", "ja-JP"), ("en", "en-US")])
def test_on_vertex_ai_the_expected_language_goes_in_language_codes(language, code):
    # Arrange
    stt = GeminiServices(BotOptions(language=language), vertex=OfflineVertexProject("project")).stt()

    # Act
    transcription = stt._build_live_config().input_audio_transcription

    # Assert
    assert transcription.language_codes == [code]
    assert transcription.language_hints is None


def test_on_vertex_ai_transcription_uses_the_us_multi_region():
    # Act: the transcription model is not served from the global endpoint
    stt = GeminiServices(BotOptions(), vertex=OfflineVertexProject("project")).stt()

    # Assert
    assert stt._client == "us"


def test_on_the_gemini_api_the_expected_language_stays_a_hint():
    # Arrange
    stt = GeminiServices(BotOptions(), api_key="key").stt()

    # Act
    transcription = stt._build_live_config().input_audio_transcription

    # Assert
    assert transcription.language_hints.language_codes == ["ja-JP"]


@pytest.mark.parametrize("model", list(STT_MODELS))
def test_the_chosen_stt_model_reaches_the_service_settings(model, offline_clients):
    # Arrange
    services = GeminiServices(BotOptions(stt=model), vertex=OfflineVertexProject("project"))

    # Act
    stt = services.stt()

    # Assert
    assert stt._settings.model == model
    if STT_MODELS[model] == "cloud-speech":
        assert isinstance(stt, GoogleSTTService)
        assert stt._location == STT_LOCATION
    else:
        assert isinstance(stt, GeminiSTTService)


def test_cloud_stt_uses_the_selected_language(offline_clients):
    # Arrange
    services = GeminiServices(BotOptions(stt="chirp_3", language="en"), vertex=OfflineVertexProject("project"))

    # Act
    stt = services.stt()

    # Assert
    assert stt._settings.languages == [Language.EN_US]


@pytest.mark.parametrize("model", LLM_MODELS)
def test_the_chosen_llm_model_reaches_the_service_settings(model, offline_clients):
    # Arrange
    services = GeminiServices(BotOptions(llm=model), vertex=OfflineVertexProject("project"))

    # Act
    llm = services.llm("system prompt")

    # Assert
    assert llm._settings.model == model
    assert llm._settings.system_instruction == "system prompt"


def test_the_situation_prompt_reaches_the_llm_system_instruction(offline_clients):
    # Arrange
    options = BotOptions(situation="clinic-reception", language="en")
    services = GeminiServices(options, vertex=OfflineVertexProject("project"))

    # Act
    pipeline, _ = voice_pipeline(services, FakeTransport(), Listener())
    llm = next(processor for processor in pipeline.processors if isinstance(processor, GoogleLLMService))

    # Assert
    assert llm._settings.system_instruction == options.prompt


@pytest.mark.parametrize("model", list(TTS_MODELS))
def test_the_chosen_tts_model_reaches_the_service_settings(model, offline_clients):
    # Arrange
    services = GeminiServices(BotOptions(tts=model), vertex=OfflineVertexProject("project"))

    # Act
    tts = services.tts("Kore")

    # Assert
    assert tts._settings.model == model
    if TTS_MODELS[model] == "cloud-tts":
        assert isinstance(tts, GoogleTTSService)
        assert tts._settings.voice == "ja-JP-Chirp3-HD-Kore"
        assert tts._settings.language == "ja-JP"
    else:
        assert isinstance(tts, GeminiTTSService)
        assert tts._settings.voice == "Kore"
        assert tts._settings.language == Language.JA_JP


@pytest.mark.parametrize(
    ("language", "code", "enum"), [("ja", "ja-JP", Language.JA_JP), ("en", "en-US", Language.EN_US)]
)
def test_tts_uses_the_selected_language(language, code, enum, offline_clients):
    # Arrange
    gemini_services = GeminiServices(BotOptions(language=language), vertex=OfflineVertexProject("project"))
    cloud_services = GeminiServices(
        BotOptions(language=language, tts="chirp3-hd"), vertex=OfflineVertexProject("project")
    )

    # Act
    gemini_tts = gemini_services.tts("Kore")
    cloud_tts = cloud_services.tts("Kore")

    # Assert
    assert gemini_tts._settings.language == enum
    assert cloud_tts._settings.language == code
    assert cloud_tts._settings.voice == f"{code}-Chirp3-HD-Kore"


@pytest.mark.parametrize("language", ["ja", "en"])
def test_english_teacher_uses_english_stt_and_tts_whatever_language_is_chosen(language, offline_clients):
    # Arrange
    cloud_services = GeminiServices(
        BotOptions(situation="english-teacher", language=language, stt="chirp_3", tts="chirp3-hd"),
        vertex=OfflineVertexProject("project"),
    )
    gemini_services = GeminiServices(
        BotOptions(situation="english-teacher", language=language),
        vertex=OfflineVertexProject("project"),
    )

    # Act
    cloud_stt = cloud_services.stt()
    cloud_tts = cloud_services.tts("Kore")
    gemini_stt = gemini_services.stt()
    gemini_tts = gemini_services.tts("Kore")

    # Assert
    assert cloud_stt._settings.languages == [Language.EN_US]
    assert cloud_tts._settings.language == "en-US"
    assert cloud_tts._settings.voice == "en-US-Chirp3-HD-Kore"
    assert gemini_stt._build_live_config().input_audio_transcription.language_codes == ["en-US"]
    assert gemini_tts._settings.language == Language.EN_US


def test_gemini_live_stt_receives_the_keepalive_timeout(offline_clients):
    # Arrange
    services = GeminiServices(BotOptions(), vertex=OfflineVertexProject("project"))

    # Act
    stt = services.stt(keepalive_timeout=10.0)

    # Assert
    assert stt._keepalive_timeout == 10.0


def test_cloud_stt_does_not_receive_a_keepalive_timeout(offline_clients):
    # Arrange
    services = GeminiServices(BotOptions(stt="chirp_3"), vertex=OfflineVertexProject("project"))

    # Act
    stt = services.stt(keepalive_timeout=10.0)

    # Assert: pipecat's GoogleSTTService never starts its keepalive task
    assert stt._keepalive_timeout is None

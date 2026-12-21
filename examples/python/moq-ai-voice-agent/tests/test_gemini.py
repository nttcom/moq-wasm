from pipecat.transcriptions.language import Language

from moq_ai_voice_agent.gemini import VERTEX_LOCATION, GeminiServices, VertexProject


class OfflineVertexProject(VertexProject):
    def client(self, location: str = VERTEX_LOCATION):
        return location


def test_on_vertex_ai_the_expected_language_goes_in_language_codes():
    # Arrange
    stt = GeminiServices(Language.JA_JP, vertex=OfflineVertexProject("project")).stt()

    # Act
    transcription = stt._build_live_config().input_audio_transcription

    # Assert
    assert transcription.language_codes == ["ja-JP"]
    assert transcription.language_hints is None


def test_on_vertex_ai_transcription_uses_the_us_multi_region():
    # Act: the transcription model is not served from the global endpoint
    stt = GeminiServices(Language.JA_JP, vertex=OfflineVertexProject("project")).stt()

    # Assert
    assert stt._client == "us"


def test_on_the_gemini_api_the_expected_language_stays_a_hint():
    # Arrange
    stt = GeminiServices(Language.JA_JP, api_key="key").stt()

    # Act
    transcription = stt._build_live_config().input_audio_transcription

    # Assert
    assert transcription.language_hints.language_codes == ["ja-JP"]

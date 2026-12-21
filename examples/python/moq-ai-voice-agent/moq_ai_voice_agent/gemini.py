from dataclasses import dataclass

from google import genai
from google.genai.types import AudioTranscriptionConfig, LiveConnectConfig
from pipecat.services.google.gemini_live.stt import GeminiSTTService
from pipecat.services.google.llm import GoogleLLMService
from pipecat.services.google.stt import GoogleSTTService
from pipecat.services.google.tts import GeminiTTSService, GoogleTTSService
from pipecat.services.google.vertex.llm import GoogleVertexLLMService
from pipecat.transcriptions.language import Language

from moq_ai_voice_agent.options import STT_MODELS, TTS_MODELS, BotOptions

# The Gemini chat and TTS models are served from Vertex AI's global endpoint only.
VERTEX_LOCATION = "global"
# The transcription model is served from the `us` and `eu` multi-regions only, not from `global`.
STT_LOCATION = "us"
LANGUAGE_ENUMS = {"ja": Language.JA_JP, "en": Language.EN_US}


@dataclass(frozen=True)
class VertexProject:
    """Called with the application default credentials, such as a Cloud Run service account's."""

    project: str

    def client(self, location: str = VERTEX_LOCATION) -> genai.Client:
        return genai.Client(vertexai=True, project=self.project, location=location)


@dataclass(frozen=True)
class GeminiServices:
    """pipecat's Gemini STT and TTS reach the Gemini API only, so on Vertex AI subclasses give them a
    Vertex AI client."""

    options: BotOptions
    api_key: str | None = None
    vertex: VertexProject | None = None

    @property
    def language(self) -> Language:
        return LANGUAGE_ENUMS[self.options.speech_language]

    def stt(self, *, keepalive_timeout: float | None = None) -> GeminiSTTService | GoogleSTTService:
        kind = STT_MODELS[self.options.stt]
        if kind == "cloud-speech":
            # pipecat's GoogleSTTService accepts keepalive_timeout but never starts a keepalive task and
            # does not implement _send_keepalive. Without audio for about 10 s the stream aborts with a
            # 409 error and reconnects, so keepalive_timeout is not passed to it.
            settings = GoogleSTTService.Settings(model=self.options.stt, languages=[self.language])
            return GoogleSTTService(location=STT_LOCATION, settings=settings)
        settings = GeminiSTTService.Settings(model=self.options.stt, languages=[self.language])
        if self.vertex is None:
            return GeminiSTTService(api_key=self.api_key, settings=settings, keepalive_timeout=keepalive_timeout)
        return _VertexGeminiSTTService(self.vertex, settings=settings, keepalive_timeout=keepalive_timeout)

    def llm(self, system_instruction: str) -> GoogleLLMService:
        if self.vertex is None:
            settings = GoogleLLMService.Settings(model=self.options.llm, system_instruction=system_instruction)
            return GoogleLLMService(api_key=self.api_key, settings=settings)
        settings = GoogleVertexLLMService.Settings(model=self.options.llm, system_instruction=system_instruction)
        return GoogleVertexLLMService(project_id=self.vertex.project, location=VERTEX_LOCATION, settings=settings)

    def tts(self, voice: str) -> GeminiTTSService | GoogleTTSService:
        kind = TTS_MODELS[self.options.tts]
        if kind == "cloud-tts":
            language_code = self.options.speech_language_code
            settings = GoogleTTSService.Settings(
                model=self.options.tts,
                voice=f"{language_code}-Chirp3-HD-{voice}",
                language=language_code,
            )
            return GoogleTTSService(settings=settings)
        settings = GeminiTTSService.Settings(model=self.options.tts, voice=voice, language=self.language)
        if self.vertex is None:
            return GeminiTTSService(api_key=self.api_key, settings=settings)
        return _VertexGeminiTTSService(self.vertex, settings=settings)


class _VertexGeminiSTTService(GeminiSTTService):
    """Vertex AI takes the expected languages as `language_codes`, and refuses the Gemini API's
    `language_hints`."""

    def __init__(self, vertex: VertexProject, **kwargs):
        # Set before the base class creates its client.
        self._vertex = vertex
        super().__init__(api_key="", **kwargs)

    def _create_client(self):
        self._client = self._vertex.client(STT_LOCATION)

    def _build_live_config(self) -> LiveConnectConfig:
        config = super()._build_live_config()
        transcription = config.input_audio_transcription
        if transcription is not None and transcription.language_hints is not None:
            fields = transcription.model_dump(exclude_none=True, exclude={"language_hints"})
            config.input_audio_transcription = AudioTranscriptionConfig(
                **fields, language_codes=transcription.language_hints.language_codes
            )
        return config


class _VertexGeminiTTSService(GeminiTTSService):
    """The Gemini API path of `GeminiTTSService` on a Vertex AI client: its other backend is Cloud
    Text-to-Speech, a separate API."""

    def __init__(self, vertex: VertexProject, **kwargs):
        # Set before the base class creates its client.
        self._vertex = vertex
        super().__init__(use_genai=True, **kwargs)

    def _create_client(self, credentials: str | None, credentials_path: str | None) -> genai.Client:
        return self._vertex.client()

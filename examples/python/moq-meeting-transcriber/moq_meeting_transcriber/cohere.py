from loguru import logger

from moq_meeting_transcriber.cpu_model import Transcribe
from moq_meeting_transcriber.stt import LANGUAGE

NAME = "cohere-transcribe-2.0-nano"
MODEL = "CohereLabs/cohere-transcribe-2.0-nano"


def load_cohere() -> Transcribe:
    # Imported here for the reason load_granite gives.
    import torch
    from transformers import AutoModelForSpeechSeq2Seq, AutoProcessor

    logger.info(f"loading {MODEL}")
    processor = AutoProcessor.from_pretrained(MODEL)
    model = AutoModelForSpeechSeq2Seq.from_pretrained(MODEL, dtype=torch.float32)
    logger.info(f"{MODEL} loaded")

    def transcribe(samples) -> str:
        # The processor splits an utterance past 35 s at quiet points; decode joins the pieces again.
        inputs = processor.apply_transcription_request(samples, language=LANGUAGE.value).to(
            model.device, dtype=model.dtype
        )
        with torch.inference_mode():
            outputs = model.generate(**inputs)
        return processor.decode(outputs, skip_special_tokens=True, audio_chunk_index=inputs["audio_chunk_index"])[0]

    return transcribe

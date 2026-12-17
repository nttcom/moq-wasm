from loguru import logger

from moq_meeting_transcriber.audio import SAMPLE_RATE
from moq_meeting_transcriber.cpu_model import Transcribe

NAME = "granite-speech-5-470m"
MODEL = "ibm-granite/granite-speech-5.0-470m-turboctc"


def load_granite() -> Transcribe:
    """Takes no language setting; its CTC head transcribes what it hears."""
    # Imported here: torch and transformers take over 10 s and about 300 MB, which a bot whose rooms
    # use only Whisper would otherwise spend on every start, before it listens.
    import torch
    from transformers import pipeline

    logger.info(f"loading {MODEL}")
    # On the CPU, the weights' own bfloat16 took about four times as long per utterance as float32.
    model = pipeline("automatic-speech-recognition", model=MODEL, device="cpu", dtype=torch.float32)
    logger.info(f"{MODEL} loaded")
    return lambda samples: model({"raw": samples, "sampling_rate": SAMPLE_RATE})["text"]

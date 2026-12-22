import importlib
import sys

from loguru import logger

from moq_meeting_transcriber.cpu_model import Transcribe

NAME = "haas-ja-ternary"
MODEL = "StudioYebisu-ship-it/Haas-ja-v1.5-Ternary-4bit"
# Pinned because the loader executes Python code from this repository.
REVISION = "fcf26b08e09086a101995644c6d29cfc28cf9563"
WEIGHTS = "output/haas-ja-ternary.safetensors"
FILES = ["haas.py", "packing.py", "fetch_data.py", WEIGHTS]


def download_haas_ternary() -> str:
    from huggingface_hub import snapshot_download

    return snapshot_download(MODEL, revision=REVISION, allow_patterns=FILES)


def load_haas_ternary() -> Transcribe:
    import torch

    logger.info(f"loading {MODEL}")
    directory = download_haas_ternary()
    # haas.py imports packing.py and fetch_data.py as top-level modules.
    sys.path.insert(0, directory)
    haas = importlib.import_module("haas")
    model = haas.Haas.load(f"{directory}/{WEIGHTS}", "cpu", haas.inference_dtype("cpu"))
    logger.info(f"{MODEL} loaded")

    def transcribe(samples) -> str:
        # haas.segments splits utterances over 30 s at quiet points.
        wave = torch.from_numpy(samples)
        return "".join(model.transcribe([segment])[0] for segment in haas.segments(wave))

    return transcribe

import importlib
import sys

from loguru import logger

from moq_meeting_transcriber.cpu_model import Transcribe

NAME = "haas-ja-ternary"
MODEL = "StudioYebisu-ship-it/Haas-ja-v1.0-Ternary"
# Pinned: the loader runs the repository's own haas.py and packing.py.
REVISION = "ca524571ffb88d048abf3fba3211e2e2d1fad9e4"
FILES = ["haas.py", "packing.py", "haas-ja-ternary.safetensors"]


def download_haas_ternary() -> str:
    from huggingface_hub import snapshot_download

    return snapshot_download(MODEL, revision=REVISION, allow_patterns=FILES)


def load_haas_ternary() -> Transcribe:
    """The model ships as a script rather than a package."""
    import torch

    logger.info(f"loading {MODEL}")
    directory = download_haas_ternary()
    # haas.py imports packing.py as a top-level module.
    sys.path.insert(0, directory)
    haas = importlib.import_module("haas")
    model = haas.Haas.load(f"{directory}/haas-ja-ternary.safetensors", "cpu", haas.inference_dtype("cpu"))
    logger.info(f"{MODEL} loaded")

    def transcribe(samples) -> str:
        # The model was trained on up to 30 s; segments splits a longer utterance at quiet points.
        wave = torch.from_numpy(samples)
        return "".join(model.transcribe([segment])[0] for segment in haas.segments(wave))

    return transcribe

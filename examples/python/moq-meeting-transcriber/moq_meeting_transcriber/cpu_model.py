import asyncio
from collections.abc import Callable
from dataclasses import dataclass, field

import numpy as np

# One utterance of 16 kHz mono samples in [-1, 1] to its text, run off the event loop.
Transcribe = Callable[[np.ndarray], str]


@dataclass
class SharedCpuModel:
    """The process's one copy of a model on the CPU, which the participants' pipelines take turns
    on. It loads when a room first picks it, so a bot whose rooms use another recognizer does not
    hold it."""

    name: str
    load: Callable[[], Transcribe]
    lock: asyncio.Lock = field(default_factory=asyncio.Lock)
    _model: asyncio.Future[Transcribe] | None = None

    async def ready(self) -> None:
        await asyncio.shield(self._loaded())

    async def recognize(self, pcm: bytes) -> str:
        transcribe = await asyncio.shield(self._loaded())
        samples = np.frombuffer(pcm, dtype=np.int16).astype(np.float32) / 32768.0
        async with self.lock:
            return await asyncio.to_thread(transcribe, samples)

    def _loaded(self) -> asyncio.Future[Transcribe]:
        if self._model is None:
            self._model = asyncio.ensure_future(asyncio.to_thread(self.load))
        return self._model

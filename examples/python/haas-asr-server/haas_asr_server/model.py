import asyncio
import concurrent.futures
from functools import partial

import haas_asr
import haas_asr.fast
import numpy as np
import torch

from haas_asr_server.server import MODES, SAMPLE_RATE


class HaasTranscriber:
    """A Haas model that runs every call on one worker thread: haas-asr measured a call from a new
    thread each time as 2-3 times slower. Concurrent requests queue behind each other."""

    def __init__(self, model: str):
        self._executor = concurrent.futures.ThreadPoolExecutor(max_workers=1, thread_name_prefix="haas-model")
        self._model = self._executor.submit(haas_asr.load_model, model).result()
        # The fast engine (compiled encoder, fused kernels) serves transcribe_longform and StreamSession while
        # this reference keeps it alive; one utterance or stream at a time needs few warmed batch shapes.
        self._fast = self._executor.submit(partial(haas_asr.fast.accelerate, self._model, batch_hint=8)).result()
        # The first call on the GPU compiles kernels, so a warm-up keeps that off the first utterance.
        silence = np.zeros(SAMPLE_RATE, dtype=np.float32)
        self._executor.submit(self._transcribe, silence, MODES[0]).result()
        warm_up = HaasStream(self._executor, self._executor.submit(haas_asr.StreamSession, self._model).result())
        self._executor.submit(warm_up.push_now, silence).result()
        self._executor.submit(warm_up.finish_now).result()

    async def transcribe(self, audio: np.ndarray, mode: str) -> str:
        return await asyncio.get_running_loop().run_in_executor(self._executor, self._transcribe, audio, mode)

    async def open_stream(self, mode: str) -> "HaasStream":
        session = await asyncio.get_running_loop().run_in_executor(
            self._executor, partial(haas_asr.StreamSession, self._model, mode=mode)
        )
        return HaasStream(self._executor, session)

    def _transcribe(self, audio: np.ndarray, mode: str) -> str:
        # One utterance can last past the 30 s the model was trained on; transcribe_longform splits it.
        with torch.inference_mode():
            return haas_asr.transcribe_longform(self._model, audio, mode=mode).strip()


class HaasStream:
    """A `StreamSession` whose steps run on the model's worker thread, between other requests' calls."""

    def __init__(self, executor: concurrent.futures.ThreadPoolExecutor, session: haas_asr.StreamSession):
        self._executor = executor
        self._session = session
        # A session has no hypotheses, so no text, before its first step.
        self._stepped = False
        self._text = ""

    async def push(self, audio: np.ndarray) -> str:
        return await asyncio.get_running_loop().run_in_executor(self._executor, self.push_now, audio)

    async def finish(self) -> str:
        return await asyncio.get_running_loop().run_in_executor(self._executor, self.finish_now)

    def push_now(self, audio: np.ndarray) -> str:
        self._session.push(audio)
        stepped = False
        while self._session.ready():
            stepped |= self._session.step()
        # Reading the text copies the hypotheses off the GPU, so it is read only when a step changed them.
        if stepped:
            self._stepped = True
            self._text = self._session.text.strip()
        return self._text

    def finish_now(self) -> str:
        self._stepped |= self._session.step(final=True)
        self._session.flush()
        return self._session.text.strip() if self._stepped else ""

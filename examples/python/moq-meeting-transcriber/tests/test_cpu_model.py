import asyncio
import threading

import numpy as np

from moq_meeting_transcriber.cpu_model import SharedCpuModel


class StubModel:
    def __init__(self):
        self.inputs: list[np.ndarray] = []

    def __call__(self, samples: np.ndarray) -> str:
        self.inputs.append(samples)
        return "こんにちは"


async def test_the_model_loads_once_when_a_room_first_asks_for_it():
    # Arrange
    loads: list[StubModel] = []

    def load() -> StubModel:
        loads.append(StubModel())
        return loads[-1]

    model = SharedCpuModel("stub", load)
    loaded_before_ready = list(loads)

    # Act
    await asyncio.gather(model.ready(), model.ready())
    text = await model.recognize(bytes(3200))

    # Assert
    assert loaded_before_ready == []
    assert len(loads) == 1
    assert text == "こんにちは"


async def test_recognize_hands_the_model_float_samples():
    # Arrange
    model = StubModel()
    recognizer = SharedCpuModel("stub", lambda: model)
    pcm = np.array([0, 16384, -32768], dtype=np.int16).tobytes()

    # Act
    await recognizer.recognize(pcm)

    # Assert
    [samples] = model.inputs
    assert samples.tolist() == [0.0, 0.5, -1.0]


async def test_ready_waits_until_the_model_has_loaded():
    # Arrange
    release = threading.Event()

    def load() -> StubModel:
        release.wait()
        return StubModel()

    model = SharedCpuModel("stub", load)
    ready = asyncio.ensure_future(model.ready())
    await asyncio.sleep(0.05)
    waiting = not ready.done()

    # Act
    release.set()
    await asyncio.wait_for(ready, 1)

    # Assert
    assert waiting

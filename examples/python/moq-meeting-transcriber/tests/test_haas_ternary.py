import sys
import types

import numpy as np

from moq_meeting_transcriber import haas_ternary


def test_download_pins_the_revision_and_files(monkeypatch):
    # Arrange
    calls = []

    def snapshot_download(*args, **kwargs):
        calls.append((args, kwargs))
        return "/models/haas"

    monkeypatch.setattr("huggingface_hub.snapshot_download", snapshot_download)

    # Act
    directory = haas_ternary.download_haas_ternary()

    # Assert
    assert directory == "/models/haas"
    assert calls == [
        ((haas_ternary.MODEL,), {"revision": haas_ternary.REVISION, "allow_patterns": haas_ternary.FILES})
    ]


def test_load_transcribes_each_segment_and_joins_the_text(monkeypatch):
    # Arrange
    seen = {}
    directory = "/models/haas"

    class FakeModel:
        def transcribe(self, waves):
            seen.setdefault("waves", []).extend(waves)
            return ["seg1"]

    class FakeHaas:
        @staticmethod
        def load(path, device, dtype):
            seen["load"] = (path, device, dtype)
            return FakeModel()

    fake = types.ModuleType("haas")
    fake.Haas = FakeHaas
    fake.inference_dtype = lambda device: f"dtype-{device}"
    fake.segments = lambda wave: [wave[:2], wave[2:]]
    monkeypatch.setitem(sys.modules, "haas", fake)
    monkeypatch.setattr(sys, "path", list(sys.path))
    monkeypatch.setattr(haas_ternary, "download_haas_ternary", lambda: directory)
    samples = np.array([0.1, 0.2, 0.3], dtype=np.float32)

    # Act
    transcribe = haas_ternary.load_haas_ternary()
    text = transcribe(samples)

    # Assert
    assert seen["load"] == (f"{directory}/{haas_ternary.WEIGHTS}", "cpu", "dtype-cpu")
    assert [len(wave) for wave in seen["waves"]] == [2, 1]
    assert text == "seg1seg1"

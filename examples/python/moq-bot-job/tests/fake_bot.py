"""A tiny bot for the serve tests: it does what `FAKE_BOT_MODE` asks."""

import json
import os
import signal
import sys
import time
from pathlib import Path

if __name__ != "__main__":
    import_marker = os.environ.get("FAKE_BOT_IMPORT_MARKER")
    if import_marker:
        with open(import_marker, "a", encoding="utf-8") as file:
            file.write("import\n")
    import_gate = os.environ.get("FAKE_BOT_IMPORT_GATE")
    if import_gate:
        while not os.path.exists(import_gate):
            time.sleep(0.01)
    fail_import = os.environ.get("FAKE_BOT_FAIL_IMPORT_ONCE")
    if fail_import and not os.path.exists(fail_import):
        Path(fail_import).write_text("failed", encoding="utf-8")
        raise RuntimeError("fake bot import failure")


def _marker(extra: dict | None = None) -> None:
    payload = {"args": sys.argv[1:], "env": os.environ.get("FAKE_BOT_VALUE")}
    import_marker = os.environ.get("FAKE_BOT_IMPORT_MARKER")
    if import_marker:
        with open(import_marker, encoding="utf-8") as file:
            payload["imports"] = len(file.read().splitlines())
    payload.update(extra or {})
    with open(os.environ["FAKE_BOT_MARKER"], "w", encoding="utf-8") as file:
        json.dump(payload, file)


def main() -> None:
    mode = os.environ.get("FAKE_BOT_MODE", "exit")
    if mode == "write":
        _marker()
        return
    if mode == "hold":

        def handle_term(signum: int, frame: object) -> None:
            _marker({"signal": signum})
            raise SystemExit(0)

        signal.signal(signal.SIGTERM, handle_term)
        print("ready", flush=True)
        while True:
            signal.pause()


if __name__ == "__main__":
    main()

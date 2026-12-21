"""A tiny bot for the serve tests: it does what `FAKE_BOT_MODE` asks."""

import json
import os
import signal
import sys


def _marker(extra: dict | None = None) -> None:
    payload = {"args": sys.argv[1:], "env": os.environ.get("FAKE_BOT_VALUE")}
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

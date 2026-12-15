import json
import logging
import subprocess
import sys
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

import moq_wasm
from moq_wasm import _log, _telemetry
from tests.failing_logging import failing_handler
from tests.relay_sessions import TRACK, connect, room, within

WAIT_SECONDS = 5


def wait_until(find):
    deadline = time.monotonic() + WAIT_SECONDS
    while time.monotonic() < deadline:
        found = find()
        if found is not None:
            return found
        time.sleep(0.05)
    raise AssertionError("nothing matched in time")


class Collected:
    def __init__(self):
        self._records: list[dict] = []
        self._lock = threading.Lock()

    def __call__(self, record: dict, token: str | None) -> None:
        with self._lock:
            self._records.append({**record, "token": token})

    def wait_for(self, matches) -> dict:
        def find() -> dict | None:
            with self._lock:
                return next((record for record in self._records if matches(record)), None)

        return wait_until(find)


LOGS = Collected()
SPANS = Collected()


class FakeObservability(ThreadingHTTPServer):
    def __init__(self):
        super().__init__(("127.0.0.1", 0), ReportHandler)
        self.reports: list[dict] = []
        self.url = f"http://127.0.0.1:{self.server_address[1]}"

    def wait_for(self, matches) -> dict:
        return wait_until(lambda: next((report for report in list(self.reports) if matches(report)), None))


class ReportHandler(BaseHTTPRequestHandler):
    def do_POST(self) -> None:
        body = self.rfile.read(int(self.headers["content-length"]))
        if self.path == "/api/client-telemetry":
            self.server.reports.append(json.loads(body))
        self.send_response(202)
        self.end_headers()

    def log_message(self, *args) -> None:
        pass


OBSERVABILITY = FakeObservability()


@pytest.fixture(scope="module", autouse=True)
def log_sink():
    threading.Thread(target=OBSERVABILITY.serve_forever, daemon=True).start()
    _telemetry.FLUSH_INTERVAL_SECONDS = 0.2
    moq_wasm.init(
        log_level="info",
        on_log=LOGS,
        on_span=SPANS,
        telemetry=moq_wasm.TelemetryOptions(url=OBSERVABILITY.url, page="pytest"),
    )


class Handler(logging.Handler):
    def __init__(self):
        super().__init__(logging.INFO)
        self.records: list[logging.LogRecord] = []

    def emit(self, record: logging.LogRecord) -> None:
        self.records.append(record)


PLAIN_BYTES = set(b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_")


def text_form(field: str) -> str:
    """A namespace field or track name in the draft-18 §1.5 form moqt logs it in."""
    return "".join(chr(byte) if byte in PLAIN_BYTES else f".{byte:02x}" for byte in field.encode())


def wait_for_logged(handler: Handler, message: str) -> logging.LogRecord:
    return wait_until(lambda: next((record for record in handler.records if message in record.getMessage()), None))


async def test_a_native_event_reaches_logging_under_its_target_with_its_fields(relay_url):
    # Arrange
    handler = Handler()
    moqt_logger = logging.getLogger("moq_wasm.native.moqt")
    moqt_logger.addHandler(handler)
    moqt_logger.setLevel(logging.INFO)
    subscriber = await connect(relay_url)
    namespace = [*room(), "nobody"]

    # Act
    with pytest.raises(moq_wasm.RequestError):
        await within(subscriber.subscribe(namespace, TRACK))
    record = LOGS.wait_for(lambda record: record["message"] == "SUBSCRIBE_ERROR received")
    logged = wait_for_logged(handler, "SUBSCRIBE_ERROR received")

    # Assert
    assert logged.levelno == logging.INFO
    assert logged.name.startswith("moq_wasm.native.moqt.")
    assert logged.moq_fields["track_name"] == TRACK
    assert record["fields"]["track_namespace"] == "-".join(map(text_form, namespace))
    moqt_logger.removeHandler(handler)
    moqt_logger.setLevel(logging.NOTSET)
    await subscriber.close()


async def test_a_request_span_reaches_on_span(relay_url):
    # Arrange
    subscriber = await connect(relay_url)

    # Act
    with pytest.raises(moq_wasm.RequestError):
        await within(subscriber.subscribe([*room(), "nobody"], TRACK))
    span = SPANS.wait_for(lambda record: record["name"] == "moqt.subscriber.subscribe")

    # Assert
    assert len(span["traceId"]) == 32
    assert span["fields"]["outcome"] == "rejected"
    await subscriber.close()


def test_report_log_refuses_an_unknown_level():
    # Act / Assert
    with pytest.raises(ValueError, match="verbose"):
        moq_wasm.report_log("verbose", "app", "message")


def test_report_log_reaches_on_log_at_the_init_level():
    # Act
    moq_wasm.report_log("debug", "app", "below the level")
    moq_wasm.report_log("warn", "app", "room joined", room="r1", attempt=2, error=ValueError("x"))

    # Assert
    record = LOGS.wait_for(lambda record: record["target"] == "app")
    assert (record["level"], record["message"]) == ("warn", "room joined")
    assert record["fields"] == {"room": "r1", "attempt": 2, "error": "x"}


async def test_the_records_of_a_session_with_a_token_go_to_telemetry_under_it(relay_url, temporary_app_token):
    # Arrange
    app_id = f"temp-{uuid.uuid4().hex}"
    token = temporary_app_token(app_id)
    session = await moq_wasm.connect(relay_url, verify_certificate=False, token=token)
    track_name = f"missing-{uuid.uuid4().hex[:8]}"

    # Act
    with pytest.raises(moq_wasm.RequestError):
        await within(session.subscribe([app_id, "nobody"], track_name))
    report = OBSERVABILITY.wait_for(
        lambda report: any(log["fields"].get("track_name") == text_form(track_name) for log in report["logs"])
    )

    # Assert
    assert (report["token"], report["service"], report["page"]) == (token, "python", "pytest")
    assert LOGS.wait_for(lambda record: record["fields"].get("track_name") == text_form(track_name))["token"] == token
    await session.close()


def log_record(target: str, message: str) -> tuple[str, str, None]:
    record = {"timeMs": 0, "level": "warn", "target": target, "message": message, "fields": {}}
    return ("log", json.dumps(record), None)


def test_stopping_the_log_sink_wakes_wait_log_records():
    # Arrange: a fresh process with the native sink installed, waiting for records
    script = """
import threading, time
from moq_wasm import _native

_native.set_log_sink("info", False)
waited = []
def wait():
    waited.append(_native.wait_log_records())
threading.Thread(target=wait, daemon=True).start()
time.sleep(0.1)
started = time.monotonic()

# Act
_native.stop_log_sink()

# Assert: the waiting call returns [] promptly, then keeps returning [] immediately
deadline = time.monotonic() + 0.3
while not waited and time.monotonic() < deadline:
    time.sleep(0.01)
assert waited == [[]], f"wait_log_records did not wake on stop: {waited}"
assert time.monotonic() - started < 0.3
assert _native.wait_log_records() == []
"""
    # Act
    finished = subprocess.run([sys.executable, "-c", script], capture_output=True, text=True)

    # Assert
    assert finished.returncode == 0, finished.stderr


def test_stopping_a_full_log_sink_returns_at_once_and_ends_the_drain():
    # Arrange: a fresh process whose native queue overflowed with nothing draining it
    script = """
import asyncio, os, threading
from moq_wasm import _native

_native.set_log_sink("trace", False)
async def fail_to_connect():
    try:
        await asyncio.wait_for(_native.connect("https://127.0.0.1:9/", verify_certificate=False), 1)
    except Exception:
        pass
async def overflow():
    await asyncio.gather(*(fail_to_connect() for _ in range(200)))
asyncio.run(overflow())
stopped = threading.Event()
def stop():
    _native.stop_log_sink()
    stopped.set()

# Act
threading.Thread(target=stop, daemon=True).start()

# Assert: stop does not wait for room in the queue; the drain delivers the queue, then returns []
assert stopped.wait(3), "stop_log_sink blocked on the full queue"
batches = [_native.wait_log_records()]
while batches[-1] and len(batches) < 1000:
    batches.append(_native.wait_log_records())
assert "log records dropped" in batches[0][0][1], batches[0][0]
assert batches[-1] == [], "the drain never ended"
# Skips the interpreter's finalization, which crashes when a tokio thread still reports a cancelled connect
os._exit(0)
"""
    # Act
    finished = subprocess.run([sys.executable, "-c", script], capture_output=True, text=True, timeout=120)

    # Assert
    assert finished.returncode == 0, finished.stderr


def test_a_failing_logging_handler_does_not_stop_the_records_that_follow():
    # Arrange: a handler that raises for every native record
    collected = Collected()
    sink = _log._Sink("info", [collected], [])

    # Act
    with failing_handler("moq_wasm.native.failing"):
        sink.deliver([log_record("failing", "first"), log_record("failing", "second")])

    # Assert: each record still reaches the callbacks
    assert collected.wait_for(lambda record: record["message"] == "second")
    assert collected.wait_for(lambda record: record["message"] == "first")


def test_a_failing_callback_whose_diagnosis_fails_too_does_not_stop_the_records_that_follow():
    # Arrange: the callback raises, and so does the handler that would report it
    def failing_callback(record: dict, token: str | None) -> None:
        raise RuntimeError("callback failed")

    collected = Collected()
    sink = _log._Sink("info", [failing_callback, collected], [])

    # Act
    with failing_handler("moq_wasm"):
        sink.deliver([log_record("callback", "first"), log_record("callback", "second")])

    # Assert: each record still reaches the callback after the failing one
    assert collected.wait_for(lambda record: record["message"] == "first")
    assert collected.wait_for(lambda record: record["message"] == "second")

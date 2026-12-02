import hashlib
import json
import logging
import threading
import traceback
import urllib.error
import urllib.request
import uuid
from collections.abc import Callable
from dataclasses import dataclass
from typing import Any

logger = logging.getLogger("moq_wasm")

Fields = dict[str, Any]
MAX_RECORDS = 100
FLUSH_INTERVAL_SECONDS = 10.0
REQUEST_TIMEOUT_SECONDS = 5.0
EXIT_REQUEST_TIMEOUT_SECONDS = 2.0
SERVICE = "python"
MAX_REJECTED_TOKENS = 64
MAX_QUEUED_TOKENS = 64


@dataclass(frozen=True)
class TelemetryOptions:
    """Where `moq_wasm.init` sends the native module's logs and spans, as the browser SDK's
    `telemetry` option does."""

    url: str | Callable[[], str]
    """The observability server's origin (`https://observability.example`); reports go to its
    `/api/client-telemetry`. A callable is called at each send."""
    page: str
    """Names the app in each report, at most 128 characters."""
    redact: Callable[[Fields], Fields] | None = None
    """Returns the fields a log or span is sent with, to mask or drop a value such as a
    `track_namespace` that holds a user id. Messages and span names are sent as they are, and a
    value JSON cannot hold, such as a NaN, as its `str`."""


def send_report(url: str, body: bytes, timeout: float) -> int | None:
    headers = {"content-type": "application/json"}
    request = urllib.request.Request(url, data=body, method="POST", headers=headers)
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            return response.status
    except urllib.error.HTTPError as error:
        return error.code
    except OSError:
        return None


class ClientTelemetry:
    def __init__(
        self,
        options: TelemetryOptions,
        send: Callable[[str, bytes, float], int | None] = send_report,
    ):
        self.client_id = str(uuid.uuid4())
        self._options = options
        self._send = send
        self._batches: dict[str | None, tuple[list, list]] = {}
        self._dropped = 0
        self._rejected_token_digests: dict[bytes, None] = {}
        self._lock = threading.Lock()

    def log(self, record: dict, token: str | None) -> None:
        self._keep(0, record, token)

    def span(self, record: dict, token: str | None) -> None:
        self._keep(1, record, token)

    def flush(self, timeout: float = REQUEST_TIMEOUT_SECONDS) -> None:
        with self._lock:
            batches, self._batches = self._batches, {}
            dropped, self._dropped = self._dropped, 0
        if dropped:
            logger.warning("telemetry dropped %d records queued past %d tokens", dropped, MAX_QUEUED_TOKENS)
        if not batches:
            return
        try:
            url = self._options.url if isinstance(self._options.url, str) else self._options.url()
        except Exception:
            logger.exception("telemetry url failed; %d reports dropped", len(batches))
            return
        endpoint = f"{url.rstrip('/')}/api/client-telemetry"
        for batch_token, (logs, spans) in batches.items():
            try:
                self._send_batch(endpoint, batch_token, logs, spans, timeout)
            except Exception:
                logger.exception("telemetry report dropped")

    def _send_batch(self, endpoint: str, batch_token: str | None, logs: list, spans: list, timeout: float) -> None:
        token = None if batch_token is None or _digest(batch_token) in self._rejected_token_digests else batch_token
        report = {
            "service": SERVICE,
            "token": token,
            "clientId": self.client_id,
            "page": self._options.page,
            "logs": logs,
            "spans": spans,
        }
        status = self._send(endpoint, json.dumps(report, default=str, allow_nan=False).encode(), timeout)
        if status == 401 and token is not None:
            self._rejected_token_digests[_digest(token)] = None
            if len(self._rejected_token_digests) > MAX_REJECTED_TOKENS:
                del self._rejected_token_digests[next(iter(self._rejected_token_digests))]

    def run(self, stopped: threading.Event) -> None:
        while True:
            stopping = stopped.wait(FLUSH_INTERVAL_SECONDS)
            try:
                self.flush(EXIT_REQUEST_TIMEOUT_SECONDS if stopping else REQUEST_TIMEOUT_SECONDS)
            except Exception:
                traceback.print_exc()
            if stopping:
                return

    def _keep(self, kind: int, record: dict, token: str | None) -> None:
        fields = record["fields"]
        if self._options.redact is not None:
            fields = self._options.redact(fields)
        record = {**record, "fields": {key: json_field(value) for key, value in fields.items()}}
        with self._lock:
            if token not in self._batches and len(self._batches) >= MAX_QUEUED_TOKENS:
                logs, spans = self._batches.pop(next(iter(self._batches)))
                self._dropped += len(logs) + len(spans)
            records = self._batches.setdefault(token, ([], []))[kind]
            records.append(record)
            if len(records) > MAX_RECORDS:
                del records[0]


def json_field(value: Any) -> Any:
    try:
        return json.loads(json.dumps(value, default=str, allow_nan=False))
    except (TypeError, ValueError, RecursionError):
        return str(value)


def _digest(token: str) -> bytes:
    return hashlib.sha256(token.encode()).digest()

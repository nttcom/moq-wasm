import asyncio
import json
import os
import re
import socket
import subprocess
import time
import uuid
from contextlib import contextmanager, suppress
from dataclasses import dataclass
from pathlib import Path

import pytest

from moq_wasm import _native, _token
from moq_wasm.media import _remote_broadcast

from tests.virtual_time import VirtualTimeLoop

REPO_ROOT = Path(__file__).resolve().parents[3]
TARGET = REPO_ROOT / "target" / "debug"
APPS_FILE = "services/vts/apps.example.json"
RELAY_APP_ID = "11111111-2222-3333-4444-555555555555"
TEMPORARY_APP_SECRET = "python-binding-temporary-app-secret"
READY_TIMEOUT_SECONDS = 120
CLOSE_TIMEOUT_SECONDS = 5


RELAY_SOCKETS = ((socket.SOCK_DGRAM, 0), (socket.SOCK_STREAM, 0), (socket.SOCK_DGRAM, 1))


def free_port(kind: int) -> int:
    with socket.socket(socket.AF_INET, kind) as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def free_relay_port() -> int:
    while True:
        port = free_port(socket.SOCK_DGRAM)
        try:
            for kind, offset in RELAY_SOCKETS:
                with socket.socket(socket.AF_INET6, kind) as probe:
                    probe.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0)
                    probe.bind(("::", port + offset))
            return port
        except OSError:
            continue


def wait_until(ready, what: str) -> None:
    deadline = time.monotonic() + READY_TIMEOUT_SECONDS
    while time.monotonic() < deadline:
        if ready():
            return
        time.sleep(0.2)
    raise TimeoutError(f"{what} did not become ready")


def logged(log: Path, text: str) -> bool:
    return text in log.read_text(errors="replace")


def stop(process: subprocess.Popen) -> None:
    process.terminate()
    process.wait(timeout=30)


def signed_token(app_id: str, secret: str, ttl: str = "1h") -> str:
    return subprocess.run(
        [TARGET / "auth-token", "--app-id", app_id, "--publish", "", "--subscribe", "", "--ttl", ttl],
        cwd=REPO_ROOT,
        env={**os.environ, "AUTH_TOKEN_SECRET": secret},
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()


def pytest_sessionstart(session):
    """Builds the relay, VTS and auth-token in the xdist controller before any worker starts: a worker
    rebuilding a binary kills the copies other workers run."""
    if hasattr(session.config, "workerinput"):
        return
    subprocess.run(["cargo", "build", "-q", "-p", "relay", "-p", "vts"], cwd=REPO_ROOT, check=True)
    subprocess.run(["cargo", "build", "-q", "-p", "auth-token", "--features", "cli"], cwd=REPO_ROOT, check=True)


def pytest_asyncio_loop_factories(config, item):
    if "virtual_clock" in item.fixturenames:
        return {"virtual_time": VirtualTimeLoop}
    return {"default": asyncio.new_event_loop}


@pytest.fixture
async def virtual_clock(monkeypatch) -> VirtualTimeLoop:
    loop = asyncio.get_running_loop()
    assert isinstance(loop, VirtualTimeLoop)
    monkeypatch.setattr(_token, "unix_time", loop.unix_time)
    return loop


@pytest.fixture
def no_resubscribe_delay(monkeypatch):
    monkeypatch.setattr(_remote_broadcast, "RESUBSCRIBE_DELAY_SECONDS", 0.0)


@pytest.fixture
def temporary_app_token(relay_auth):
    return lambda app_id, ttl="1h": signed_token(app_id, TEMPORARY_APP_SECRET, ttl)


@dataclass
class RelayAuth:
    env: dict[str, str]
    logs: Path


@dataclass
class Relay:
    url: str
    port: int
    process: subprocess.Popen


@pytest.fixture(scope="session")
def relay_auth(tmp_path_factory):
    logs = tmp_path_factory.mktemp("relay")
    while (vts := launch_vts(logs, vts_port := free_port(socket.SOCK_STREAM))) is None:
        pass
    try:
        apps = json.loads((REPO_ROOT / APPS_FILE).read_text())
        relay_secret = next(app["secret"] for app in apps if app["appId"] == RELAY_APP_ID)
        token = signed_token(RELAY_APP_ID, relay_secret)
        yield RelayAuth(
            env={"AUTH_VTS_URL": f"http://127.0.0.1:{vts_port}/verify", "AUTH_RELAY_TOKEN": token},
            logs=logs,
        )
    finally:
        stop(vts)


def launch_server(command: list, env: dict[str, str], log: Path, ready: str) -> subprocess.Popen | None:
    """Starts a server and waits until it logs `ready`; None when another process took its port
    between the probe and the bind, so the caller picks another."""
    process = subprocess.Popen(command, cwd=REPO_ROOT, env=env, stdout=open(log, "w"), stderr=subprocess.STDOUT)

    def started() -> bool:
        if process.poll() is not None:
            if logged(log, "Address already in use"):
                return True
            raise RuntimeError(f"{log.stem} exited with code {process.returncode}; see {log}")
        return logged(log, ready)

    try:
        wait_until(started, log.stem)
    except BaseException:
        stop(process)
        raise
    return None if process.returncode is not None else process


def launch_vts(logs: Path, port: int) -> subprocess.Popen | None:
    env = {
        **os.environ,
        "VTS_PORT": str(port),
        "VTS_APPS_FILE": APPS_FILE,
        "VTS_TEMPORARY_APP_SECRET": TEMPORARY_APP_SECRET,
    }
    return launch_server([TARGET / "vts"], env, logs / f"vts-{port}.log", "vts listening")


def launch_relay(auth: RelayAuth, relay_id: str, env: dict[str, str] | None, port: int) -> subprocess.Popen | None:
    log = auth.logs / f"{relay_id}-{port}-{time.monotonic_ns()}.log"
    env = {
        **os.environ,
        **auth.env,
        "RELAY_ID": relay_id,
        "RELAY_PORT": str(port),
        "RELAY_ADVERTISE_HOST": "127.0.0.1",
        "RELAY_INNER_CA_FILE": str(REPO_ROOT / "services" / "relay" / "keys" / "cert.pem"),
        "RELAY_PUBLIC_HOST": f"127.0.0.1:{port}",
        "OTEL_SDK_DISABLED": "true",
        **(env or {}),
    }
    return launch_server([TARGET / "relay"], env, log, "Relay server started")


@contextmanager
def started_relay(auth: RelayAuth, relay_id: str, env: dict[str, str] | None = None, port: int | None = None):
    while (process := launch_relay(auth, relay_id, env, chosen := port or free_relay_port())) is None:
        if port:
            raise RuntimeError(f"{relay_id} cannot bind port {port}: another process holds it")
    try:
        yield Relay(f"moqt://127.0.0.1:{chosen}", chosen, process)
    finally:
        stop(process)


@pytest.fixture
async def closes_sessions(monkeypatch):
    opened = []
    connect = _native.connect

    async def connect_and_keep(*args, **kwargs):
        session = await connect(*args, **kwargs)
        opened.append(session)
        return session

    monkeypatch.setattr(_native, "connect", connect_and_keep)
    yield
    for session in opened:
        with suppress(Exception):
            await asyncio.wait_for(session.close(), CLOSE_TIMEOUT_SECONDS)


def running(relay: Relay) -> str:
    if relay.process.poll() is not None:
        pytest.fail(f"the shared relay at {relay.url} exited with code {relay.process.returncode} mid-session")
    return relay.url


@pytest.fixture(scope="session")
def shared_relay(relay_auth) -> Relay:
    with started_relay(relay_auth, "relay") as relay:
        yield relay


@pytest.fixture
def relay_url(shared_relay, closes_sessions) -> str:
    return running(shared_relay)


def redis_image() -> str:
    compose = (REPO_ROOT / "docker-compose.yml").read_text()
    return re.search(r"^ {2}redis:\n {4}image: (\S+)$", compose, re.MULTILINE).group(1)


@contextmanager
def started_redis(logs: Path):
    name = f"python-binding-redis-{uuid.uuid4().hex[:8]}"
    log = logs / "redis.log"
    process = subprocess.Popen(
        ["docker", "run", "--rm", "--name", name, "-p", "127.0.0.1::6379", redis_image()],
        stdout=open(log, "w"),
        stderr=subprocess.STDOUT,
    )
    try:
        wait_until(lambda: logged(log, "Ready to accept connections"), "redis")
        address = subprocess.run(
            ["docker", "port", name, "6379/tcp"], check=True, capture_output=True, text=True
        ).stdout.strip()
        yield f"redis://{address}"
    finally:
        subprocess.run(["docker", "rm", "-f", name], capture_output=True)
        process.wait(timeout=30)


@pytest.fixture
def relays_sharing_redis(relay_auth, closes_sessions):
    with started_redis(relay_auth.logs) as redis_url:
        env = {"REDIS_URL": redis_url}
        with started_relay(relay_auth, "relay-b", env) as relay_b:
            with started_relay(relay_auth, "relay-a", env) as relay_a:
                yield relay_a, relay_b


@pytest.fixture(scope="session")
def shared_draft18_relay(relay_auth) -> Relay:
    with started_relay(relay_auth, "relay-draft18", {"RELAY_MOQT_VERSIONS": "draft-18"}) as relay:
        yield relay


@pytest.fixture(scope="session")
def shared_draft23_relay(relay_auth) -> Relay:
    with started_relay(relay_auth, "relay-draft23", {"RELAY_MOQT_VERSIONS": "draft-23,draft-18"}) as relay:
        yield relay


@pytest.fixture
def draft23_relay_url(shared_draft23_relay, closes_sessions) -> str:
    return running(shared_draft23_relay)


@pytest.fixture
def draft18_relay_url(shared_draft18_relay, closes_sessions) -> str:
    return running(shared_draft18_relay)

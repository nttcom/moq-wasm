import asyncio
import json
import os
import signal
import socket
import sys
from pathlib import Path

import aiohttp
import pytest

from moq_bot_job.serve import BAD_REQUEST, CONFLICT, KEEPALIVE_SECONDS_ENV

PROJECT_ROOT = Path(__file__).resolve().parents[1]
SECRET = "super-secret-binding-key"


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


class ServerProcess:
    def __init__(self, process: asyncio.subprocess.Process, session: aiohttp.ClientSession, url: str):
        self.process = process
        self.session = session
        self.url = url

    def run(self, body: dict):
        return self.session.post(f"{self.url}/run", json=body)


async def wait_ready(session: aiohttp.ClientSession, url: str, process: asyncio.subprocess.Process) -> None:
    while process.returncode is None:
        try:
            async with session.get(f"{url}/") as response:
                if response.status == 200:
                    return
        except aiohttp.ClientError:
            pass
        await asyncio.sleep(0.01)
    raise RuntimeError(f"server exited with {process.returncode}")


@pytest.fixture
async def server():
    port = free_port()
    env = {
        **os.environ,
        "PORT": str(port),
        KEEPALIVE_SECONDS_ENV: "0.05",
    }
    process = await asyncio.create_subprocess_exec(
        sys.executable,
        "-m",
        "moq_bot_job.serve",
        "tests.fake_bot",
        cwd=PROJECT_ROOT,
        env=env,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.DEVNULL,
    )
    session = aiohttp.ClientSession()
    url = f"http://127.0.0.1:{port}"
    try:
        await asyncio.wait_for(wait_ready(session, url, process), 5)
        yield ServerProcess(process, session, url)
    finally:
        await session.close()
        if process.returncode is None:
            process.terminate()
        await asyncio.wait_for(process.wait(), 5)


async def test_a_bot_runs_for_one_request_and_exits_cleanly(server, tmp_path):
    # Arrange
    marker = tmp_path / "marker.json"
    body = {
        "args": ["--room", "app/room"],
        "env": {
            "FAKE_BOT_MODE": "write",
            "FAKE_BOT_MARKER": str(marker),
            "FAKE_BOT_VALUE": "value",
        },
    }

    # Act
    async with server.run(body) as response:
        status = response.status
        content_type = response.headers.get("Content-Type", "")
        lines = [
            await asyncio.wait_for(response.content.readline(), 5),
            await asyncio.wait_for(response.content.readline(), 5),
        ]
        rest = await asyncio.wait_for(response.read(), 5)

    # Assert
    assert status == 200
    assert content_type.startswith("text/plain")
    assert lines == [b"started\n", b"exited 0\n"]
    assert rest == b""
    assert json.loads(marker.read_text()) == {"args": ["--room", "app/room"], "env": "value"}


async def test_a_second_run_is_refused_while_a_bot_is_alive(server, tmp_path):
    # Arrange
    body = {
        "args": [],
        "env": {"FAKE_BOT_MODE": "hold", "FAKE_BOT_MARKER": str(tmp_path / "marker.json")},
    }

    # Act
    async with server.run(body) as first:
        assert first.status == 200
        assert await asyncio.wait_for(first.content.readline(), 5) == b"started\n"
        assert await asyncio.wait_for(server.process.stdout.readline(), 5) == b"ready\n"
        async with server.run(body) as second:
            status = second.status
            text = await asyncio.wait_for(second.text(), 5)

    # Assert
    assert status == 409
    assert text == CONFLICT


@pytest.mark.parametrize(
    "raw_body",
    [
        json.dumps([SECRET]),
        json.dumps({"args": SECRET, "env": {"BOT_DISPATCHER_BOT_BINDING_KEY": SECRET}}),
        json.dumps({"args": [SECRET, 1], "env": {"BOT_DISPATCHER_BOT_BINDING_KEY": SECRET}}),
        json.dumps({"args": [], "env": SECRET}),
        json.dumps({"args": [], "env": {"BOT_DISPATCHER_BOT_BINDING_KEY": [SECRET]}}),
        json.dumps({"args": [SECRET]}),
        "{" + SECRET,
    ],
)
async def test_a_malformed_body_is_refused_without_echoing_the_env(server, raw_body):
    # Act
    async with server.session.post(f"{server.url}/run", data=raw_body) as response:
        status = response.status
        text = await response.text()

    # Assert
    assert status == 400
    assert text == BAD_REQUEST
    assert SECRET not in text


async def test_the_response_sends_a_keepalive_line_while_the_bot_runs(server, tmp_path):
    # Arrange
    body = {
        "args": [],
        "env": {"FAKE_BOT_MODE": "hold", "FAKE_BOT_MARKER": str(tmp_path / "marker.json")},
    }

    # Act
    async with server.run(body) as response:
        started = await asyncio.wait_for(response.content.readline(), 5)
        keepalive = await asyncio.wait_for(response.content.readline(), 5)
        ready = await asyncio.wait_for(server.process.stdout.readline(), 5)

    # Assert
    assert started == b"started\n"
    assert keepalive == b"\n"
    assert ready == b"ready\n"


async def test_another_bot_can_start_after_the_first_exits(server, tmp_path):
    # Arrange
    marker = tmp_path / "marker.json"
    body = {
        "args": [],
        "env": {
            "FAKE_BOT_MODE": "write",
            "FAKE_BOT_MARKER": str(marker),
            "FAKE_BOT_VALUE": "value",
        },
    }
    async with server.run(body) as first:
        assert first.status == 200
        assert await asyncio.wait_for(first.content.readline(), 5) == b"started\n"
        assert await asyncio.wait_for(first.content.readline(), 5) == b"exited 0\n"

    # Act
    async with server.run(body) as second:
        status = second.status
        started = await asyncio.wait_for(second.content.readline(), 5)
        exited = await asyncio.wait_for(second.content.readline(), 5)

    # Assert
    assert status == 200
    assert started == b"started\n"
    assert exited == b"exited 0\n"


async def test_sigterm_is_forwarded_to_the_bot_and_the_server_exits(server, tmp_path):
    # Arrange
    marker = tmp_path / "marker.json"
    body = {
        "args": ["--flag"],
        "env": {
            "FAKE_BOT_MODE": "hold",
            "FAKE_BOT_MARKER": str(marker),
            "FAKE_BOT_VALUE": "value",
        },
    }

    async with server.run(body) as response:
        assert response.status == 200
        assert await asyncio.wait_for(response.content.readline(), 5) == b"started\n"
        assert await asyncio.wait_for(server.process.stdout.readline(), 5) == b"ready\n"

        # Act
        server.process.terminate()
        returncode = await asyncio.wait_for(server.process.wait(), 5)

    # Assert
    assert returncode == 0
    assert json.loads(marker.read_text()) == {
        "args": ["--flag"],
        "env": "value",
        "signal": signal.SIGTERM,
    }

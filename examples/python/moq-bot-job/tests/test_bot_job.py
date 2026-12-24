import argparse
import asyncio

import aiohttp
import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer

from moq_bot_job import bot_job
from moq_bot_job.bot_job import BotDispatcher, BotJob, add_bot_job_arguments, bot_job_from_arguments, run_bot_job
from moq_bot_job.identity_token import IdentityToken


class FakeBotDispatcher:
    """The bot service's bot routes: answers token calls with `token` and heartbeats with `stop`, and
    keeps each call's path, `Authorization`, binding key header and body."""

    def __init__(self, token: str | None = "jwt", stop: bool = False, bad_heartbeat: web.Response | None = None):
        self.token = token
        self.token_status = 200
        self.stop = stop
        self.bad_heartbeat = bad_heartbeat
        self.after_bad_heartbeat = asyncio.Event()
        self.calls: list[tuple[str, str, str | None, dict | None]] = []

    async def handle(self, request: web.Request) -> web.Response:
        body = await request.json() if request.can_read_body else None
        self.calls.append(
            (
                request.path,
                request.headers.get("Authorization", ""),
                request.headers.get("X-Bot-Binding-Key"),
                body,
            )
        )
        if request.path.endswith("/token"):
            return web.json_response({"token": self.token}, status=self.token_status)
        if self.bad_heartbeat is not None:
            response = self.bad_heartbeat
            self.bad_heartbeat = None
            return response
        self.after_bad_heartbeat.set()
        return web.json_response({"stop": self.stop})

    def heartbeats(self) -> list[tuple[str, str | None]]:
        return [(body["state"], body["error"]) for path, _, _, body in self.calls if path.endswith("/heartbeat")]


async def fake_identity_token(value: str) -> IdentityToken:
    async def fetch() -> str:
        return value

    return IdentityToken(fetch)


@pytest.fixture
async def open_dispatcher(monkeypatch):
    monkeypatch.setattr(bot_job, "HEARTBEAT_SECONDS", 0.01)
    sessions = []

    async def open(
        service: FakeBotDispatcher,
        key: str | None = "key",
        binding_key: str | None = None,
        identity: IdentityToken | None = None,
    ) -> tuple[BotJob, BotDispatcher, aiohttp.ClientSession]:
        app = web.Application()
        app.router.add_post("/bots/{type}/{id}/{call}", service.handle)
        server = TestServer(app)
        await server.start_server()
        http = aiohttp.ClientSession()
        sessions.append((server, http))
        job = BotJob("transcriber", "b1", str(server.make_url("")).rstrip("/"), ["app", "room"], 30.0, {})
        return job, BotDispatcher(http, job, key, binding_key, identity), http

    yield open
    for server, http in sessions:
        await http.close()
        await server.close()


def test_the_arguments_name_the_room_and_the_options():
    # Arrange
    parser = argparse.ArgumentParser()
    add_bot_job_arguments(parser)

    # Act
    job = bot_job_from_arguments(
        parser.parse_args(
            [
                "--bot-type", "transcriber",
                "--bot-id", "b1",
                "--bot-dispatcher-url", "http://bot-dispatcher.example/",
                "--namespace-prefix", "app/team a",
                "--grace-seconds", "30",
                "--max-seconds", "3600",
                "--options", '{"asr": "whisper"}',
            ]
        )
    )

    # Assert
    assert job == BotJob("transcriber", "b1", "http://bot-dispatcher.example", ["app", "team a"], 30.0, {"asr": "whisper"})


async def test_a_bot_reconnects_with_its_current_token_while_the_service_fails(open_dispatcher):
    # Arrange
    service = FakeBotDispatcher()
    _, dispatcher, _ = await open_dispatcher(service)

    # Act
    renewed = await dispatcher.token_to_reconnect("current")
    service.token_status = 503
    kept = await dispatcher.token_to_reconnect("current")
    service.token_status = 410
    with pytest.raises(bot_job.BotEnded):
        await dispatcher.token_to_reconnect("current")

    # Assert
    assert (renewed, kept) == ("jwt", "current")


async def test_a_bot_presents_its_key_for_its_token(open_dispatcher):
    # Arrange
    service = FakeBotDispatcher()
    _, dispatcher, _ = await open_dispatcher(service)

    # Act
    token = await dispatcher.token()

    # Assert
    assert token == "jwt"
    assert service.calls == [("/bots/transcriber/b1/token", "Bearer key", None, None)]


async def test_a_bot_sends_its_binding_key_header_alongside_the_bearer(open_dispatcher):
    # Arrange
    service = FakeBotDispatcher()
    identity = await fake_identity_token("google-id-token")
    _, dispatcher, _ = await open_dispatcher(service, key=None, binding_key="binding-key", identity=identity)

    # Act
    await dispatcher.token()
    await dispatcher.heartbeat(bot_job.BotState.RUNNING)

    # Assert
    assert service.calls == [
        ("/bots/transcriber/b1/token", "Bearer google-id-token", "binding-key", None),
        (
            "/bots/transcriber/b1/heartbeat",
            "Bearer google-id-token",
            "binding-key",
            {"state": "running", "error": None},
        ),
    ]


async def test_from_env_sends_the_binding_key_with_the_metadata_id_token(open_dispatcher, monkeypatch):
    # Arrange
    service = FakeBotDispatcher()
    job, _, http = await open_dispatcher(service)
    monkeypatch.setenv("BOT_DISPATCHER_BOT_BINDING_KEY", "binding-key")
    monkeypatch.delenv("BOT_DISPATCHER_BOT_KEY", raising=False)
    identity = await fake_identity_token("google-id-token")
    monkeypatch.setattr(bot_job, "metadata_identity_token", lambda _http, _url: identity)
    dispatcher = BotDispatcher.from_env(http, job)

    # Act
    await dispatcher.token()

    # Assert
    assert service.calls == [("/bots/transcriber/b1/token", "Bearer google-id-token", "binding-key", None)]


async def test_from_env_keeps_the_bot_key_as_the_only_bearer(open_dispatcher, monkeypatch):
    # Arrange
    service = FakeBotDispatcher()
    job, _, http = await open_dispatcher(service)
    monkeypatch.setenv("BOT_DISPATCHER_BOT_KEY", "key")
    monkeypatch.delenv("BOT_DISPATCHER_BOT_BINDING_KEY", raising=False)
    monkeypatch.setattr(
        bot_job,
        "metadata_identity_token",
        lambda _http, _url: pytest.fail("a bot key must not fetch an ID token"),
    )
    dispatcher = BotDispatcher.from_env(http, job)

    # Act
    await dispatcher.token()

    # Assert
    assert service.calls == [("/bots/transcriber/b1/token", "Bearer key", None, None)]


async def test_a_room_that_empties_reports_the_bot_finished(open_dispatcher):
    # Arrange
    service = FakeBotDispatcher()
    job, dispatcher, _ = await open_dispatcher(service)

    async def run_room(job: BotJob, dispatcher: BotDispatcher) -> None:
        await asyncio.sleep(0.05)

    # Act
    await run_bot_job(job, dispatcher, run_room)

    # Assert: running while it is in the room, then finished
    assert service.heartbeats()[0] == ("running", None)
    assert service.heartbeats()[-1] == ("finished", None)


async def test_a_bot_asked_to_stop_leaves_its_room_and_reports_finished(open_dispatcher):
    # Arrange
    service = FakeBotDispatcher(stop=True)
    job, dispatcher, _ = await open_dispatcher(service)
    left = asyncio.Event()

    async def run_room(job: BotJob, dispatcher: BotDispatcher) -> None:
        try:
            await asyncio.Event().wait()
        finally:
            left.set()

    # Act
    await asyncio.wait_for(run_bot_job(job, dispatcher, run_room), 2)

    # Assert
    assert left.is_set()
    assert service.heartbeats()[-1] == ("finished", None)


async def test_a_bot_refused_a_token_reports_finished(open_dispatcher):
    # Arrange
    service = FakeBotDispatcher()
    job, dispatcher, _ = await open_dispatcher(service)

    async def run_room(job: BotJob, dispatcher: BotDispatcher) -> None:
        raise bot_job.BotEnded("ended")

    # Act
    await run_bot_job(job, dispatcher, run_room)

    # Assert
    assert service.heartbeats()[-1] == ("finished", None)


async def test_a_heartbeat_answered_by_an_error_page_does_not_end_the_bot(open_dispatcher):
    # Arrange
    service = FakeBotDispatcher(
        bad_heartbeat=web.Response(status=502, text="<html>bad gateway</html>", content_type="text/html")
    )
    job, dispatcher, _ = await open_dispatcher(service)

    async def run_room(job: BotJob, dispatcher: BotDispatcher) -> None:
        await asyncio.wait_for(service.after_bad_heartbeat.wait(), 2)

    # Act
    await asyncio.wait_for(run_bot_job(job, dispatcher, run_room), 2)

    # Assert: the error page is ignored, and the bot finishes with the room
    assert service.heartbeats()[-1] == ("finished", None)


async def test_a_room_that_fails_reports_the_bot_failed(open_dispatcher):
    # Arrange
    service = FakeBotDispatcher()
    job, dispatcher, _ = await open_dispatcher(service)

    async def run_room(job: BotJob, dispatcher: BotDispatcher) -> None:
        raise ValueError("unknown asr")

    # Act / Assert
    with pytest.raises(ValueError, match="unknown asr"):
        await run_bot_job(job, dispatcher, run_room)
    assert service.heartbeats()[-1] == ("failed", "ValueError('unknown asr')")

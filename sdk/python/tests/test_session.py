import asyncio
import base64
import gc
import hashlib
import os
import signal
import socket
import ssl
import subprocess
import sys
import tomllib
import uuid
from contextlib import asynccontextmanager
from urllib.parse import urlsplit

import pytest

import moq_wasm
from moq_wasm import _native
from moq_wasm.media import create_broadcast
from tests.cancellation import CancellableTask
from tests.conftest import REPO_ROOT, logged, started_relay, wait_until
from tests.relay_sessions import TIMEOUT_SECONDS, TRACK, connect, publisher_with_track, room, within

CONNECT_DEADLINE_SECONDS = 30.0

PUBLISH_DONE_GRACE_SECONDS = 10
DRAIN_SECONDS = 30
RECONNECT_SECONDS = 60


async def test_the_relay_logs_the_sdk_and_its_released_version(relay_url, relay_auth):
    # Arrange
    manifest = tomllib.loads((REPO_ROOT / "sdk" / "python" / "pyproject.toml").read_text())
    implementation = f"moq-wasm-python/{manifest['project']['version']}"

    # Act
    await connect(relay_url)

    # Assert
    wait_until(
        lambda: any(logged(log, implementation) for log in relay_auth.logs.glob("relay-*.log")),
        f"a relay log with {implementation}",
    )


async def test_a_published_namespace_and_its_withdrawal_reach_the_prefix_subscriber(relay_url):
    # Arrange
    prefix = room()
    watcher = await connect(relay_url)
    events = await within(watcher.watch_namespaces(prefix))
    publisher = await connect(relay_url)

    # Act
    await publisher.announce([*prefix, "alice"])
    published = await within(events.__anext__())
    await publisher.close()
    withdrawn = await within(events.__anext__())

    # Assert
    assert (published.namespace, published.active) == ([*prefix, "alice"], True)
    assert (withdrawn.namespace, withdrawn.active) == ([*prefix, "alice"], False)
    await watcher.close()


async def test_a_closed_watch_lets_the_session_watch_its_prefix_again(relay_url):
    # Arrange
    prefix = room()
    watcher = await connect(relay_url)
    first = await within(watcher.watch_namespaces(prefix))
    publisher = await connect(relay_url)

    # Act
    await within(first.close())
    second = await within(watcher.watch_namespaces(prefix))
    await publisher.announce([*prefix, "alice"])

    # Assert: the closed watch ends, and the new one reports alice
    assert [event async for event in first] == []
    assert (await within(anext(second))).namespace == [*prefix, "alice"]
    await publisher.close()
    await watcher.close()


async def test_a_namespace_watch_collected_without_close_unsubscribes(relay_url):
    # Arrange: the native watch is live and its session stays open
    prefix = room()
    watcher = await _native.connect(relay_url, verify_certificate=False)
    watch = await within(watcher.watch_namespaces(prefix))

    # The tokio thread that delivered the watch drops its reference a moment after the await returns,
    # and PyO3 applies that drop at the next native call, which aiter makes
    unshared = object()
    while sys.getrefcount(watch) > sys.getrefcount(unshared):
        aiter(watch)
        await asyncio.sleep(0.001)

    # Act: the watch is collected without close()
    del watch
    gc.collect()

    # Assert: the relay got the UNSUBSCRIBE_NAMESPACE, so it accepts the same prefix again
    again = await within(watcher.watch_namespaces(prefix))
    await within(again.close())
    await watcher.close()


def test_a_call_that_ends_after_the_interpreter_finalized_leaves_the_exit_clean():
    # Arrange: C exit handlers run after the interpreter finalized, the last registered first: closing
    # stdout signals the finalization, and the sleep keeps the process alive until the call ends
    script = """
import asyncio, ctypes, sys
from moq_wasm import _native

libc = ctypes.CDLL(None)
for function, argument in ((libc.sleep, 3), (libc.close, 1)):
    assert libc.__cxa_atexit(ctypes.cast(function, ctypes.c_void_p), ctypes.c_void_p(argument), None) == 0

async def start_connecting():
    _native.connect(sys.argv[1], verify_certificate=False)
    await asyncio.to_thread(sys.stdin.readline)

loop = asyncio.new_event_loop()
loop.run_until_complete(start_connecting())
loop.close()
"""
    with socket.create_server(("127.0.0.1", 0)) as server:
        server.settimeout(60)
        with subprocess.Popen(
            [sys.executable, "-c", script, f"wss://127.0.0.1:{server.getsockname()[1]}/"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        ) as process:
            assert process.stdin and process.stdout and process.stderr
            connection, _ = server.accept()
            process.stdin.write("\n")
            process.stdin.flush()
            process.stdout.read()

            # Act: fail the call in flight
            connection.close()
            stderr = process.stderr.read()

    # Assert
    assert (process.returncode, stderr) == (0, "")


def test_a_forked_child_exits_while_a_call_of_its_parent_was_being_reported():
    # Arrange: the main thread keeps the GIL, so the thread that reports the failed call waits for it
    # across the fork
    script = """
import asyncio, os, sys, time
from moq_wasm import _native

async def start_connecting():
    _native.connect("not a url", verify_certificate=False)

sys.setswitchinterval(1000)
loop = asyncio.new_event_loop()
loop.run_until_complete(start_connecting())
deadline = time.monotonic() + 2
while time.monotonic() < deadline:
    pass

# Act
child = os.fork()
if child:
    _, status = os.waitpid(child, 0)
    print(os.waitstatus_to_exitcode(status))
"""
    process = subprocess.Popen(
        [sys.executable, "-W", "ignore", "-c", script],
        stdout=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )
    try:
        stdout, _ = process.communicate(timeout=30)
    except subprocess.TimeoutExpired:
        os.killpg(process.pid, signal.SIGKILL)
        raise

    # Assert
    assert (process.returncode, stdout) == (0, "0\n")


def test_a_call_made_after_the_exit_hook_raises_instead_of_waiting_forever():
    # Arrange: atexit runs the last registered first, so this hook runs after the native module's
    script = """
import asyncio, atexit

async def connect():
    await _native.connect("https://127.0.0.1:9/", verify_certificate=False)

def late():
    try:
        asyncio.run(connect())
    except RuntimeError as error:
        print(error)

atexit.register(late)
from moq_wasm import _native
"""

    # Act
    finished = subprocess.run([sys.executable, "-c", script], capture_output=True, text=True, timeout=60)

    # Assert
    assert (finished.returncode, finished.stdout) == (0, "the Python interpreter is exiting\n"), finished.stderr


async def test_an_announce_cancelled_as_the_relay_accepted_it_withdraws_the_namespace(relay_url):
    # Arrange
    prefix = room()
    watcher = await connect(relay_url)
    events = await within(watcher.watch_namespaces(prefix))
    publisher = await connect(relay_url)
    announcing = CancellableTask(publisher.announce([*prefix, "alice"]))

    # Act
    await within(announcing.cancel_as_it_resumes())
    latest = await within(anext(events))
    if latest.active:
        latest = await within(anext(events))

    # Assert: alice ends withdrawn, reported published first only when the watch read that before
    # the withdrawal reached it
    assert (latest.namespace, latest.active) == ([*prefix, "alice"], False)
    await publisher.close()
    await watcher.close()


async def test_a_watch_cancelled_as_the_relay_accepted_it_lets_the_session_watch_its_prefix_again(relay_url):
    # Arrange
    prefix = room()
    watcher = await connect(relay_url)
    watching = CancellableTask(watcher.watch_namespaces(prefix))
    await within(watching.cancel_as_it_resumes())
    publisher = await connect(relay_url)

    # Act
    again = await within(watcher.watch_namespaces(prefix))
    await publisher.announce([*prefix, "alice"])

    # Assert
    assert (await within(anext(again))).namespace == [*prefix, "alice"]
    await publisher.close()
    await watcher.close()


async def test_a_subscribe_cancelled_as_the_relay_accepted_it_unsubscribes(relay_url):
    # Arrange
    namespace = [*room(), "alice"]
    publisher, track = await publisher_with_track(relay_url, namespace)
    subscriber = await connect(relay_url)
    subscribing = CancellableTask(subscriber.subscribe(namespace, TRACK))

    # Act
    await within(subscribing.cancel_as_it_resumes())

    # Assert: the relay stops taking the publisher's objects once nobody subscribes
    async def taken_by_nobody() -> None:
        while await track.write(b"v", new_group=True) is not None:
            await asyncio.sleep(0.05)

    await within(taken_by_nobody())
    await subscriber.close()
    await publisher.close()


async def test_current_group_brings_the_object_the_relay_already_holds(relay_url):
    # Arrange: a first subscriber makes the relay hold the track before the second one comes
    namespace = [*room(), "alice"]
    publisher, track = await publisher_with_track(relay_url, namespace)
    first = await connect(relay_url)
    first_track = await within(first.subscribe(namespace, TRACK))
    await track.write(b"v1", new_group=True)
    assert (await within(first_track.__anext__())).payload == b"v1"
    late = await connect(relay_url)

    # Act
    late_track = await within(late.subscribe_current_group(namespace, TRACK))
    await track.write(b"v2", new_group=True)

    # Assert
    assert [(await within(late_track.__anext__())).payload for _ in range(2)] == [b"v1", b"v2"]
    for session in (late, first, publisher):
        await session.close()


async def test_a_subscribe_to_a_track_the_publisher_does_not_have_fails(relay_url):
    # Arrange
    namespace = [*room(), "alice"]
    publisher, _ = await publisher_with_track(relay_url, namespace)
    subscriber = await connect(relay_url)

    # Act / Assert
    with pytest.raises(RuntimeError, match="TrackDoesNotExist"):
        await within(subscriber.subscribe(namespace, "unknown"))
    for session in (subscriber, publisher):
        await session.close()


async def test_a_subscribe_with_a_rendezvous_timeout_and_no_publisher_fails_with_timeout(relay_url):
    # Arrange
    subscriber = await connect(relay_url)

    # Act / Assert: the relay held the SUBSCRIBE instead of answering TrackDoesNotExist at once
    with pytest.raises(RuntimeError, match="Timeout"):
        await within(subscriber.subscribe([*room(), "alice"], TRACK, rendezvous_timeout=0.2))
    await subscriber.close()


async def test_a_run_of_workers_in_a_task_group_returns_its_timeout_once_their_broadcast_was_withdrawn(relay_url):
    # Arrange: one worker publishes a broadcast until cancelled, the other idles
    namespace = [*room(), "bot"]
    session = await connect(relay_url)
    published = asyncio.Event()

    async def publisher() -> None:
        async with create_broadcast(session, namespace) as broadcast:
            await broadcast.published()
            published.set()
            await asyncio.Event().wait()

    async def workers() -> None:
        async with asyncio.TaskGroup() as group:
            group.create_task(publisher())
            group.create_task(asyncio.Event().wait())

    running = asyncio.ensure_future(session.run(workers()))
    await within(published.wait())

    # Act
    with pytest.raises(TimeoutError):
        await asyncio.wait_for(running, 0)
    reopened = create_broadcast(session, namespace)

    # Assert: entering it raises no "already publishes", as the run's broadcast was withdrawn by then
    async with reopened:
        await within(reopened.published())
    await session.close()


async def test_the_readme_service_loop_connects_again_after_failing_token_requests_and_workers(relay_url):
    # Arrange: the README's "Keep a service connected" loop, whose token endpoint first fails, then
    # stalls, whose next session has a worker time out, and the one after it a worker subscribe to a
    # track nobody publishes
    attempts = 0

    async def fetch_token() -> None:
        if attempts == 1:
            raise OSError("token endpoint unreachable")
        if attempts == 2:
            await asyncio.Event().wait()

    async def follow(session: moq_wasm.Session) -> None:
        if attempts == 3:
            await asyncio.wait_for(asyncio.Event().wait(), 0)
        if attempts == 4:
            await within(session.subscribe([*room(), "alice"], TRACK))

    async def serve(session: moq_wasm.Session) -> None:
        async with asyncio.TaskGroup() as workers:
            workers.create_task(follow(session))
            workers.create_task(asyncio.sleep(0))

    async def main() -> None:
        nonlocal attempts
        while True:
            try:
                attempts += 1
                token = await asyncio.wait_for(fetch_token(), 0.1)
                async with moq_wasm.connect(relay_url, token=token, verify_certificate=False) as session:
                    await session.run(serve(session))
                return
            except* Exception:
                pass
            await asyncio.sleep(0)

    # Act
    await within(main())

    # Assert: each failure, bare or inside an ExceptionGroup, reached the next attempt
    assert attempts == 5


async def test_close_resolves_closed_and_fails_later_calls(relay_url):
    # Arrange
    namespace = [*room(), "alice"]
    session = await _native.connect(relay_url, verify_certificate=False)

    # Act
    await within(session.close())

    # Assert: draft-14 fails writing the control stream; draft-18 fails opening the request's stream
    await within(session.closed())
    for request in (
        session.subscribe(namespace, TRACK),
        session.watch_namespaces(namespace),
        session.announce(namespace),
    ):
        with pytest.raises(RuntimeError, match="connection lost|the session closed"):
            await within(request)


async def test_a_session_offering_draft18_works_with_a_draft18_relay(draft18_relay_url):
    # Arrange
    namespace = [*room(), "alice"]
    session = await moq_wasm.connect(draft18_relay_url, verify_certificate=False, versions=["draft-18"])

    # Act / Assert: the relay accepts the request, so the session speaks its draft
    await within(session.announce(namespace))
    await session.close()


async def test_an_unknown_version_name_is_a_value_error():
    # Act / Assert
    with pytest.raises(ValueError, match="draft-99"):
        await moq_wasm.connect("moqt://127.0.0.1:4433", versions=["draft-99"])


def temporary_app_id() -> str:
    return f"temp-{uuid.uuid4().hex}"


async def test_a_refreshed_token_keeps_the_session_working_under_its_app(relay_url, temporary_app_token):
    # Arrange
    app_id = temporary_app_id()
    session = await _native.connect(
        relay_url, verify_certificate=False, token=temporary_app_token(app_id), refreshes_token=True
    )

    # Act
    await within(session.refresh_token(temporary_app_token(app_id)))

    # Assert: a request after the refresh is still authorized under the app's root
    await within(session.announce([app_id, "room", "alice"]))
    await session.close()


EXPIRED_AUTH_TOKEN = 0x18


async def test_a_token_that_expires_without_refresh_token_ends_the_session_at_its_expiry(
    relay_url, temporary_app_token
):
    # Arrange
    app_id = temporary_app_id()
    session = await moq_wasm.connect(relay_url, verify_certificate=False, token=temporary_app_token(app_id, ttl="2s"))
    loop = asyncio.get_running_loop()
    started = loop.time()

    # Act
    with pytest.raises(moq_wasm.ConnectionLost) as lost:
        await within(session.run(asyncio.Event().wait()))

    # Assert: the relay closed the session at the expiry, and the session did not present the token again
    assert lost.value.close_info.code == EXPIRED_AUTH_TOKEN
    assert loop.time() - started < 2 + 3


@asynccontextmanager
async def silent_relay():
    keys = REPO_ROOT / "services" / "relay" / "keys"
    tls = ssl.create_default_context(ssl.Purpose.CLIENT_AUTH)
    tls.load_cert_chain(keys / "cert.pem", keys / "key.pem")

    async def upgrade(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        request = (await reader.readuntil(b"\r\n\r\n")).decode()
        lines = (line.split(": ", 1) for line in request.split("\r\n")[1:] if ": " in line)
        headers = {name.lower(): value for name, value in lines}
        key = headers["sec-websocket-key"]
        accept = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest())
        protocol = headers["sec-websocket-protocol"].split(",")[0].strip()
        writer.write(
            b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
            + b"Sec-WebSocket-Accept: " + accept + b"\r\nSec-WebSocket-Protocol: " + protocol.encode() + b"\r\n\r\n"
        )
        await writer.drain()
        await reader.read()

    server = await asyncio.start_server(upgrade, "127.0.0.1", 0, ssl=tls)
    try:
        yield f"wss://127.0.0.1:{server.sockets[0].getsockname()[1]}"
    finally:
        server.close()


@pytest.mark.usefixtures("relay_url")
async def test_a_relay_that_never_sets_the_session_up_fails_the_connection():
    # Arrange: `relay_url`'s relay wrote the certificate the silent server serves
    async with silent_relay() as url:
        # Act / Assert: the server never sends its QMux transport parameters, so one of moqt's 30 s
        # deadlines, the dial's or QMux's idle timeout, whichever fires first, fails the connect
        with pytest.raises(RuntimeError, match="timed out|nothing received"):
            await asyncio.wait_for(
                moq_wasm.connect(url, verify_certificate=False), CONNECT_DEADLINE_SECONDS + TIMEOUT_SECONDS
            )


@asynccontextmanager
async def slow_relay(relay_url: str, delay: float):
    relay_port = urlsplit(relay_url).port

    async def forward(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            while data := await reader.read(65536):
                writer.write(data)
                await writer.drain()
        finally:
            writer.close()

    async def delay_then_forward(client_reader: asyncio.StreamReader, client_writer: asyncio.StreamWriter) -> None:
        await asyncio.sleep(delay)
        relay_reader, relay_writer = await asyncio.open_connection("127.0.0.1", relay_port)
        await asyncio.gather(forward(client_reader, relay_writer), forward(relay_reader, client_writer))

    server = await asyncio.start_server(delay_then_forward, "127.0.0.1", 0)
    try:
        yield f"wss://127.0.0.1:{server.sockets[0].getsockname()[1]}"
    finally:
        server.close()


async def test_a_wss_relay_that_answers_after_12_s_connects_within_the_connect_deadline(relay_url):
    # Arrange: a relay that takes over 10 s, well within moqt's 30 s dial deadline
    async with slow_relay(relay_url, delay=12.0) as url:
        # Act
        session = await asyncio.wait_for(
            moq_wasm.connect(url, verify_certificate=False), CONNECT_DEADLINE_SECONDS + TIMEOUT_SECONDS
        )

        # Assert
        await within(session.announce([*room(), "alice"]))
        await session.close()


async def test_a_token_of_another_app_is_refused_as_a_refresh(relay_url, temporary_app_token):
    # Arrange
    app_id = temporary_app_id()
    session = await _native.connect(
        relay_url, verify_certificate=False, token=temporary_app_token(app_id), refreshes_token=True
    )

    # Act / Assert
    with pytest.raises(RuntimeError):
        await within(session.refresh_token(temporary_app_token(temporary_app_id())))
    await session.close()


async def test_a_session_connected_without_refreshes_token_cannot_refresh_its_token(relay_url, temporary_app_token):
    # Arrange
    app_id = temporary_app_id()
    session = await _native.connect(relay_url, verify_certificate=False, token=temporary_app_token(app_id))

    # Act / Assert
    with pytest.raises(RuntimeError, match="without refreshes_token"):
        session.refresh_token(temporary_app_token(app_id))
    await session.close()


async def test_a_session_without_a_token_cannot_refresh_one(relay_url, temporary_app_token):
    # Arrange
    app_id = temporary_app_id()
    session = await _native.connect(relay_url, verify_certificate=False)

    # Act / Assert
    with pytest.raises(RuntimeError, match="without a token"):
        session.refresh_token(temporary_app_token(app_id))
    await session.close()


async def test_the_subscription_ends_when_the_publisher_closes_inside_an_open_group(relay_url):
    # Arrange: the group stays open until the next write starts a new one
    namespace = [*room(), "alice"]
    publisher, track = await publisher_with_track(relay_url, namespace)
    subscriber = await connect(relay_url)
    objects = await within(subscriber.subscribe(namespace, TRACK))
    await track.write(b"v1", new_group=True)
    assert (await within(objects.__anext__())).payload == b"v1"

    # Act
    await publisher.close()

    # Assert: the reset of the open group does not raise; PUBLISH_DONE ends the track
    with pytest.raises(StopAsyncIteration):
        await asyncio.wait_for(objects.__anext__(), PUBLISH_DONE_GRACE_SECONDS + TIMEOUT_SECONDS)
    await subscriber.close()


async def test_publish_done_reports_its_code_by_name_on_a_draft18_session(draft18_relay_url):
    # Arrange
    namespace = [*room(), "alice"]
    publisher, track = await publisher_with_track(draft18_relay_url, namespace)
    subscriber = await connect(draft18_relay_url)
    objects = await within(subscriber.subscribe(namespace, TRACK))

    # Act
    await within(track.close())

    # Assert
    done = await within(objects.done())
    assert done.code == "TRACK_ENDED"
    await publisher.close()
    await subscriber.close()


async def test_end_track_ends_a_track_whose_namespace_holds_a_percent(relay_url):
    # Arrange: `%` is escaped in the text form of a namespace
    namespace = [*room(), "100%"]
    publisher = await _native.connect(relay_url, verify_certificate=False)
    await within(publisher.announce(namespace))
    await within(
        publisher.publish_track(
            namespace, TRACK, retention_seconds=60, publish=False, datagram=False, priority=128
        )
    )
    subscriber = await _native.connect(relay_url, verify_certificate=False)
    objects = await within(subscriber.subscribe(namespace, TRACK))

    # Act
    await within(publisher.end_track(namespace, TRACK))

    # Assert: end_track found the registered track
    done = await within(objects.done())
    assert done.code == "TRACK_ENDED"
    await publisher.close()
    await subscriber.close()


async def test_a_subscriber_after_an_unsubscribe_inside_an_open_group_gets_its_later_objects(relay_url):
    # Arrange: the relay's UNSUBSCRIBE makes the publisher leave the open group
    namespace = [*room(), "alice"]
    publisher, track = await publisher_with_track(relay_url, namespace)
    first = await connect(relay_url)
    first_objects = await within(first.subscribe(namespace, TRACK))
    await track.write(b"v1", new_group=True)
    assert (await within(first_objects.__anext__())).payload == b"v1"
    await first_objects.close()
    with pytest.raises(StopAsyncIteration):
        await within(first_objects.__anext__())
    second = await connect(relay_url)
    second_objects = await within(second.subscribe(namespace, TRACK))

    # Act
    await track.write(b"v2")

    # Assert
    assert (await within(second_objects.__anext__())).payload == b"v2"
    for session in (second, first, publisher):
        await session.close()


async def test_current_group_brings_the_rest_of_the_group_being_appended(relay_url):
    # Arrange
    namespace = [*room(), "alice"]
    publisher, track = await publisher_with_track(relay_url, namespace)
    await track.write(b"v1", new_group=True)
    await track.write(b"v2")
    late = await connect(relay_url)

    # Act
    late_objects = await within(late.subscribe_current_group(namespace, TRACK))
    await track.write(b"v3")

    # Assert
    assert [(await within(late_objects.__anext__())).payload for _ in range(3)] == [b"v1", b"v2", b"v3"]
    for session in (late, publisher):
        await session.close()


async def test_a_subscription_continues_on_the_relay_a_draining_relay_names(relays_sharing_redis):
    # Arrange: the publisher stays on relay B
    relay_a, relay_b = relays_sharing_redis
    namespace = [*room(), "alice"]
    publisher, track = await publisher_with_track(relay_b.url, namespace)
    subscriber = await connect(relay_a.url)
    objects = await within(subscriber.subscribe(namespace, TRACK))
    await track.write(b"v1", new_group=True)
    assert (await within(objects.__anext__())).payload == b"v1"

    # Act: v3 is written once relay A is gone, so only relay B can bring it
    relay_a.process.send_signal(signal.SIGINT)
    await track.write(b"v2", new_group=True)
    await asyncio.wait_for(asyncio.to_thread(relay_a.process.wait), DRAIN_SECONDS)
    await track.write(b"v3", new_group=True)

    # Assert
    assert [(await within(objects.__anext__())).payload for _ in range(2)] == [b"v2", b"v3"]
    for session in (subscriber, publisher):
        await session.close()


async def test_a_session_serves_its_track_again_on_a_restarted_relay(relay_auth):
    # Arrange
    namespace = [*room(), "alice"]
    with started_relay(relay_auth, "relay-restart") as relay:
        publisher, track = await publisher_with_track(relay.url, namespace)
        relay.process.kill()
        relay.process.wait()

    # Act: the publisher's native session reconnects to the relay started on the same port
    with started_relay(relay_auth, "relay-restart", port=relay.port):
        subscriber = await connect(relay.url)
        watch = await within(subscriber.watch_namespaces(namespace[:-1]))
        announced = await asyncio.wait_for(anext(watch), RECONNECT_SECONDS)
        objects = await within(subscriber.subscribe(namespace, TRACK))
        await track.write(b"after restart", new_group=True)

        # Assert
        assert announced.namespace == namespace
        assert (await within(anext(objects))).payload == b"after restart"
        for session in (subscriber, publisher):
            await session.close()

import asyncio
import gc
import uuid
import weakref
from types import SimpleNamespace

import pytest

import moq_wasm
from moq_wasm import codecs
from moq_wasm.media import (
    KeyRing,
    KeyRotationNeeded,
    LocalBroadcast,
    RemoteBroadcast,
    create_broadcast,
    watch_broadcasts,
)
from tests.relay_sessions import close_all, connect, within

KEY1 = bytes([1]) * 16
KEY2 = bytes([2]) * 16
AUDIO_LEVEL_ID = 0x0C
VIDEO_CONFIG_ID = 0x0D
TIMESTAMP_ID = 0x10


def namespace() -> list[str]:
    return ["anon", f"e2ee-{uuid.uuid4().hex[:8]}"]


def signal(event: asyncio.Event):
    async def on_subscribed() -> None:
        event.set()

    return on_subscribed


async def wanted(media, track_name: str) -> None:
    while True:
        demand = await media.demand_change()
        if (demand.track_name, demand.wanted) == (track_name, True):
            return


def test_key_ring_constructors_validate_keys_and_send_key_operations():
    # Arrange / Act / Assert: no public constructor, and keys must be 16 bytes
    with pytest.raises(TypeError, match="with_send_key"):
        KeyRing()
    with pytest.raises(ValueError, match="expected 16 bytes"):
        KeyRing.with_send_key(1, b"short")
    ring = KeyRing.with_send_key(1, KEY1)
    with pytest.raises(ValueError, match="expected 16 bytes"):
        ring.add_key(2, b"short")

    # Act / Assert: unknown keys and removing the active send key fail
    with pytest.raises(ValueError, match="not in the key set"):
        ring.set_send_key(2)
    with pytest.raises(ValueError, match="active send key"):
        ring.remove_key(1)

    # Act: rotate to key 2 and retire key 1
    ring.add_key(2, KEY2)
    ring.set_send_key(2)
    ring.remove_key(1)

    # Assert: the retired key is gone; receive-only rings can remove keys and reject unknown send keys
    with pytest.raises(ValueError, match="not in the key set"):
        ring.remove_key(1)
    receive_only = KeyRing.receive_only()
    receive_only.add_key(1, KEY1)
    receive_only.remove_key(1)
    with pytest.raises(ValueError, match="not in the key set"):
        receive_only.set_send_key(1)


class _FakeWatch:
    def __init__(self) -> None:
        self.events: asyncio.Queue[tuple[int, list[str], str] | None] = asyncio.Queue()

    async def next(self) -> tuple[int, list[str], str] | None:
        return await self.events.get()


async def test_key_ring_rotation_callbacks_receive_events_until_unsubscribed():
    # Arrange: a key ring whose native watch is replaced by a controlled one
    ring = KeyRing.receive_only()
    watch = _FakeWatch()
    ring._handle = SimpleNamespace(rotation_watch=lambda: watch)  # type: ignore[assignment]
    received: list[KeyRotationNeeded] = []
    called = asyncio.Event()

    def callback(event: KeyRotationNeeded) -> None:
        received.append(event)
        called.set()

    with pytest.raises(TypeError, match="callable"):
        ring.on_key_rotation_needed(None)  # type: ignore[arg-type]
    unsubscribe = ring.on_key_rotation_needed(callback)

    # Act
    watch.events.put_nowait((7, ["anon", "room"], "video"))
    await within(called.wait())
    tasks = list(ring._rotation_tasks)
    unsubscribe()
    await within(asyncio.wait(tasks))

    # Assert
    assert received == [KeyRotationNeeded(7, ["anon", "room"], "video")]
    assert tasks[0].cancelled()


def test_key_ring_rotation_callback_requires_a_running_event_loop():
    # Arrange
    ring = KeyRing.with_send_key(1, KEY1)

    # Act / Assert
    with pytest.raises(RuntimeError, match="no running event loop"):
        ring.on_key_rotation_needed(lambda event: None)


async def test_key_ring_rotation_callback_does_not_keep_the_ring_alive():
    # Arrange: a rotation callback that does not refer to the ring
    ring = KeyRing.with_send_key(1, KEY1)
    reference = weakref.ref(ring)
    ring.on_key_rotation_needed(lambda event: None)
    tasks = list(ring._rotation_tasks)

    # Act
    del ring
    gc.collect()

    # Assert: nothing in the watch task holds the ring, so it can be collected and the watch ends
    assert reference() is None
    await within(asyncio.wait(tasks))


async def test_encrypted_broadcast_round_trips_catalog_media_tracks_timeline_and_rotation(relay_url):
    # Arrange: publisher and subscriber share key 1 through the relay
    ns = namespace()
    publisher = await connect(relay_url)
    subscriber = await connect(relay_url)
    publisher_keys = KeyRing.with_send_key(1, KEY1)
    subscriber_keys = KeyRing.receive_only()
    subscriber_keys.add_key(1, KEY1)
    try:
        async with LocalBroadcast(publisher, ns, keys=publisher_keys) as bot:
            events = bot.event_timeline("events")
            sensors = bot.publish_track("sensors")
            media = bot.add_media_source(label="bot")
            media.configure_audio("opus", 48000, 1)
            await bot.published()
            await events.append({"T": 1, "data": "before"})
            await sensors.write(
                b"sensor",
                new_group=True,
                extension_headers=[(TIMESTAMP_ID, 1_700_000_000_000_000), (VIDEO_CONFIG_ID, b"\x01\x02\x03")],
            )
            media.push_audio(b"opus", 0, level=42)

            remote = RemoteBroadcast(subscriber, ns, keys=subscriber_keys)

            # Act: the subscriber decrypts the catalog, media, raw LOC track and event timeline
            catalogs = remote.catalogs()
            catalog = await within(anext(catalogs))
            audio_ready = asyncio.Event()
            audio = remote.follow("audio", on_subscribed=signal(audio_ready))
            next_audio = asyncio.ensure_future(anext(audio))
            await within(audio_ready.wait())
            await within(wanted(media, "audio"))
            media.push_audio(b"opus live", 20_000, level=21)
            audio_object = await within(next_audio)
            sensors_ready = asyncio.Event()
            sensors_follow = remote.follow("sensors", on_subscribed=signal(sensors_ready))
            next_sensor = asyncio.ensure_future(anext(sensors_follow))
            await within(sensors_ready.wait())
            await sensors.write(
                b"sensor live",
                new_group=True,
                extension_headers=[(TIMESTAMP_ID, 1_700_000_000_000_000), (VIDEO_CONFIG_ID, b"\x04\x05\x06")],
            )
            sensor_object = await within(next_sensor)
            timeline = remote.event_timeline("events")
            first_record = await within(anext(timeline))

            # Assert: plaintext and restored LOC properties reach Python and the codec helper
            assert catalog.select(role="audio").codec == "opus"
            assert audio_object.payload == b"opus live"
            assert (AUDIO_LEVEL_ID, 21) in audio_object.extension_headers
            assert sensor_object.payload == b"sensor live"
            assert codecs._video_config(sensor_object.extension_headers) == b"\x04\x05\x06"
            assert sensor_object.timestamp_micros == 1_700_000_000_000_000
            assert first_record == {"T": 1, "data": "before"}

            # Arrange: both sides add key 2, then the publisher switches to it
            publisher_keys.add_key(2, KEY2)
            subscriber_keys.add_key(2, KEY2)
            publisher_keys.set_send_key(2)

            # Act: publish a catalog update, media, a raw track and timeline records under key 2
            await events.append({"T": 2, "data": "after"})
            await sensors.write(b"sensor rotated", new_group=True)
            media.push_audio(b"opus rotated", 40_000)
            second_record = await within(anext(timeline))
            sensor_rotated = await within(anext(sensors_follow))
            audio_rotated = await within(anext(audio))
            await within(media.remove_track("audio"))

            async def catalog_without_audio():
                while True:
                    catalog = await anext(catalogs)
                    if catalog.select(role="audio") is None:
                        return catalog

            rotated_catalog = await within(catalog_without_audio())

            # Assert: everything under key 2 decrypts
            assert second_record == {"T": 2, "data": "after"}
            assert sensor_rotated.payload == b"sensor rotated"
            assert audio_rotated.payload == b"opus rotated"
            assert rotated_catalog.select(role="audio") is None

            await catalogs.aclose()
            await audio.aclose()
            await sensors_follow.aclose()
            await timeline.aclose()
    finally:
        await close_all(subscriber, publisher)


async def test_a_subscriber_without_the_key_receives_nothing_decodable(relay_url):
    # Arrange: an encrypted broadcast and subscribers with and without the key
    ns = namespace()
    publisher = await connect(relay_url)
    subscriber = await connect(relay_url)
    raw = await connect(relay_url)
    publisher_keys = KeyRing.with_send_key(1, KEY1)
    keyless = KeyRing.receive_only()
    keyed = KeyRing.receive_only()
    keyed.add_key(1, KEY1)
    try:
        async with LocalBroadcast(publisher, ns, keys=publisher_keys) as bot:
            sensors = bot.publish_track("sensors")
            media = bot.add_media_source(label="bot")
            media.configure_audio("opus", 48000, 1)
            await bot.published()
            await sensors.write(b"secret", new_group=True)
            media.push_audio(b"opus secret", 0)

            # Act: the relay carries ciphertext with no protected LOC properties
            raw_catalog = await within(raw.subscribe_current_group(ns, "catalog"))
            wire_catalog = await within(anext(raw_catalog))
            raw_audio = await within(raw.subscribe(ns, "audio"))
            await within(wanted(media, "audio"))
            media.push_audio(b"opus secret 2", 20_000, level=42)
            wire_audio = await within(anext(raw_audio))

            # Assert: the wire objects are not decodable without the key
            with pytest.raises(ValueError):
                moq_wasm.parse_catalog(wire_catalog.payload)
            assert wire_audio.payload != b"opus secret"
            assert all(header_id not in (AUDIO_LEVEL_ID, VIDEO_CONFIG_ID) for header_id, _ in wire_audio.extension_headers)

            # Arrange: subscriptions with and without the key are accepted before the track ends
            keyed_sensors = await within(subscriber.subscribe_current_group(ns, "sensors", keys=keyed))
            keyed_object = await within(anext(keyed_sensors))
            location = moq_wasm.Location(keyed_object.group_id, 0)
            fetched = await within(subscriber.fetch(ns, "sensors", location, location, keys=keyed))
            assert (await within(anext(fetched))).payload == b"secret"
            keyless_fetched = await within(subscriber.fetch(ns, "sensors", location, location, keys=keyless))
            assert [obj async for obj in keyless_fetched] == []
            await within(keyed_sensors.close())
            keyless_sensors = await within(subscriber.subscribe_current_group(ns, "sensors", keys=keyless))
            keyless_catalog = await within(subscriber.subscribe_current_group(ns, "catalog", keys=keyless))
            keyless_audio = await within(subscriber.subscribe_current_group(ns, "audio", keys=keyless))

        # Act: leaving the broadcast ends every track
        # Assert: the keyed subscriber decodes the object; the keyless ones yield nothing
        assert keyed_object.payload == b"secret"
        assert [obj async for obj in keyless_sensors] == []
        assert [obj async for obj in keyless_catalog] == []
        assert [obj async for obj in keyless_audio] == []
    finally:
        await close_all(subscriber, raw, publisher)


async def test_draft14_sessions_refuse_e2ee_keys(relay_url):
    # Arrange: a session that negotiates draft-14 only
    session = await moq_wasm.connect(relay_url, verify_certificate=False, versions=["draft-14"])
    keys = KeyRing.with_send_key(1, KEY1)
    ns = namespace()
    try:
        # Act / Assert: broadcasts and watchers reject keys immediately
        with pytest.raises(ValueError, match="draft-18"):
            LocalBroadcast(session, ns, keys=keys)
        with pytest.raises(ValueError, match="draft-18"):
            create_broadcast(session, ns, keys=keys)
        with pytest.raises(ValueError, match="draft-18"):
            RemoteBroadcast(session, ns, keys=keys)

        async def handler(_: RemoteBroadcast) -> None:
            pass

        with pytest.raises(ValueError, match="draft-18"):
            await watch_broadcasts(session, ns, handler, keys=keys)

        # Act / Assert: subscriptions and FETCH reject keys as well
        with pytest.raises(ValueError, match="draft-18"):
            await session.subscribe(ns, "track", keys=keys)
        with pytest.raises(ValueError, match="draft-18"):
            await session.subscribe_current_group(ns, "track", keys=keys)
        with pytest.raises(ValueError, match="draft-18"):
            await session.subscribe_group_start(ns, "track", 0, keys=keys)
        with pytest.raises(ValueError, match="draft-18"):
            await session.fetch(ns, "track", moq_wasm.Location(0, 0), moq_wasm.Location(0, 0), keys=keys)
    finally:
        await session.close()


async def test_watch_broadcasts_decrypts_with_keys(relay_url):
    # Arrange: an encrypted publisher and a watcher given the key ring
    room = ["anon", f"e2ee-{uuid.uuid4().hex[:8]}"]
    ns = [*room, "alice"]
    publisher = await connect(relay_url)
    watcher = await connect(relay_url)
    publisher_keys = KeyRing.with_send_key(1, KEY1)
    watcher_keys = KeyRing.receive_only()
    watcher_keys.add_key(1, KEY1)
    catalog_seen: asyncio.Future[object] = asyncio.get_running_loop().create_future()
    try:

        async def read_catalog(broadcast: RemoteBroadcast) -> None:
            async for catalog in broadcast.catalogs():
                catalog_seen.set_result(catalog)
                return

        watching = asyncio.ensure_future(watch_broadcasts(watcher, room, read_catalog, keys=watcher_keys))
        async with create_broadcast(publisher, ns, keys=publisher_keys) as bot:
            media = bot.add_media_source(label="bot")
            media.configure_audio("opus", 48000, 1)
            await bot.published()
            media.push_audio(b"opus", 0)
            catalog = await within(catalog_seen)

        # Assert
        assert catalog.select(role="audio").codec == "opus"
        watching.cancel()
        await asyncio.gather(watching, return_exceptions=True)
    finally:
        await close_all(watcher, publisher)

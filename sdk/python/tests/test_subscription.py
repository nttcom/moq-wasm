import asyncio
import contextlib
import gc
import weakref

import pytest

import moq_wasm
from moq_wasm import _native
from moq_wasm._subscription import _cancel, _Reads
from moq_wasm.media import RemoteBroadcast
from tests.cancellation import CancellableTask, read
from tests.relay_sessions import TRACK, close_all, connect, publisher_with_track, room, within

NOTHING_ARRIVES_SECONDS = 1
END_OF_GROUP = 3


async def subscribed_track(relay_url: str, namespace: list[str]):
    publisher, track = await publisher_with_track(relay_url, namespace)
    holder = await connect(relay_url)
    objects = await within(holder.subscribe(namespace, TRACK))
    await track.write(b"o0", new_group=True)
    await track.write(b"o1")
    group_id = (await within(objects.__anext__())).group_id
    await within(objects.__anext__())
    return (publisher, holder), objects, track, group_id


def test_the_read_of_an_iterator_collected_after_its_loop_closed_is_left_without_an_error():
    # Arrange
    loop = asyncio.new_event_loop()
    read = loop.create_future()
    loop.close()

    # Act / Assert
    _cancel(read)


async def test_a_subscription_without_forward_receives_once_forward_is_set(relay_url):
    # Arrange
    namespace = [*room(), "alice"]
    publisher, track = await publisher_with_track(relay_url, namespace)
    subscriber = await connect(relay_url)
    objects = await within(subscriber.subscribe(namespace, TRACK, forward=False))
    await track.write(b"v1", new_group=True)
    pending = asyncio.ensure_future(objects.__anext__())
    arrived, _ = await asyncio.wait({pending}, timeout=NOTHING_ARRIVES_SECONDS)

    # Act: on draft-18 set_forward returns once the relay answered the REQUEST_UPDATE (§10.9)
    await within(objects.set_forward(True))
    await track.write(b"v2", new_group=True)

    # Assert
    assert not arrived
    assert (await within(pending)).payload == b"v2"
    await close_all(subscriber, publisher)


async def test_next_group_start_skips_the_rest_of_the_open_group(relay_url):
    # Arrange
    namespace = [*room(), "alice"]
    publisher, track = await publisher_with_track(relay_url, namespace)
    await track.write(b"v1", new_group=True)
    subscriber = await connect(relay_url)
    objects = await within(subscriber.subscribe(namespace, TRACK, filter="next_group_start"))

    # Act
    await track.write(b"v1b")
    await track.write(b"v2", new_group=True)

    # Assert
    assert (await within(objects.__anext__())).payload == b"v2"
    await close_all(subscriber, publisher)


async def test_an_unknown_filter_is_a_value_error(relay_url):
    # Arrange
    subscriber = await connect(relay_url)

    # Act / Assert
    with pytest.raises(ValueError, match="unknown subscribe filter"):
        await subscriber.subscribe([*room(), "alice"], TRACK, filter="latest")
    await subscriber.close()


async def test_subscribe_group_start_reads_the_current_group_from_its_first_object(relay_url):
    # Arrange
    namespace = [*room(), "alice"]
    sessions, holder_objects, track, _ = await subscribed_track(relay_url, namespace)
    late = await connect(relay_url)

    # Act
    objects = await within(late.subscribe_group_start(namespace, TRACK, 1000))
    await track.write(b"o2")

    # Assert
    assert [(await within(objects.__anext__())).payload for _ in range(3)] == [b"o0", b"o1", b"o2"]
    await close_all(late, *reversed(sessions))


async def test_track_status_largest_and_fetch_report_the_cached_group(relay_url):
    # Arrange
    namespace = [*room(), "alice"]
    sessions, holder_objects, _, group_id = await subscribed_track(relay_url, namespace)
    late = await connect(relay_url)
    whole_group = moq_wasm.Location(group_id, 0)

    # Act
    largest = await within(late.track_status(namespace, TRACK))
    subscription = await within(late.subscribe(namespace, TRACK))
    fetch = await within(late.fetch(namespace, TRACK, whole_group, whole_group))
    payloads = [obj.payload async for obj in fetch]

    # Assert
    assert largest == moq_wasm.Location(group_id, 1)
    assert subscription.largest == moq_wasm.Location(group_id, 1)
    assert payloads == [b"o0", b"o1"]
    await close_all(late, *reversed(sessions))


async def test_groups_yield_each_subgroup_stream_ending_with_end_of_group(relay_url):
    # Arrange
    namespace = [*room(), "alice"]
    publisher, track = await publisher_with_track(relay_url, namespace)
    subscriber = await connect(relay_url)
    groups = (await within(subscriber.subscribe(namespace, TRACK))).groups()

    # Act
    await track.write(b"v1", new_group=True)
    group = await within(groups.__anext__())
    first = await within(group.__anext__())
    await track.write(b"v2", new_group=True)
    rest = [obj async for obj in group]

    # Assert
    assert (first.group_id, first.subgroup_id, first.object_id, first.status) == (group.group_id, 0, 0, None)
    assert group.subgroup_id == 0
    assert [obj.status for obj in rest] == [END_OF_GROUP]
    await close_all(subscriber, publisher)


async def test_objects_with_end_of_group_yield_the_end_of_group_a_new_group_writes(relay_url):
    # Arrange
    namespace = [*room(), "alice"]
    publisher, track = await publisher_with_track(relay_url, namespace)
    subscriber = await connect(relay_url)
    objects = (await within(subscriber.subscribe(namespace, TRACK))).with_end_of_group()

    # Act
    await track.write(b"v1", new_group=True)
    first = await within(objects.__anext__())
    await track.write(b"v2", new_group=True)
    received = [await within(objects.__anext__()) for _ in range(2)]

    # Assert
    end_of_group = (first.group_id, 0, 1, END_OF_GROUP, b"")
    assert end_of_group in [(o.group_id, o.subgroup_id, o.object_id, o.status, o.payload) for o in received]
    await close_all(subscriber, publisher)


async def test_request_new_group_does_not_send_for_a_track_without_dynamic_groups(relay_url):
    # Arrange
    namespace = [*room(), "alice"]
    publisher, _ = await publisher_with_track(relay_url, namespace)
    subscriber = await connect(relay_url)
    subscription = await within(subscriber.subscribe(namespace, TRACK))

    # Act
    sent = await within(subscription.request_new_group(None))

    # Assert
    assert sent is False
    await close_all(subscriber, publisher)


async def test_end_before_group_ends_the_subscription_with_publish_done(relay_url):
    # Arrange
    namespace = [*room(), "alice"]
    publisher, track = await publisher_with_track(relay_url, namespace)
    subscriber = await connect(relay_url)
    subscription = await within(subscriber.subscribe(namespace, TRACK))
    await track.write(b"v1", new_group=True)
    group_id = (await within(subscription.__anext__())).group_id

    # Act
    await within(subscription.end_before_group(group_id + 1))
    await track.write(b"v2", new_group=True)
    done = await within(subscription.done())

    # Assert
    assert isinstance(done, moq_wasm.PublishDone)
    await close_all(subscriber, publisher)


async def test_done_is_none_once_the_subscription_is_closed(relay_url):
    # Arrange
    namespace = [*room(), "alice"]
    publisher, _ = await publisher_with_track(relay_url, namespace)
    subscriber = await connect(relay_url)
    subscription = await within(subscriber.subscribe(namespace, TRACK))

    # Act
    await within(subscription.close())

    # Assert
    assert await within(subscription.done()) is None
    await close_all(subscriber, publisher)


async def test_a_subscription_collected_without_close_unsubscribes(relay_url):
    # Arrange: the native subscription is live and its session stays open
    namespace = [*room(), "alice"]
    publisher, track = await publisher_with_track(relay_url, namespace)
    subscriber = await _native.connect(relay_url, verify_certificate=False)
    subscription = await within(subscriber.subscribe(namespace, TRACK))

    # Act
    del subscription
    gc.collect()

    # Assert: the relay got the UNSUBSCRIBE, so the publisher's writes reach no subscriber
    async def taken_by_nobody() -> None:
        while await within(track.write(b"v", new_group=True)) is not None:
            await asyncio.sleep(0.05)

    await within(taken_by_nobody())
    await subscriber.close()
    await publisher.close()


async def test_reading_groups_after_a_read_by_object_timed_out_raises_at_once(relay_url):
    # Arrange: a read by object timed out with nothing published
    namespace = [*room(), "alice"]
    publisher, track = await publisher_with_track(relay_url, namespace)
    subscriber = await connect(relay_url)
    subscription = await within(subscriber.subscribe(namespace, TRACK))
    with pytest.raises(TimeoutError):
        await asyncio.wait_for(anext(subscription), NOTHING_ARRIVES_SECONDS)

    # Act / Assert: no object needs to arrive for the refusal
    with pytest.raises(RuntimeError, match="read by object"):
        await asyncio.wait_for(anext(subscription.groups()), NOTHING_ARRIVES_SECONDS)
    await close_all(subscriber, publisher)


async def test_reading_with_end_of_group_after_a_read_without_timed_out_raises_at_once(relay_url):
    # Arrange: a read without End of Group timed out with nothing published
    namespace = [*room(), "alice"]
    publisher, _ = await publisher_with_track(relay_url, namespace)
    subscriber = await connect(relay_url)
    subscription = await within(subscriber.subscribe(namespace, TRACK))
    with pytest.raises(TimeoutError):
        await asyncio.wait_for(anext(subscription), NOTHING_ARRIVES_SECONDS)

    # Act / Assert
    with pytest.raises(RuntimeError, match="read without End of Group"):
        await asyncio.wait_for(anext(subscription.with_end_of_group()), NOTHING_ARRIVES_SECONDS)
    await close_all(subscriber, publisher)


async def test_reading_with_end_of_group_after_a_refused_read_by_object_raises_read_by_group(relay_url):
    # Arrange: a read of groups timed out with nothing published, then a read by object was refused
    namespace = [*room(), "alice"]
    publisher, _ = await publisher_with_track(relay_url, namespace)
    subscriber = await connect(relay_url)
    subscription = await within(subscriber.subscribe(namespace, TRACK))
    with pytest.raises(TimeoutError):
        await asyncio.wait_for(anext(subscription.groups()), NOTHING_ARRIVES_SECONDS)
    with pytest.raises(RuntimeError, match="read by group"):
        await asyncio.wait_for(anext(subscription), NOTHING_ARRIVES_SECONDS)

    # Act / Assert
    with pytest.raises(RuntimeError, match="read by group"):
        await asyncio.wait_for(anext(subscription.with_end_of_group()), NOTHING_ARRIVES_SECONDS)
    await close_all(subscriber, publisher)


@pytest.mark.parametrize("subscribe", ["subscribe_current_group", "subscribe_group_start"])
async def test_a_joining_subscription_refuses_groups_and_stays_readable_by_object(relay_url, subscribe):
    # Arrange
    namespace = [*room(), "alice"]
    sessions, holder_objects, _, _ = await subscribed_track(relay_url, namespace)
    late = await connect(relay_url)
    arguments = (1000,) if subscribe == "subscribe_group_start" else ()
    subscription = await within(getattr(late, subscribe)(namespace, TRACK, *arguments))

    # Act
    with pytest.raises(RuntimeError, match="read by object"):
        await within(anext(subscription.groups()))
    first = await within(anext(subscription))

    # Assert: the native reader merges the joining FETCH, so reading by object is the valid mode
    assert first.payload == b"o0"
    await close_all(late, *reversed(sessions))


async def test_subscriptions_from_the_group_start_begin_at_the_current_groups_first_object(relay_url):
    # Arrange: the relay holds a group of two objects
    namespace = [*room(), "alice"]
    sessions, holder_objects, _, group_id = await subscribed_track(relay_url, namespace)
    late = await connect(relay_url)
    remote = RemoteBroadcast(late, namespace)

    # Act
    async with contextlib.aclosing(remote.subscriptions(TRACK, from_group_start=True)) as subscriptions:
        objects = await within(anext(subscriptions))
        async with contextlib.aclosing(objects):
            first = await within(anext(objects))

    # Assert
    assert (first.group_id, first.object_id, first.payload) == (group_id, 0, b"o0")
    await close_all(late, *reversed(sessions))


async def test_an_object_a_cancelled_read_took_goes_to_the_next_read(relay_url):
    # Arrange
    namespace = [*room(), "alice"]
    publisher, track = await publisher_with_track(relay_url, namespace)
    subscriber = await connect(relay_url)
    objects = await within(subscriber.subscribe(namespace, TRACK))
    reading = CancellableTask(read(objects))
    cancelled = reading.cancel_as_it_resumes()

    # Act
    await within(track.write(b"one", new_group=True))
    await within(cancelled)
    await within(track.write(b"two"))

    # Assert
    with pytest.raises(asyncio.CancelledError):
        await reading.task
    assert (await within(anext(objects))).payload == b"one"
    await close_all(subscriber, publisher)


async def test_an_object_a_cancelled_read_of_a_group_took_goes_to_the_next_read(relay_url):
    # Arrange
    namespace = [*room(), "alice"]
    publisher, track = await publisher_with_track(relay_url, namespace)
    subscriber = await connect(relay_url)
    groups = (await within(subscriber.subscribe(namespace, TRACK))).groups()
    await within(track.write(b"one", new_group=True))
    group = await within(anext(groups))
    reading = CancellableTask(read(group))
    cancelled = reading.cancel_as_it_resumes()

    # Act
    await within(cancelled)
    await within(track.write(b"two"))

    # Assert
    with pytest.raises(asyncio.CancelledError):
        await reading.task
    assert (await within(anext(group))).payload == b"one"
    await close_all(subscriber, publisher)


async def test_a_group_a_cancelled_read_took_goes_to_the_next_groups_call(relay_url):
    # Arrange
    namespace = [*room(), "alice"]
    publisher, track = await publisher_with_track(relay_url, namespace)
    subscriber = await connect(relay_url)
    subscription = await within(subscriber.subscribe(namespace, TRACK))
    reading = CancellableTask(read(subscription.groups()))
    cancelled = reading.cancel_as_it_resumes()

    # Act
    await within(track.write(b"one", new_group=True))
    await within(cancelled)

    # Assert
    with pytest.raises(asyncio.CancelledError):
        await reading.task
    group = await within(anext(subscription.groups()))
    assert (await within(anext(group))).payload == b"one"
    await close_all(subscriber, publisher)


async def test_an_object_a_cancelled_read_of_a_fetch_took_goes_to_the_next_read(relay_url):
    # Arrange
    namespace = [*room(), "alice"]
    sessions, holder_objects, _, group_id = await subscribed_track(relay_url, namespace)
    late = await connect(relay_url)
    whole_group = moq_wasm.Location(group_id, 0)
    fetch = await within(late.fetch(namespace, TRACK, whole_group, whole_group))
    reading = CancellableTask(read(fetch))
    cancelled = reading.cancel_as_it_resumes()

    # Act
    await within(cancelled)

    # Assert
    with pytest.raises(asyncio.CancelledError):
        await reading.task
    assert [obj.payload async for obj in fetch] == [b"o0", b"o1"]
    await close_all(late, *reversed(sessions))


async def reader_after_one_object(subscriber: moq_wasm.Session, track: moq_wasm.TrackWriter, namespace, follow: bool):
    if follow:
        subscribed = asyncio.Event()

        async def on_subscribed() -> None:
            subscribed.set()

        objects = RemoteBroadcast(subscriber, namespace).follow(TRACK, on_subscribed=on_subscribed)
        first = asyncio.ensure_future(anext(objects))
        await within(subscribed.wait())
    else:
        objects = await within(subscriber.subscribe(namespace, TRACK))
        first = asyncio.ensure_future(anext(objects))
    await track.write(b"o0", new_group=True)
    await within(first)
    return objects


async def test_a_task_that_read_an_object_is_not_kept_by_the_open_session_once_it_ended(relay_url):
    # Arrange: a task read an object, and the subscriber's session stays open
    namespace = [*room(), "alice"]
    publisher, track = await publisher_with_track(relay_url, namespace)
    subscriber = await connect(relay_url)
    objects = await within(subscriber.subscribe(namespace, TRACK))
    reading = asyncio.create_task(read(objects))
    await within(track.write(b"one", new_group=True))
    await within(reading)
    task = weakref.ref(reading)

    # Act: once the step that took the task's result, whose handle holds the task, ended
    del reading
    await asyncio.sleep(0)
    gc.collect()

    # Assert
    assert task() is None
    await close_all(subscriber, publisher)


@pytest.mark.parametrize("follow", [False, True], ids=["subscription", "follow"])
async def test_closing_the_session_ends_a_waiting_read_with_session_closed(relay_url, follow):
    # Arrange: the reader waits for its next object
    namespace = [*room(), "alice"]
    publisher, track = await publisher_with_track(relay_url, namespace)
    subscriber = await connect(relay_url)
    objects = await reader_after_one_object(subscriber, track, namespace, follow)
    waiting = asyncio.ensure_future(anext(objects))
    await asyncio.sleep(0.1)

    # Act
    await within(subscriber.close())

    # Assert
    with pytest.raises(moq_wasm.SessionClosed):
        await within(waiting)
    await publisher.close()


async def test_an_object_a_timed_out_read_left_is_not_read_once_the_session_closed(relay_url):
    # Arrange: a read timed out, and the object written after it reached the read it left
    namespace = [*room(), "alice"]
    publisher, track = await publisher_with_track(relay_url, namespace)
    subscriber = await connect(relay_url)
    objects = await within(subscriber.subscribe(namespace, TRACK))
    with pytest.raises(TimeoutError):
        await asyncio.wait_for(anext(objects), 0.1)
    await track.write(b"o0", new_group=True)
    await asyncio.sleep(NOTHING_ARRIVES_SECONDS)

    # Act
    await within(subscriber.close())

    # Assert
    with pytest.raises(moq_wasm.SessionClosed):
        await within(anext(objects))
    await publisher.close()


async def test_the_session_closing_lets_go_of_an_object_a_timed_out_read_left(relay_url):
    # Arrange: a read timed out, and the object written after it reached the read it left
    namespace = [*room(), "alice"]
    publisher, track = await publisher_with_track(relay_url, namespace)
    subscriber = await connect(relay_url)
    objects = await within(subscriber.subscribe(namespace, TRACK))
    with pytest.raises(TimeoutError):
        await asyncio.wait_for(anext(objects), 0.1)
    await track.write(b"o0", new_group=True)
    await asyncio.sleep(NOTHING_ARRIVES_SECONDS)

    # Act
    await within(subscriber.close())
    await asyncio.sleep(0)

    # Assert: no read is needed for the subscription to drop the object
    assert objects._objects._pending is None
    await publisher.close()


async def test_closed_followers_with_cancelled_reads_are_not_kept_by_their_live_session(relay_url):
    # Arrange: followers whose read was cancelled, and an object that reached the read each left
    namespace = [*room(), "alice"]
    publisher = await connect(relay_url)
    names = [f"{TRACK}-{index}" for index in range(16)]
    tracks = [await within(publisher.publish_track(namespace, name, retention_seconds=60)) for name in names]
    await within(publisher.announce(namespace))
    subscriber = await connect(relay_url)
    existing = weakref.WeakSet(o for o in gc.get_objects() if isinstance(o, _Reads))
    broadcast = RemoteBroadcast(subscriber, namespace)
    followers = []
    for name in names:
        subscribed = asyncio.Event()

        async def on_subscribed(subscribed=subscribed) -> None:
            subscribed.set()

        followers.append(broadcast.follow(name, on_subscribed=on_subscribed))
        reading = asyncio.ensure_future(anext(followers[-1]))
        await within(subscribed.wait())
        reading.cancel()
        with contextlib.suppress(asyncio.CancelledError):
            await reading
    for track in tracks:
        await track.write(b"o0", new_group=True)
    await asyncio.sleep(NOTHING_ARRIVES_SECONDS)

    # Act
    while followers:
        await within(followers.pop().aclose())
    gc.collect()
    await asyncio.sleep(0)
    gc.collect()
    retained = len([o for o in gc.get_objects() if isinstance(o, _Reads) and o not in existing])
    await close_all(subscriber, publisher)

    # Assert: the session, while it was open, held none of their reads
    assert retained == 0

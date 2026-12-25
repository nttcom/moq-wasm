import pytest

import moq_wasm
from moq_wasm import ObjectProperty, RangeFilter, RequestError, RequestErrorCode

from tests.relay_sessions import TRACK, close_all, connect, publisher_with_track, room, within

KEYFRAMES = [RangeFilter(on="object_id", ranges=[(0, 0)])]


async def connect_draft23(relay_url: str) -> moq_wasm.Session:
    return await moq_wasm.connect(relay_url, verify_certificate=False, versions=["draft-23"])


async def next_object(subscription) -> moq_wasm.Object:
    return await within(anext(subscription))


async def test_a_filtered_group_ends_without_an_error_and_an_update_replaces_the_filters(draft23_relay_url):
    # Arrange
    namespace = room()
    publisher, track = await publisher_with_track(draft23_relay_url, namespace)
    viewer = await connect_draft23(draft23_relay_url)
    subscription = await viewer.subscribe(namespace, TRACK, range_filters=KEYFRAMES)
    groups = subscription.groups()

    # Act: k1 waits for group 0 to arrive, since two streams can arrive in either order
    await track.write(b"k0", new_group=True)
    await track.write(b"d0")
    group = await within(anext(groups))
    await track.write(b"k1", new_group=True)
    first = [item.payload async for item in group]

    # Assert
    assert first == [b"k0"]
    assert (await next_object(await within(anext(groups)))).payload == b"k1"

    # Act: the new list has no Object ID filter, so that one is removed
    await within(subscription.update_range_filters([RangeFilter(on="priority", ranges=[(0, None)])]))
    await track.write(b"k2", new_group=True)
    await track.write(b"d2")

    # Assert
    group = await within(anext(groups))
    assert [(await next_object(group)).payload for _ in range(2)] == [b"k2", b"d2"]
    await close_all(viewer, publisher)


async def test_a_current_group_and_a_fetch_carry_the_filters(draft23_relay_url):
    # Arrange: a reader without filters shows that the relay holds the group
    namespace = room()
    publisher, track = await publisher_with_track(draft23_relay_url, namespace)
    viewer = await connect_draft23(draft23_relay_url)
    unfiltered = await viewer.subscribe(namespace, TRACK)
    await track.write(b"k0", new_group=True)
    await track.write(b"d0")
    await next_object(unfiltered)
    held = await next_object(unfiltered)

    # Act
    joined_viewer = await connect_draft23(draft23_relay_url)
    joined = await joined_viewer.subscribe_current_group(namespace, TRACK, range_filters=KEYFRAMES)
    await track.write(b"k1", new_group=True)
    whole_group = moq_wasm.Location(held.group_id, 0)
    fetch = await viewer.fetch(namespace, TRACK, whole_group, whole_group, range_filters=KEYFRAMES)

    # Assert
    assert [(await next_object(joined)).payload for _ in range(2)] == [b"k0", b"k1"]
    assert [item.payload async for item in fetch] == [b"k0"]
    await close_all(joined_viewer, viewer, publisher)


async def test_a_draft18_session_refuses_range_filters_with_not_supported(draft23_relay_url):
    # Arrange
    namespace = room()
    publisher, _track = await publisher_with_track(draft23_relay_url, namespace)
    viewer = await connect(draft23_relay_url)
    plain = await viewer.subscribe(namespace, TRACK)

    # Act / Assert
    for refused in (
        viewer.subscribe(namespace, TRACK, range_filters=KEYFRAMES),
        plain.update_range_filters(KEYFRAMES),
    ):
        with pytest.raises(RequestError) as error:
            await within(refused)
        assert error.value.code == RequestErrorCode.NOT_SUPPORTED
    await close_all(viewer, publisher)


@pytest.mark.parametrize(
    "range_filter",
    [
        RangeFilter(on="object_id", ranges=[(5, 3)]),
        RangeFilter(on="object_id", ranges=[]),
        RangeFilter(on="object_id", ranges=[(-1, 0)]),
        RangeFilter(on="object_id", ranges=[(0, 2**64)]),
        RangeFilter(on="object_id", ranges=[(0, 0)], set_id=256),
        RangeFilter(on="group_id", ranges=[(0, 0)]),
        RangeFilter(on=ObjectProperty(0x0B), ranges=[(0, 0)]),
    ],
)
async def test_an_invalid_range_filter_raises_value_error(draft23_relay_url, range_filter):
    # Arrange
    viewer = await connect_draft23(draft23_relay_url)

    # Act / Assert
    with pytest.raises(ValueError, match="invalid range filter"):
        await viewer.subscribe(room(), TRACK, range_filters=[range_filter])
    await close_all(viewer)

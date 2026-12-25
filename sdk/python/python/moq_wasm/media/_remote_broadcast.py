import asyncio
import json
import logging
import weakref
from collections import deque
from collections.abc import Awaitable, Callable
from functools import partial

from moq_wasm._e2ee import KeyRing, validate_key_ring
from moq_wasm._following import Following
from moq_wasm._native import Object
from moq_wasm._once import retrieve, wait_through_cancellation
from moq_wasm._session import NamespaceWatch, Session, _subscription_key
from moq_wasm._subscription import Subscription
from moq_wasm.media._catalog import CATALOG_TRACK_NAME, Catalog
from moq_wasm.media._event_timeline import EventRecord

logger = logging.getLogger("moq_wasm")

RESUBSCRIBE_DELAY_SECONDS = 1.0
DEFAULT_DELIVERY_TIMEOUT_SECONDS = 2.0


class _Owned:
    def __init__(self, session: Session, subscription: Subscription | None = None):
        self._loop = session._done.get_loop()
        self.subscribing: asyncio.Future[Subscription] | None = None
        self.subscription = subscription

    def subscribe(self, request: Callable[[], Awaitable[Subscription]]) -> asyncio.Future[Subscription]:
        if self.subscribing is None:
            self.subscribing = asyncio.ensure_future(request())
            self.subscribing.add_done_callback(retrieve)
        return self.subscribing

    def take(self) -> Subscription:
        assert self.subscribing is not None and self.subscribing.done(), "the SUBSCRIBE was answered"
        subscribing, self.subscribing = self.subscribing, None
        return subscribing.result()

    async def release(self) -> None:
        subscribing, self.subscribing = self.subscribing, None
        if subscribing is not None:
            subscribing.cancel()
            await asyncio.wait([subscribing])
            if not subscribing.cancelled() and subscribing.exception() is None:
                await _unsubscribe(subscribing.result())
        if self.subscription is not None:
            await _unsubscribe(self.subscription)

    def abandon(self) -> None:
        try:
            self._loop.call_soon_threadsafe(self._abandon)
        except RuntimeError:
            pass

    def _abandon(self) -> None:
        if self.subscribing is not None:
            if not self.subscribing.done():
                self.subscribing.cancel()
            elif not self.subscribing.cancelled() and self.subscribing.exception() is None:
                self.subscribing.result().close()
        if self.subscription is not None:
            self.subscription.close()


async def _subscribe(
    session: Session, subscribe: Callable[[list[str], str], Awaitable[Subscription]], namespace: list[str], name: str
) -> Subscription:
    try:
        return await subscribe(namespace, name)
    except asyncio.CancelledError:
        await wait_through_cancellation(list(session._releasing(_subscription_key(namespace, name))))
        raise


class _Objects(Following[Object]):
    def __init__(self, subscription: Subscription, name: str, namespace: list[str], end_of_group: bool):
        super().__init__(f"track {name}")
        self._subscription = subscription
        self._objects = subscription.with_end_of_group() if end_of_group else subscription
        self._name = name
        self._namespace = namespace
        self._owned = _Owned(subscription._session, subscription)
        weakref.finalize(self, self._owned.abandon)

    async def _next(self) -> Object:
        try:
            return await anext(self._objects)
        except StopAsyncIteration:
            logger.info("track %s of %s ended", self._name, self._namespace)
            raise
        except RuntimeError as error:
            logger.info("track %s of %s ended: %s", self._name, self._namespace, error)
            raise StopAsyncIteration from None

    async def _release(self) -> None:
        await self._owned.release()


class _Subscriptions(Following[Following[Object]]):
    def __init__(
        self,
        session: Session,
        namespace: list[str],
        name: str,
        on_subscribed: Callable[[], Awaitable[None]] | None,
        from_group_start: bool,
        priority: int | None,
        delivery_timeout: float | None,
        end_of_group: bool,
        keys: KeyRing | None = None,
    ):
        super().__init__(f"the subscriptions to {name}")
        self._end_of_group = end_of_group
        self._session = session
        self._namespace = namespace
        self._name = name
        self._on_subscribed = on_subscribed
        self._request = partial(
            session.subscribe_current_group if from_group_start else session.subscribe,
            priority=priority,
            delivery_timeout=delivery_timeout,
            keys=keys,
        )
        self._owned = _Owned(session)
        self._accepted: _Objects | None = None
        self._yielded: _Objects | None = None
        self._resubscribe_at: float | None = None
        weakref.finalize(self, self._owned.abandon)

    async def _next(self) -> Following[Object]:
        loop = asyncio.get_running_loop()
        while self._accepted is None:
            if self._yielded is not None:
                closing = self._yielded._start_closing()
                await asyncio.wait([closing])
                self._yielded = None
                self._resubscribe_at = loop.time() + RESUBSCRIBE_DELAY_SECONDS
                closing.result()
            if self._resubscribe_at is not None:
                await asyncio.sleep(self._resubscribe_at - loop.time())
                self._resubscribe_at = None
            subscribing = self._owned.subscribe(
                lambda: _subscribe(self._session, self._request, self._namespace, self._name)
            )
            await asyncio.wait([subscribing])
            try:
                subscription = self._owned.take()
            except RuntimeError as error:
                logger.info("track %s of %s ended: %s", self._name, self._namespace, error)
                self._resubscribe_at = loop.time() + RESUBSCRIBE_DELAY_SECONDS
                continue
            self._accepted = _Objects(subscription, self._name, self._namespace, self._end_of_group)
            if self._on_subscribed is not None:
                await self._on_subscribed()
        self._yielded, self._accepted = self._accepted, None
        return self._yielded

    async def _release(self) -> None:
        await self._owned.release()
        closings = [objects._start_closing() for objects in (self._accepted, self._yielded) if objects is not None]
        if closings:
            await asyncio.wait(closings)
        for closing in closings:
            closing.result()


class _Follow(Following[Object]):
    def __init__(self, subscriptions: _Subscriptions, name: str):
        super().__init__(f"track {name}")
        self._subscriptions = subscriptions
        self._objects: Following[Object] | None = None

    async def _next(self) -> Object:
        while True:
            if self._objects is None:
                self._objects = await anext(self._subscriptions)
                if self._closing.started:
                    raise StopAsyncIteration
            try:
                return await anext(self._objects)
            except StopAsyncIteration:
                self._objects = None

    async def _release(self) -> None:
        await self._subscriptions.aclose()


class _EventRecords(Following[EventRecord]):
    def __init__(self, subscriptions: _Subscriptions, name: str, namespace: list[str]):
        super().__init__(f"the event timeline {name}")
        self._subscriptions = subscriptions
        self._name = name
        self._namespace = namespace
        self._objects: Following[Object] | None = None
        self._read_up_to: tuple[int, int] | None = None
        self._resumed_after: tuple[int, int] | None = None
        self._records: deque[EventRecord] = deque()

    async def _next(self) -> EventRecord:
        while not self._records:
            if self._objects is None:
                self._objects = await anext(self._subscriptions)
                self._resumed_after = self._read_up_to
            try:
                track_object = await anext(self._objects)
            except StopAsyncIteration:
                self._objects = None
                continue
            location = (track_object.group_id, track_object.object_id)
            if not track_object.payload or (self._resumed_after is not None and location <= self._resumed_after):
                continue
            self._read_up_to = max(location, self._read_up_to or location)
            self._records.extend(_decode_records(track_object.payload, self._name, self._namespace))
        return self._records.popleft()

    async def _release(self) -> None:
        await self._subscriptions.aclose()


def _decode_records(payload: bytes, name: str, namespace: list[str]) -> list[EventRecord]:
    try:
        records = json.loads(payload)
    except ValueError as error:
        logger.warning("event timeline object of %s in %s ignored: %s", name, namespace, error)
        return []
    if not isinstance(records, list) or not all(isinstance(record, dict) for record in records):
        logger.warning("event timeline object of %s in %s ignored: not a list of records", name, namespace)
        return []
    return records


class UnreadableCatalog(RuntimeError):
    """A catalog `Catalog.parse` refuses."""


class _Catalogs(Following[Catalog]):
    def __init__(self, broadcast: "RemoteBroadcast"):
        super().__init__("the catalogs")
        self._broadcast = broadcast
        self._owned = _Owned(broadcast._session)
        weakref.finalize(self, self._owned.abandon)

    async def _next(self) -> Catalog:
        broadcast = self._broadcast
        session = broadcast._session
        if self._owned.subscription is None:
            subscribing = self._owned.subscribe(
                lambda: _subscribe(
                    session,
                    partial(session.subscribe_current_group, keys=broadcast._keys),
                    broadcast.namespace,
                    CATALOG_TRACK_NAME,
                )
            )
            await asyncio.wait([subscribing])
            self._owned.subscription = self._owned.take()
        while True:
            catalog_object = await anext(self._owned.subscription)
            newest_group = broadcast._newest_catalog_group
            if newest_group is not None and catalog_object.group_id < newest_group:
                logger.debug("catalog of %s in older group %d ignored", broadcast.namespace, catalog_object.group_id)
                continue
            try:
                catalog = Catalog.parse(catalog_object.payload)
            except ValueError as error:
                raise UnreadableCatalog(f"cannot read the catalog of {broadcast.namespace}: {error}") from error
            broadcast._newest_catalog_group = catalog_object.group_id
            return catalog

    async def _release(self) -> None:
        await self._owned.release()


class RemoteBroadcast:
    """A remote publisher's broadcast. In `watch_broadcasts`, withdrawal cancels the handler (ending its
    `catalogs()`, `follow()`, and `event_timeline()` iterators); republishing yields a new `RemoteBroadcast`."""

    def __init__(self, session: Session, namespace: list[str], *, keys: KeyRing | None = None):
        validate_key_ring(session, keys)
        self.namespace = list(namespace)
        self._session = session
        self._keys = keys
        self._newest_catalog_group: int | None = None

    def catalogs(self) -> Following[Catalog]:
        """Yield parsed MSF catalogs starting from the relay's current group (joining `FETCH`).

        Groups older than the newest catalog yielded by this or an earlier call on the broadcast are skipped
        (draft-ietf-moq-msf-02 §5). Ends with the track; raises `RuntimeError` if `SUBSCRIBE` fails, or with the
        reason on a catalog `Catalog.parse` refuses. Use with `contextlib.aclosing`.
        """
        return _Catalogs(self)

    def follow(
        self,
        name: str,
        *,
        namespace: list[str] | None = None,
        on_subscribed: Callable[[], Awaitable[None]] | None = None,
        delivery_timeout: float | None = DEFAULT_DELIVERY_TIMEOUT_SECONDS,
        end_of_group: bool = False,
    ) -> Following[Object]:
        """Yield objects from track `name` (defaulting to this broadcast's namespace), retrying 1 s after track end or failure.

        - `on_subscribed`: awaited after each accepted `SUBSCRIBE`.
        - `delivery_timeout`: seconds before the relay drops stale groups (`None` for lossless tracks like chat).
        - `end_of_group`: also yield each End of Group status object (`status` 3, empty payload), on
          which `decode_pictures` flushes the group's decoder.

        Ends only on `SessionEnded` or an error from `on_subscribed`. Use `subscriptions()` if you need
        to detect subscription boundaries; use with `contextlib.aclosing`.
        """
        subscriptions = self._subscriptions(name, namespace, on_subscribed, False, None, delivery_timeout, end_of_group)
        return _Follow(subscriptions, name)

    def subscriptions(
        self,
        name: str,
        *,
        namespace: list[str] | None = None,
        on_subscribed: Callable[[], Awaitable[None]] | None = None,
        from_group_start: bool = False,
        delivery_timeout: float | None = DEFAULT_DELIVERY_TIMEOUT_SECONDS,
        end_of_group: bool = False,
    ) -> Following[Following[Object]]:
        """Like `follow()`, but yields one inner `Following[Object]` per subscription so stateful readers
        (such as video decoders) can reset when a publisher restarts.

        Advancing to the next subscription or closing unsubscribes the previous one; each yielded inner iterator
        owns its subscription (staying subscribed until closed or dropped even if the outer iterator is dropped).
        Cancelling a read does not end either iterator; cancelling during `on_subscribed` leaves the accepted
        subscription for the next read without re-running `on_subscribed`. Read each inside `contextlib.aclosing`.
        With `from_group_start=True`, joins via `subscribe_current_group` (joining `FETCH`) to start at the
        current group's keyframe and Video Config.
        """
        return self._subscriptions(
            name, namespace, on_subscribed, from_group_start, None, delivery_timeout, end_of_group
        )

    def event_timeline(
        self, name: str, *, priority: int | None = None, delivery_timeout: float | None = None
    ) -> Following[EventRecord]:
        """Yield records from an MSF event timeline track (draft-ietf-moq-msf-02 §8), starting via joining `FETCH`.

        Deduplicates records across resubscribes and skips malformed JSON objects.
        `priority` defaults to 128; `delivery_timeout=None` is lossless. Use with `contextlib.aclosing`.
        """
        subscriptions = self._subscriptions(name, None, None, True, priority, delivery_timeout, False)
        return _EventRecords(subscriptions, name, list(self.namespace))

    def _subscriptions(
        self,
        name: str,
        namespace: list[str] | None,
        on_subscribed: Callable[[], Awaitable[None]] | None,
        from_group_start: bool,
        priority: int | None,
        delivery_timeout: float | None,
        end_of_group: bool,
    ) -> _Subscriptions:
        namespace = list(self.namespace if namespace is None else namespace)
        return _Subscriptions(
            self._session,
            namespace,
            name,
            on_subscribed,
            from_group_start,
            priority,
            delivery_timeout,
            end_of_group,
            self._keys,
        )


async def _unsubscribe(subscription: Subscription) -> None:
    closing = subscription.close()
    try:
        await wait_through_cancellation([closing])
    finally:
        failure = closing.exception()
    if isinstance(failure, RuntimeError):
        logger.debug("UNSUBSCRIBE failed: %s", failure)
    elif failure is not None:
        raise failure


async def watch_broadcasts(
    session: Session,
    prefix: list[str],
    handler: Callable[[RemoteBroadcast], Awaitable[None]],
    *,
    filter: Callable[[list[str]], bool] | None = None,
    empty_timeout: float | None = None,
    keys: KeyRing | None = None,
) -> None:
    """Run `handler(RemoteBroadcast)` as a task for each remote namespace under `prefix` accepted by `filter`
    (including namespaces already published before the call, skipping this session's own).

    Cancels a handler on withdrawal, waits for teardown before restarting if republished, and logs handler
    exceptions. Raises `SessionEnded` if the session ends, returns if `empty_timeout` elapses with no active
    broadcasts, and raises `RuntimeError` if `SUBSCRIBE_NAMESPACE` fails.
    """
    validate_key_ring(session, keys)
    watch = await session.watch_namespaces(prefix)
    await follow_watch(session, watch, handler, filter=filter, empty_timeout=empty_timeout, keys=keys)


async def follow_watch(
    session: Session,
    watch: NamespaceWatch,
    handler: Callable[[RemoteBroadcast], Awaitable[None]],
    *,
    filter: Callable[[list[str]], bool] | None = None,
    empty_timeout: float | None = None,
    keys: KeyRing | None = None,
) -> None:
    validate_key_ring(session, keys)
    running: dict[tuple[str, ...], asyncio.Task] = {}
    leaving: dict[tuple[str, ...], asyncio.Task] = {}
    loop = asyncio.get_running_loop()
    empty_until = None if empty_timeout is None else loop.time() + empty_timeout
    try:
        while True:
            try:
                async with asyncio.timeout_at(None if running else empty_until):
                    event = await anext(watch)
            except TimeoutError:
                return
            except StopAsyncIteration:
                session._raise_if_ended()
                return
            key = tuple(event.namespace)
            if event.active:
                if session._publishes(event.namespace) or (filter is not None and not filter(event.namespace)):
                    continue
                previous = running.pop(key, None)
                if previous is not None:
                    previous.cancel()
                else:
                    previous = leaving.pop(key, None)
                broadcast = RemoteBroadcast(session, event.namespace, keys=keys)
                running[key] = asyncio.create_task(_run(handler, broadcast, previous))
                # A cancelled handler's traceback keeps its locals, as its pipeline: kept here
                # until the next event, they would outlive it.
                previous = None
            else:
                previous = running.pop(key, None)
                if previous is None:
                    continue
                previous.cancel()
                if not previous.done():
                    leaving[key] = previous
                    previous.add_done_callback(partial(_forget, leaving, key))
                previous = None
                if not running and empty_timeout is not None:
                    empty_until = loop.time() + empty_timeout
    finally:
        for task in running.values():
            task.cancel()
        try:
            await wait_through_cancellation([*running.values(), *leaving.values()])
        finally:
            await watch.close()


def _forget(tasks: dict[tuple[str, ...], asyncio.Task], key: tuple[str, ...], task: asyncio.Task) -> None:
    if tasks.get(key) is task:
        del tasks[key]


async def _run(
    handler: Callable[[RemoteBroadcast], Awaitable[None]],
    broadcast: RemoteBroadcast,
    previous: asyncio.Task | None,
) -> None:
    if previous is not None:
        await wait_through_cancellation([previous])
        # Its traceback keeps its handler's locals, and the handler it waited for in turn.
        previous = None
    try:
        await handler(broadcast)
    except Exception:
        logger.exception("handler of %s failed", broadcast.namespace)

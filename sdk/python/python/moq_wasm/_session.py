import asyncio
import functools
import logging
import weakref
from collections import deque
from collections.abc import AsyncIterator, Awaitable, Callable, Coroutine, Generator, Hashable, Sequence
from dataclasses import dataclass
from typing import Any, Literal, TypeVar

from moq_wasm import _native
from moq_wasm._e2ee import KeyRing, key_handle
from moq_wasm._ended import Ended, copied
from moq_wasm._errors import SessionEnded
from moq_wasm._once import Once, retrieve, wait_through_cancellation
from moq_wasm._range_filter import RangeFilter
from moq_wasm._subscription import Fetch, Subscription
from moq_wasm._token import RefreshToken, TokenKeeper, read_claims
from moq_wasm._wait import wait

logger = logging.getLogger("moq_wasm")

T = TypeVar("T")
H = TypeVar("H")
DEFAULT_RETENTION_SECONDS = 60.0
DEFAULT_PRIORITY = 128
Dial = Callable[[str | None], Awaitable[_native.Session]]


class SessionClosed(SessionEnded):
    """Raised by `Session.run` and subsequent requests after `close()` was called."""


class ConnectionLost(SessionEnded):
    """Raised by `Session.run`, `Session.closed`, and subsequent requests when the relay connection ended
    (other than by `close()`) and could not be restored within 60 s, closed with a non-`EXPIRED_AUTH_TOKEN`
    code, or expired without `refresh_token`."""

    def __init__(self, message: str, close_info: _native.CloseInfo):
        super().__init__(message)
        self.close_info = close_info


@dataclass(frozen=True)
class NamespaceEvent:
    namespace: list[str]
    active: bool
    """False once the namespace was withdrawn (PUBLISH_NAMESPACE_DONE)."""


class NamespaceWatch(AsyncIterator[NamespaceEvent]):
    """The namespaces published and withdrawn under a prefix, until `close()` or the session
    ends. A namespace that changed again before it was read is reported once, in its latest
    state. One read at a time: a read while another waits raises RuntimeError."""

    def __init__(self, session: "Session", prefix: list[str], events: _native.NamespaceWatch):
        self.prefix = prefix
        self._session = session
        self._events = events
        self._ended = asyncio.Event()
        self._next: asyncio.Future | None = None
        self._reading = False
        self._closing: Once[None] = Once()

    def __aiter__(self) -> "NamespaceWatch":
        return self

    async def __anext__(self) -> NamespaceEvent:
        if self._reading:
            raise RuntimeError(f"the watch of {self.prefix} is already being read")
        self._reading = True
        try:
            return await self._read()
        finally:
            self._reading = False

    async def _read(self) -> NamespaceEvent:
        if self._ended.is_set():
            raise StopAsyncIteration
        if self._next is None:
            self._next = asyncio.ensure_future(anext(self._events))
        ended = asyncio.ensure_future(self._ended.wait())
        try:
            await wait([self._next, ended], return_when=asyncio.FIRST_COMPLETED)
        finally:
            ended.cancel()
        if self._ended.is_set():
            raise StopAsyncIteration
        event, self._next = self._next, None
        try:
            native_event = event.result()
        except StopAsyncIteration:
            self._ended.set()
            raise
        return NamespaceEvent(native_event.namespace, native_event.active)

    async def close(self) -> None:
        """UNSUBSCRIBE_NAMESPACE, so the session may watch the prefix again; ends the iteration.
        Every call returns once the UNSUBSCRIBE_NAMESPACE was sent, even after one was cancelled."""
        if not self._closing.started:
            self._end()
            self._session._forget_end(self._end)
        await self._closing.run(self._unsubscribe)

    async def _unsubscribe(self) -> None:
        if not self._session._done.done():
            await self._events.close()

    def _end(self, _: BaseException | None = None) -> None:
        self._ended.set()
        if self._next is not None:
            self._next.cancel()


class TrackWriter:
    """Publishes objects to a single track (no LOC extension headers).

    Writes are serialized in call order; an in-flight native send finishes even if its caller is cancelled.
    Objects written before registration completes are dropped.
    Ends permanently on `close()`, session end, track registration failure, its broadcast's namespace publish
    failure, or failure/cancellation of its opening write once registered (e.g. an event timeline). Thereafter,
    pending and future writes raise the ending error immediately before any native call (`RuntimeError` after
    `close()`). Only one active writer may own a track at a time.
    """

    def __init__(
        self,
        session: "Session",
        namespace: list[str],
        name: str,
        retention_seconds: float,
        *,
        publish: bool = False,
        datagram: bool = False,
        priority: int = DEFAULT_PRIORITY,
    ):
        self._namespace = tuple(namespace)
        self._name = name
        self.retention_seconds = retention_seconds
        self.publish = publish
        self.datagram = datagram
        self.priority = priority
        self._session = session
        self._writer: _native.TrackWriter | None = None
        self._registered = asyncio.Event()
        self._ended = Ended()
        self._ending: Once[None] = Once()
        self._subscriber: asyncio.Future[bool] | None = None
        self._awaiting_subscriber = False
        self._not_registering = asyncio.Event()
        self._not_registering.set()
        self._on_bound: Callable[[], Awaitable[None]] | None = None
        self._on_closed: list[Callable[[], None]] = []
        self._turns: deque[asyncio.Future[None]] = deque()
        self._sent: asyncio.Future[int | None] | None = None
        self._broadcast: _native.MediaBroadcast | None = None

    @property
    def namespace(self) -> list[str]:
        """A copy: changing it changes nothing the writer does."""
        return list(self._namespace)

    @property
    def name(self) -> str:
        return self._name

    async def write(
        self,
        payload: bytes,
        *,
        new_group: bool = False,
        extension_headers: list[tuple[int, int | bytes]] | None = None,
    ) -> int | None:
        """`_native.TrackWriter.write` once the writes made before were sent; None for an object
        dropped before the track is registered. Raises what ended the writer once it ended, even
        when it ends while the write waits."""
        return await self._send(
            lambda writer: writer.write(payload, new_group=new_group, extension_headers=extension_headers)
        )

    async def write_group(self, payload: bytes) -> int | None:
        """`_native.TrackWriter.write_group` once the writes made before were sent; raises and
        drops as `write`."""
        return await self._send(lambda writer: writer.write_group(payload))

    async def _send(self, send: Callable[[_native.TrackWriter], Awaitable[int | None]]) -> int | None:
        self._raise_if_ended()
        turn = await self._take_turn()
        try:
            if self._sent is not None:
                await self._ended.until(self._sent)
            self._raise_if_ended()
            if (writer := self._writer) is None:
                return None
            self._sent = asyncio.ensure_future(send(writer))
            self._sent.add_done_callback(retrieve)
            return await asyncio.shield(self._sent)
        finally:
            self._leave_turn(turn)

    async def _take_turn(self) -> asyncio.Future[None]:
        turn = asyncio.get_running_loop().create_future()
        if not self._turns:
            turn.set_result(None)
        self._turns.append(turn)
        if turn.done():
            return turn
        try:
            await self._ended.until(turn)
            self._raise_if_ended()
        except BaseException:
            self._leave_turn(turn)
            raise
        return turn

    def _leave_turn(self, turn: asyncio.Future[None]) -> None:
        given = self._turns[0] is turn
        self._turns.remove(turn)
        if given and self._turns:
            self._turns[0].set_result(None)

    async def next_subscriber(self) -> bool:
        """`_native.TrackWriter.next_subscriber`; False once the writer ended, as by `close()`,
        leaving its broadcast or the session ending, and for a track that will not be registered,
        a waiting call included. One caller at a time: a call while another waits raises
        RuntimeError, and a subscriber that came as its caller was cancelled goes to the next
        call."""
        if self._awaiting_subscriber:
            raise RuntimeError(f"next_subscriber of track {self.name} is already awaited")
        self._awaiting_subscriber = True
        try:
            return await self._take_subscriber()
        finally:
            self._awaiting_subscriber = False

    async def _take_subscriber(self) -> bool:
        await self._registered_or_ended()
        if self._ended.ended or self._writer is None:
            return False
        if self._subscriber is None:
            self._subscriber = asyncio.ensure_future(self._writer.next_subscriber())
            self._subscriber.add_done_callback(retrieve)
        subscribed = self._subscriber
        await self._ended.until(subscribed)
        if self._ended.ended or subscribed.cancelled():
            return False
        self._subscriber = None
        return subscribed.result()

    async def registered(self) -> None:
        """Waits until the track is registered. Raises what ended the writer once it ended, as
        what failed the registration does, such as a `RequestError` for a refused PUBLISH, or a
        RuntimeError for a track that will not be registered, as one of a broadcast left first."""
        await self._registered_or_ended()
        self._raise_if_ended()

    async def _registered_or_ended(self) -> None:
        registered = asyncio.ensure_future(self._registered.wait())
        try:
            await self._ended.until(registered)
        finally:
            registered.cancel()

    async def close(self) -> None:
        """Ends the subscriptions to the track with PUBLISH_DONE and stops writing to it. The
        session keeps the track's numbering and cache, so a later `publish_track` of the same track
        continues them. Writing raises at once; every call returns once the PUBLISH_DONE was sent,
        even after one was cancelled."""
        await self._close(RuntimeError(f"track {self.name} of {self.namespace} was closed"))

    def _close(self, error: BaseException) -> asyncio.Future[None]:
        self._end_with(error)
        return self._ending.start(self._end)

    async def _end(self) -> None:
        try:
            await self._not_registering.wait()
            if self._sent is not None:
                await asyncio.wait([self._sent])
            if self._writer is not None and not self._session._done.done():
                await self._session._native.end_track(list(self._namespace), self._name)
        finally:
            self._session._release_track(self)
            for closed in self._on_closed:
                closed()

    def _raise_if_ended(self) -> None:
        if self._ended.ended:
            raise self._ended.error()

    async def _bind(self, writer: _native.TrackWriter) -> None:
        self._writer = writer
        if self._ending.started:
            return
        self._registered.set()
        if self._on_bound is not None:
            await self._open(self._on_bound)

    def _when_bound(self, opening: Callable[[], Awaitable[None]]) -> None:
        if not self._registered.is_set():
            self._on_bound = opening
            return
        asyncio.ensure_future(self._open(opening)).add_done_callback(retrieve)

    async def _open(self, opening: Callable[[], Awaitable[None]]) -> None:
        try:
            await opening()
        except BaseException as error:
            closed = RuntimeError(f"track {self.name} of {self.namespace} was closed")
            self._close(error if isinstance(error, Exception) else closed)
            raise

    def _end_with_session(self) -> None:
        self._session._on_end(self._end_with)

    def _end_with(self, error: BaseException, *, raised: Callable[[], None] | None = None) -> None:
        self._ended.end(error, raised=raised)
        self._session._forget_end(self._end_with)
        if self._subscriber is not None:
            self._subscriber.cancel()
            self._subscriber = None

    def _abandon(self, failure: Exception | None = None) -> None:
        self._end_with(failure or RuntimeError(f"track {self.name} of {self.namespace} was not registered"))


class Announcement:
    """A namespace the session publishes until `close()`."""

    def __init__(
        self, session: "Session", namespace: list[str], *, owns: bool, withdraw: Callable[[], Awaitable[None]]
    ):
        self._namespace = tuple(namespace)
        self._session = session
        self._owns = owns
        self._withdraw = withdraw
        self._closing: Once[None] = Once()

    @property
    def namespace(self) -> list[str]:
        """A copy: changing it changes nothing the announcement does."""
        return list(self._namespace)

    async def close(self) -> None:
        """PUBLISH_NAMESPACE_DONE; the session stops publishing the namespace. Does nothing once the
        namespace was withdrawn, even when the session publishes it again since. Every call returns
        once the PUBLISH_NAMESPACE_DONE was sent, even after one was cancelled."""
        await self._closing.run(lambda: self._session._unannounce(self))


class Session:
    """A relay session. Its native session follows GOAWAY and replaces a lost connection for up to
    60 s, carrying its subscriptions, namespaces and namespace subscriptions over
    (docs/architecture/moqt/session-migration.md); when it cannot, the session ends with
    `ConnectionLost`."""

    def __init__(self, native: _native.Session, keeper: TokenKeeper | None):
        self._native = native
        self._keeper = keeper
        self._published: dict[tuple[str, ...], Announcement] = {}
        self._tracks: dict[tuple[tuple[str, ...], str], object] = {}
        self._registrations: dict[tuple[tuple[str, ...], str], _Registration] = {}
        self._owned: set[tuple[str, ...]] = set()
        self._enders: set[Callable[[BaseException], None]] = set()
        self._held_enders: weakref.WeakKeyDictionary[Any, Callable[[Any, BaseException], None]] = (
            weakref.WeakKeyDictionary()
        )
        self._releases: dict[asyncio.Task, Hashable] = {}
        self._done: asyncio.Future[None] = asyncio.get_running_loop().create_future()
        self._closing: Once[None] = Once()
        self._joined: list[asyncio.Task] = []
        self._tasks = [asyncio.create_task(self._watch_connection())]
        if keeper is not None:
            self._tasks.append(asyncio.create_task(self._keep_token_fresh(keeper)))

    async def subscribe(
        self,
        namespace: list[str],
        name: str,
        *,
        filter: Literal["largest_object", "next_group_start"] = "largest_object",
        forward: bool = True,
        priority: int | None = None,
        delivery_timeout: float | None = None,
        rendezvous_timeout: float | None = None,
        group_order: Literal["ascending", "descending"] = "ascending",
        keys: KeyRing | None = None,
        range_filters: Sequence[RangeFilter] = (),
    ) -> Subscription:
        """SUBSCRIBE (`_native.Session.subscribe`): by default only the objects published after
        it. Cancelled before it returns, it unsubscribes once the relay answered."""
        namespace = list(namespace)
        native_keys = key_handle(keys)
        range_filters = list(range_filters)
        return await self._subscription(
            namespace,
            name,
            lambda native: native.subscribe(
                namespace,
                name,
                filter=filter,
                forward=forward,
                priority=priority,
                delivery_timeout=delivery_timeout,
                rendezvous_timeout=rendezvous_timeout,
                group_order=group_order,
                keys=native_keys,
                range_filters=range_filters,
            ),
        )

    async def subscribe_group_start(
        self,
        namespace: list[str],
        name: str,
        new_group_after: int,
        *,
        priority: int | None = None,
        delivery_timeout: float | None = None,
        rendezvous_timeout: float | None = None,
        group_order: Literal["ascending", "descending"] = "ascending",
        keys: KeyRing | None = None,
        range_filters: Sequence[RangeFilter] = (),
    ) -> Subscription:
        """Subscribes from the first object of a group (`_native.Session.subscribe_group_start`);
        cancelled as `subscribe`. It is read by object only."""
        namespace = list(namespace)
        native_keys = key_handle(keys)
        range_filters = list(range_filters)
        return await self._subscription(
            namespace,
            name,
            lambda native: native.subscribe_group_start(
                namespace,
                name,
                new_group_after,
                priority=priority,
                delivery_timeout=delivery_timeout,
                rendezvous_timeout=rendezvous_timeout,
                group_order=group_order,
                keys=native_keys,
                range_filters=range_filters,
            ),
        )

    async def fetch(
        self,
        namespace: list[str],
        name: str,
        start: _native.Location,
        end: _native.Location,
        *,
        keys: KeyRing | None = None,
        range_filters: Sequence[RangeFilter] = (),
    ) -> Fetch:
        """A Standalone FETCH (`_native.Session.fetch`)."""
        native_keys = key_handle(keys)
        fetch = await self._connected().fetch(
            namespace, name, start, end, keys=native_keys, range_filters=list(range_filters)
        )
        return Fetch(fetch, self)

    async def track_status(self, namespace: list[str], name: str) -> _native.Location | None:
        """TRACK_STATUS (`_native.Session.track_status`)."""
        return await self._connected().track_status(namespace, name)

    async def subscribe_current_group(
        self,
        namespace: list[str],
        name: str,
        *,
        priority: int | None = None,
        delivery_timeout: float | None = None,
        rendezvous_timeout: float | None = None,
        group_order: Literal["ascending", "descending"] = "ascending",
        keys: KeyRing | None = None,
        range_filters: Sequence[RangeFilter] = (),
    ) -> Subscription:
        """The objects of the group the relay holds come first (a joining FETCH), then the live
        ones (`_native.Session.subscribe_current_group`); cancelled as `subscribe`. It is read by
        object only."""
        namespace = list(namespace)
        native_keys = key_handle(keys)
        range_filters = list(range_filters)
        return await self._subscription(
            namespace,
            name,
            lambda native: native.subscribe_current_group(
                namespace,
                name,
                priority=priority,
                delivery_timeout=delivery_timeout,
                rendezvous_timeout=rendezvous_timeout,
                group_order=group_order,
                keys=native_keys,
                range_filters=range_filters,
            ),
        )

    async def _subscription(
        self,
        namespace: list[str],
        name: str,
        request: Callable[[_native.Session], Awaitable[_native.Subscription]],
    ) -> Subscription:
        native = await self._acquire(
            _subscription_key(namespace, name),
            lambda: request(self._connected()),
            lambda subscription: subscription.close(),
        )
        return Subscription(native, self)

    async def watch_namespaces(self, prefix: list[str]) -> NamespaceWatch:
        """Raises `RequestError` when the relay refuses the SUBSCRIBE_NAMESPACE. Cancelled before
        it returns, it unsubscribes once the relay answered, and a later watch of the prefix waits
        for that."""
        prefix = list(prefix)
        native = await self._acquire(
            ("prefix", tuple(prefix)),
            lambda: self._connected().watch_namespaces(prefix),
            lambda events: events.close(),
        )
        watch = NamespaceWatch(self, prefix, native)
        self._on_end(watch._end)
        return watch

    async def announce(self, namespace: list[str]) -> Announcement:
        """PUBLISH_NAMESPACE. Raises `RequestError` when the relay refuses it, and RuntimeError while
        another announcement or broadcast of the session publishes the namespace, until it finished
        withdrawing it. Cancelled before it returns, it withdraws the namespace once the relay
        answered, and a later announcement of the namespace waits for that."""
        namespace = list(namespace)
        self._raise_if_ended()
        self._own(namespace)
        try:
            return await self._announce(namespace, lambda native: native.announce(namespace), owns=True)
        except BaseException:
            self._disown(namespace)
            raise

    def _own(self, namespace: list[str]) -> None:
        key = tuple(namespace)
        if key in self._owned:
            raise RuntimeError(f"the session already publishes {namespace}")
        self._owned.add(key)

    def _disown(self, namespace: list[str]) -> None:
        self._owned.discard(tuple(namespace))

    async def _announce(
        self,
        namespace: list[str],
        request: Callable[[_native.Session], Awaitable[None]],
        *,
        owns: bool,
        withdraw: Callable[[], Awaitable[None]] | None = None,
    ) -> Announcement:
        """`withdraw` sends PUBLISH_NAMESPACE_DONE, `_native.Session.unannounce` when absent."""
        withdrawn = list(namespace)
        withdraw = withdraw or (lambda: self._native.unannounce(withdrawn))
        await self._acquire(_namespace_key(namespace), lambda: request(self._connected()), lambda _: withdraw())
        announcement = Announcement(self, namespace, owns=owns, withdraw=withdraw)
        self._published[tuple(namespace)] = announcement
        return announcement

    async def _acquire(
        self, key: Hashable, request: Callable[[], Awaitable[T]], release: Callable[[T], Awaitable[None]]
    ) -> T:
        await self._released(key)
        acquiring = asyncio.ensure_future(request())
        acquiring.add_done_callback(retrieve)
        try:
            await asyncio.wait([acquiring])
        except asyncio.CancelledError:
            self._release_later(key, self._release(acquiring, release))
            raise
        return acquiring.result()

    def _release_later(self, key: Hashable, releasing: Coroutine[Any, Any, None]) -> None:
        task = asyncio.create_task(releasing)
        self._releases[task] = key
        task.add_done_callback(self._releases.pop)

    async def _release(self, acquiring: asyncio.Future[T], release: Callable[[T], Awaitable[None]]) -> None:
        await asyncio.wait([acquiring])
        if acquiring.cancelled() or acquiring.exception() is not None or self._done.done():
            return
        try:
            await release(acquiring.result())
        except Exception as error:
            logger.debug("releasing what a cancelled request acquired failed: %r", error)

    async def _released(self, key: Hashable) -> None:
        if releasing := self._releasing(key):
            await asyncio.wait(releasing)

    def _releasing(self, key: Hashable) -> set[asyncio.Task]:
        return {task for task, released in self._releases.items() if released == key}

    async def publish_track(
        self,
        namespace: list[str],
        name: str,
        *,
        retention_seconds: float = DEFAULT_RETENTION_SECONDS,
        publish: bool = False,
        datagram: bool = False,
        priority: int = DEFAULT_PRIORITY,
    ) -> TrackWriter:
        """Register a track to serve `SUBSCRIBE` and `FETCH` (`_native.Session.publish_track`).

        Register before `announce()` when `publish=False`; announce first when `publish=True`.
        `priority` is Publisher Priority (0–255; lower goes first).
        If cancelled mid-call, the track is ended once registered before any later caller can claim it.

        Raises:
            SessionEnded: session already ended.
            RuntimeError: another writer owns the track.
            ValueError: invalid `retention_seconds` (nothing is registered), or `retention_seconds`/`datagram`
                conflicts with a prior registration (media broadcasts use `0` for `catalog`, `60` s for other tracks).
            OverflowError: `priority` outside 0–255.
        """
        self._raise_if_ended()
        await self._released(_published_track_key(tuple(namespace), name))
        self._raise_if_ended()
        writer = self._track_writer(
            namespace, name, retention_seconds, publish=publish, datagram=datagram, priority=priority
        )
        await self._register(writer)
        return writer

    def _track_writer(
        self,
        namespace: list[str],
        name: str,
        retention_seconds: float,
        *,
        publish: bool,
        datagram: bool,
        priority: int,
    ) -> TrackWriter:
        writer = TrackWriter(
            self, namespace, name, retention_seconds, publish=publish, datagram=datagram, priority=priority
        )
        self._claim_tracks(writer._namespace, {name: writer})
        writer._end_with_session()
        return writer

    def _claim_tracks(self, namespace: tuple[str, ...], owners: dict[str, object]) -> None:
        for name in owners:
            if (namespace, name) in self._tracks:
                raise RuntimeError(f"the session already publishes track {name} of {list(namespace)}")
        for name, owner in owners.items():
            self._tracks[(namespace, name)] = owner

    def _release_tracks(self, namespace: tuple[str, ...], owners: dict[str, object]) -> None:
        for name, owner in owners.items():
            if self._tracks.get((namespace, name)) is owner:
                del self._tracks[(namespace, name)]

    def _release_track(self, writer: TrackWriter) -> None:
        releasing = self._releasing(_published_track_key(writer._namespace, writer._name))
        if not releasing:
            self._release_tracks(writer._namespace, {writer._name: writer})
            return

        def released(task: asyncio.Task) -> None:
            releasing.discard(task)
            if not releasing:
                self._release_tracks(writer._namespace, {writer._name: writer})

        for task in list(releasing):
            task.add_done_callback(released)

    async def _register(self, writer: TrackWriter) -> None:
        if writer._ending.started:
            return
        writer._not_registering.clear()
        namespace = list(writer.namespace)
        try:
            native = await self._acquire(
                _published_track_key(writer._namespace, writer.name),
                lambda: self._publish_track(writer),
                lambda _: self._native.end_track(namespace, writer.name),
            )
        except BaseException as error:
            writer._abandon(error if isinstance(error, Exception) else None)
            self._release_track(writer)
            raise
        finally:
            writer._not_registering.set()
        await writer._bind(native)

    async def _publish_track(self, writer: TrackWriter) -> _native.TrackWriter:
        key = (writer._namespace, writer.name)
        connected = self._connected()
        publish_track = (
            writer._broadcast.publish_track
            if writer._broadcast is not None
            else functools.partial(connected.publish_track, list(writer.namespace))
        )
        registering = publish_track(
            writer.name,
            retention_seconds=writer.retention_seconds,
            publish=writer.publish,
            datagram=writer.datagram,
            priority=writer.priority,
        )
        registration = _Registration(writer.datagram, writer.retention_seconds)
        try:
            registered = await registering
        except _native.RequestError:
            self._registrations[key] = registration
            raise
        self._registrations[key] = registration
        return registered

    def _refuse_other_registrations(self, namespace: tuple[str, ...], retentions: dict[str, float]) -> None:
        for name, retention_seconds in retentions.items():
            registration = self._registrations.get((namespace, name))
            if registration is None:
                continue
            if registration.datagram:
                raise ValueError(
                    f"track {name} of {list(namespace)} sends its objects in datagrams, which a media "
                    "broadcast's track cannot: give the media track another name"
                )
            if registration.retention_seconds != retention_seconds:
                raise ValueError(
                    f"track {name} of {list(namespace)} keeps its objects for {registration.retention_seconds} s, "
                    f"a media broadcast's for {retention_seconds} s: give the media track another name"
                )

    async def _unannounce(self, announcement: Announcement) -> None:
        key = announcement._namespace
        if self._published.get(key) is not announcement:
            return
        del self._published[key]
        try:
            if not self._done.done():
                await announcement._withdraw()
        finally:
            if announcement._owns:
                self._disown(announcement.namespace)

    def _publishes(self, namespace: list[str]) -> bool:
        key = tuple(namespace)
        return (
            key in self._owned
            or key in self._published
            or _namespace_key(namespace) in self._releases.values()
        )

    async def run(self, work: Awaitable[T]) -> T:
        """Await `work`, cancelling it and waiting for its cleanup if the session ends or this call is cancelled.

        Raises the session-ending error (`ConnectionLost`, `TokenExpired`, or `SessionClosed`).
        If the session already ended, an unstarted coroutine is closed immediately, while an already-scheduled
        task or future is cancelled and awaited through cleanup before raising.
        For multiple concurrent tasks, run them inside an `asyncio.TaskGroup` so cleanup waits for every task.
        """
        if self._done.done():
            if asyncio.iscoroutine(work):
                work.close()
            elif asyncio.isfuture(work):
                await _cancel_work(work)
            self._raise_if_ended()
        running = asyncio.ensure_future(work)
        try:
            await wait([running, self._done], return_when=asyncio.FIRST_COMPLETED)
            if self._done.done() and (failure := self._done.exception()) is not None:
                raise failure
            if running.done():
                return running.result()
            raise SessionClosed("the session was closed")
        finally:
            await _cancel_work(running)

    async def closed(self) -> None:
        """Waits until the session ends: `close()`, or a failure, which this raises."""
        await asyncio.shield(self._done)

    def transport_stats(self) -> _native.TransportStats:
        return self._native.transport_stats()

    async def close(self) -> None:
        await self._end(None)

    def _connected(self) -> _native.Session:
        self._raise_if_ended()
        return self._native

    def _raise_if_ended(self) -> None:
        if self._done.done():
            raise copied(self._ended_with())

    def _ended_with(self) -> BaseException:
        return self._done.exception() or SessionClosed("the session was closed")

    def _on_end(self, ender: Callable[[BaseException], None]) -> None:
        if self._done.done():
            ender(self._ended_with())
        else:
            self._enders.add(ender)

    def _forget_end(self, ender: Callable[[BaseException], None]) -> None:
        self._enders.discard(ender)

    def _on_end_while_held(self, handle: H, ender: Callable[[H, BaseException], None]) -> None:
        if self._done.done():
            ender(handle, self._ended_with())
        else:
            self._held_enders[handle] = ender

    def _forget_end_while_held(self, handle: object) -> None:
        self._held_enders.pop(handle, None)

    async def _watch_connection(self) -> None:
        close_info = await self._native.closed()
        await self._end(ConnectionLost("the relay connection was lost", close_info))

    async def _keep_token_fresh(self, keeper: TokenKeeper) -> None:
        try:
            await keeper.keep_fresh(self._hand_over_token)
        except Exception as error:
            await self._end(error)

    async def _hand_over_token(self, token: str) -> None:
        assert self._keeper is not None
        await self._native.refresh_token(token)

    async def _end(self, failure: BaseException | None) -> None:
        current = asyncio.current_task()
        if self._closing.started and self._waited_by_shutdown(current):
            return
        if not self._closing.started:
            if failure is None:
                self._done.set_result(None)
            else:
                self._done.set_exception(failure)
                self._done.exception()
            others = [task for task in self._tasks if task is not current]
            self._joined = others
            for task in others:
                task.cancel()
            ended_with = self._ended_with()
            for ender in list(self._enders):
                ender(ended_with)
            self._enders.clear()
            for handle, held_ender in list(self._held_enders.items()):
                held_ender(handle, ended_with)
            self._held_enders.clear()
        await self._closing.run(lambda: self._shut_down(current))

    def _waited_by_shutdown(self, task: asyncio.Task | None) -> bool:
        return task in self._joined or (self._keeper is not None and self._keeper.runs(task))

    async def _shut_down(self, ending: asyncio.Task | None) -> None:
        await asyncio.gather(*self._joined, return_exceptions=True)
        if self._keeper is not None:
            await self._keeper.stop(sparing=ending)
        await self._native.close()


@dataclass(frozen=True)
class _Registration:
    datagram: bool
    retention_seconds: float


async def _cancel_work(running: asyncio.Future) -> None:
    if not running.done():
        running.cancel()
        await wait_through_cancellation([running])
    if not running.cancelled() and (error := running.exception()) is not None:
        logger.debug("the work run in the session failed while it was cancelled: %r", error)


def _namespace_key(namespace: list[str]) -> Hashable:
    return ("namespace", tuple(namespace))


def _subscription_key(namespace: list[str], name: str) -> Hashable:
    return ("track", tuple(namespace), name)


def _published_track_key(namespace: tuple[str, ...], name: str) -> Hashable:
    return ("published track", namespace, name)


class _Connecting:
    def __init__(self, dial: Dial, token: str | None, refresh: RefreshToken | None = None):
        self._dial = dial
        self._token = token
        self._refresh = refresh
        self._latest: TokenKeeper | None = None
        self._session: Session | None = None
        self._entered = False

    def __await__(self) -> Generator[Any, None, Session]:
        return self._start().__await__()

    async def _start(self) -> Session:
        token = self._latest.token if self._latest is not None else self._token
        keeper = TokenKeeper(token, self._refresh) if self._refresh is not None and token is not None else None
        session = Session(await self._dial(token), keeper)
        if keeper is not None:
            self._latest = keeper
        return session

    async def __aenter__(self) -> Session:
        if self._entered:
            raise RuntimeError("the connection is already entered with async with")
        self._entered = True
        try:
            self._session = await self._start()
        except BaseException:
            self._entered = False
            raise
        return self._session

    async def __aexit__(self, *exc_info: object) -> None:
        assert self._session is not None
        session = self._session
        try:
            await session.close()
        finally:
            self._session = None
            self._entered = False
        if exc_info[0] is None and (failure := session._done.exception()) is not None:
            raise failure


def connect(
    url: str,
    *,
    verify_certificate: bool = True,
    token: str | None = None,
    refresh_token: RefreshToken | None = None,
    versions: list[str] | None = None,
) -> _Connecting:
    """Connect to a MoQT relay (`moqt://` QUIC, `https://` WebTransport, `wss://` WebSocket) with optional JWT `token`.

    Use with `async with` or `await` + `close()`. Raises `RuntimeError` on failure or 30 s handshake timeout.
    `versions` lists drafts to offer, most preferred first (default: draft-18 then draft-14).

    With `refresh_token` (requires `token`, else `ValueError`), the callback runs 5 min before `exp`
    (or halfway through shorter lifetimes) with the current token and must return a token for the same
    `appId` with a later `exp`. Refresh has a `min(30 s, remaining lifetime)` deadline across the callback
    and relay handover; any failed, timed-out, cancelled (while alive), or rejected refresh retries with
    the current token every 30 s (or half the remaining lifetime) until expiry, ending with `TokenExpired`
    (`ConnectionLost` without `refresh_token`).
    """
    if refresh_token is not None and token is None:
        raise ValueError("refresh_token needs a token")
    if refresh_token is not None and token is not None:
        read_claims(token)

    async def dial(current_token: str | None) -> _native.Session:
        return await _native.connect(
            url,
            verify_certificate=verify_certificate,
            token=current_token,
            refreshes_token=refresh_token is not None,
            versions=versions,
        )

    return _Connecting(dial, token, refresh_token)

import asyncio
import logging
from collections.abc import Iterable

from moq_wasm import _native
from moq_wasm._e2ee import KeyRing, key_handle, validate_key_ring
from moq_wasm._once import Once
from moq_wasm._session import (
    DEFAULT_PRIORITY,
    DEFAULT_RETENTION_SECONDS,
    Announcement,
    Session,
    TrackWriter,
    _namespace_key,
)
from moq_wasm.media._catalog import CATALOG_TRACK_NAME
from moq_wasm.media._event_timeline import EventTimeline
from moq_wasm.media._media_source import AudioDelivery, MediaSource

logger = logging.getLogger("moq_wasm")

MEDIA_RETENTION_SECONDS = 60.0


class LocalBroadcast:
    """A namespace and its tracks published by this session (use with `async with`).

    Tracks added before the first `await` inside `async with` are registered before `PUBLISH_NAMESPACE`;
    later tracks register individually (writes before registration are dropped).
    If publishing fails, all tracks raise that error on write, and normal exit re-raises it if not yet raised.
    """

    def __init__(self, session: Session, namespace: list[str], *, keys: KeyRing | None = None):
        validate_key_ring(session, keys)
        self._namespace = tuple(namespace)
        self._session = session
        self._keys = keys
        self._pending: list[TrackWriter] = []
        self._batching = True
        self._publishing: asyncio.Task[Announcement] | None = None
        self._registering: set[asyncio.Task] = set()
        self._writers: list[TrackWriter] = []
        self._media_sources: list[MediaSource] = []
        self._media_tracks: set[str] = set()
        self._implied_tracks: set[str] = set()
        self._media_broadcast: _native.MediaBroadcast | None = None
        self._failure: Exception | None = None
        self._failure_raised = False
        self._leaving: Once[None] = Once()

    @property
    def namespace(self) -> list[str]:
        """A copy: changing it changes nothing the broadcast does."""
        return list(self._namespace)

    def publish_track(
        self,
        name: str,
        *,
        retention_seconds: float = DEFAULT_RETENTION_SECONDS,
        datagram: bool = False,
        priority: int = DEFAULT_PRIORITY,
    ) -> TrackWriter:
        """Add a data track (`retention_seconds`, `datagram`, `priority` match `Session.publish_track`).

        Tracks added before the first `await` register before `PUBLISH_NAMESPACE` (so `publish` is not supported).
        Raises `RuntimeError` if the broadcast has exited or the track name is already claimed;
        `registered()` raises `ValueError` if `retention_seconds` or `datagram` conflicts with a prior registration.
        A hand-written `catalog` track should use `retention_seconds=0` (`NewestOnly`): a viewer that joins later
        than another retention after the last write cannot fetch it.
        """
        self._raise_if_left()
        if self._publishing is not None:
            writer = self._session._track_writer(
                self.namespace, name, retention_seconds, publish=False, datagram=datagram, priority=priority
            )
        else:
            if name in self._declared_tracks():
                raise RuntimeError(f"the broadcast already publishes track {name} of {self.namespace}")
            writer = TrackWriter(
                self._session, self.namespace, name, retention_seconds, datagram=datagram, priority=priority
            )
            self._session._on_end_while_held(writer, TrackWriter._end_with)
        if self._keys is not None:
            writer._broadcast = self._media_broadcast
        self._writers.append(writer)
        writer._on_closed.append(lambda: self._forget(writer))
        if self._failure is not None:
            writer._end_with(self._failure, raised=self._raised_failure)
        elif self._batching:
            self._pending.append(writer)
        else:
            task = asyncio.create_task(self._register_late(writer))
            self._registering.add(task)
            task.add_done_callback(self._registering.discard)
        return writer

    async def _register_late(self, writer: TrackWriter) -> None:
        try:
            await self._session._register(writer)
        except BaseException as error:
            if writer._writer is None:
                self._forget(writer)
            if not isinstance(error, Exception):
                raise
            logger.warning("track %s of %s was not registered: %r", writer.name, self.namespace, error)

    def _forget(self, writer: TrackWriter) -> None:
        if writer in self._writers:
            self._writers.remove(writer)
        if writer._ending.started and writer in self._pending:
            self._pending.remove(writer)

    def event_timeline(self, name: str, *, retention_seconds: float = DEFAULT_RETENTION_SECONDS) -> EventTimeline:
        return EventTimeline(self.publish_track(name, retention_seconds=retention_seconds))

    def add_media_source(
        self,
        video: str = "video",
        audio: str | None = "audio",
        *,
        label: str,
        video_bitrate: int | None = None,
        video_framerate: int | None = None,
        cmaf: bool = False,
        on_demand: bool = True,
        audio_delivery: AudioDelivery = "stream",
    ) -> MediaSource:
        """Add an encoded video/audio source listed in `catalog` with `<video>_timeline` (and `_cmaf` siblings when `cmaf=True`).

        Must be called before the first `await` inside `async with` (default `"video"`/`"audio"` also claim `chat`).
        `audio=None` adds a video-only source, which lists no audio and refuses `configure_audio`.
        `audio_delivery="datagram"` sends each audio object in a datagram of its own, so a lost packet stays lost
        instead of holding up the audio behind it; the catalog marks the track so the SDKs' players read it object by object.
        Raises `RuntimeError` if called too late, after exit, or on track-name collision;
        `ValueError` for invalid bitrate/framerate or conflicting prior session registrations; `TypeError` for wrong option types.
        """
        self._raise_if_left()
        if self._failure is not None:
            raise RuntimeError("the broadcast was not published") from self._failure
        if not self._batching:
            raise RuntimeError("add media sources before the broadcast is published")
        source = MediaSource(
            video,
            audio,
            label=label,
            video_bitrate=video_bitrate,
            video_framerate=video_framerate,
            cmaf=cmaf,
            on_demand=on_demand,
            audio_delivery=audio_delivery,
        )
        self._claim_source_tracks(source)
        source._claim_tracks = self._claim_media_tracks
        if self._publishing is not None:
            self._session._on_end(source._stop_with_session)
        else:
            self._session._on_end_while_held(source, MediaSource._stop_with_session)
        self._media_sources.append(source)
        return source

    def _claim_source_tracks(self, source: MediaSource) -> None:
        own = [*([] if self._media_sources else [CATALOG_TRACK_NAME]), *source._track_names()]
        self._refuse_duplicates(own)
        for name in own:
            if name in self._implied_tracks:
                raise RuntimeError(f"the broadcast already publishes track {name} of {self.namespace}")
        implied = [name for name in source._implied_track_names() if name not in self._implied_tracks]
        self._claim_media_tracks([*own, *implied])
        self._implied_tracks.update(implied)

    def _claim_media_tracks(self, names: list[str]) -> None:
        self._raise_if_left()
        self._refuse_duplicates(names)
        self._session._refuse_other_registrations(self._namespace, _media_retentions(names))
        if self._publishing is not None:
            self._session._claim_tracks(self._namespace, {name: self for name in names})
        else:
            declared = self._declared_tracks()
            for name in names:
                if name in declared:
                    raise RuntimeError(f"the broadcast already publishes track {name} of {self.namespace}")
        self._media_tracks.update(names)

    def _refuse_duplicates(self, names: list[str]) -> None:
        if len(set(names)) < len(names):
            raise RuntimeError(f"a media source of {self.namespace} names two of its tracks alike: {names}")

    def _declared_tracks(self) -> dict[str, object]:
        owners: dict[str, object] = {name: self for name in self._media_tracks}
        owners.update((writer.name, writer) for writer in self._writers if not writer._ending.started)
        return owners

    def _raise_if_left(self) -> None:
        if self._leaving.started:
            raise RuntimeError(f"the broadcast of {self.namespace} was left")

    async def __aenter__(self) -> "LocalBroadcast":
        """Raises RuntimeError for a broadcast entered before, while another broadcast or
        announcement of the session publishes the namespace, until it finished withdrawing it, and
        while another writer of the session publishes a track declared on the broadcast, and
        ValueError for a media source's track the session registered in datagrams or with another
        retention since. Until it was entered, the session does not keep the broadcast or what was
        declared on it alive, though it ends the tracks and media sources the app holds when it
        ends, so a broadcast that could not be entered leaves nothing behind."""
        if self._publishing is not None:
            raise RuntimeError(f"the broadcast of {self.namespace} was entered before")
        self._session._raise_if_ended()
        self._session._refuse_other_registrations(self._namespace, _media_retentions(self._media_tracks))
        self._session._own(self.namespace)
        try:
            self._session._claim_tracks(self._namespace, self._declared_tracks())
            if self._keys is not None:
                self._media_broadcast = self._session._connected().media_broadcast(
                    self.namespace, keys=key_handle(self._keys)
                )
        except BaseException:
            if self._media_broadcast is not None:
                self._session._release_later(
                    _namespace_key(self.namespace), self._withdraw_media(self._media_broadcast)
                )
            self._session._release_tracks(self._namespace, self._declared_tracks())
            self._session._disown(self.namespace)
            raise
        for writer in self._writers:
            if self._keys is not None:
                writer._broadcast = self._media_broadcast
            self._session._forget_end_while_held(writer)
            writer._end_with_session()
        for source in self._media_sources:
            self._session._forget_end_while_held(source)
            self._session._on_end(source._stop_with_session)
        self._publishing = asyncio.create_task(self._publish())
        return self

    async def _publish(self) -> Announcement:
        try:
            while self._pending:
                await self._session._register(self._pending.pop(0))
            self._batching = False
            if self._media_sources or self._keys is not None:
                announcement = await self._session._announce(
                    self.namespace,
                    lambda native: self._build_media(native).announce(),
                    owns=False,
                    withdraw=self._close_media,
                )
                for source in self._media_sources:
                    source._announced.set()
                return announcement
            return await self._session._announce(
                self.namespace, lambda native: native.announce(self.namespace), owns=False
            )
        except Exception as error:
            self._fail(error)
            raise

    def _fail(self, error: Exception) -> None:
        self._failure = error
        for writer in self._writers:
            writer._end_with(error, raised=self._raised_failure)
        self._pending.clear()
        for source in self._media_sources:
            source._detach(error, failure=True, raised=self._raised_failure)

    def _raised_failure(self) -> None:
        self._failure_raised = True

    def _build_media(self, native: _native.Session) -> _native.MediaBroadcast:
        broadcast = self._media_broadcast
        if broadcast is None:
            assert self._keys is None, "entering opened the encrypted media broadcast"
            broadcast = native.media_broadcast(self.namespace)
            self._media_broadcast = broadcast
        try:
            for source in self._media_sources:
                source._build(broadcast, self._session._done)
        except Exception:
            self._session._release_later(_namespace_key(self.namespace), self._withdraw_media(broadcast))
            raise
        return broadcast

    async def _withdraw_media(self, broadcast: _native.MediaBroadcast) -> None:
        try:
            await broadcast.close()
        except Exception as error:
            logger.debug("closing the media broadcast of %s failed: %r", self.namespace, error)

    async def _close_media(self) -> None:
        assert self._media_broadcast is not None, "the namespace was announced by the media broadcast"
        await self._media_broadcast.close()

    async def published(self) -> None:
        """Waits until the namespace is published. Raises RuntimeError when the relay refuses it or
        a track of the batch registered before it; the tracks and media sources then raise that
        error too."""
        assert self._publishing is not None, "use the broadcast with async with"
        try:
            await asyncio.shield(self._publishing)
        except Exception as error:
            if error is self._failure:
                self._raised_failure()
            raise

    async def __aexit__(self, *exc_info: object) -> None:
        """Withdraws the namespace and closes every track and media source, each even when an
        earlier step raised; raises the first step's error. When the block exited normally, it
        raises what kept the broadcast from being published, unless that was raised to the caller
        before, so a refused broadcast does not look as if it ran. The session may publish the
        namespace again once the leaving finished: cancelled, this leaves it running, and a later
        call waits for it."""
        assert self._publishing is not None
        if not self._leaving.started:
            for task in self._registering:
                task.cancel()
            self._publishing.cancel()
        await self._leaving.run(self._leave_and_disown)
        if exc_info[0] is None and self._failure is not None and not self._failure_raised:
            self._raised_failure()
            raise self._failure

    async def _leave_and_disown(self) -> None:
        try:
            await self._leave()
        finally:
            self._session._release_tracks(self._namespace, {name: self for name in self._media_tracks})
            self._session._disown(self.namespace)

    async def _leave(self) -> None:
        assert self._publishing is not None
        failures: list[BaseException] = []
        await asyncio.gather(*self._registering, return_exceptions=True)
        while self._pending:
            self._pending.pop()._abandon()
        # Held until the media broadcast closed, which sends the media they still queue first.
        natives = [native for source in self._media_sources for native in source._natives()]
        for source in self._media_sources:
            source._detach()
            self._session._forget_end(source._stop_with_session)
        try:
            await asyncio.wait([self._publishing])
            await self._session._released(_namespace_key(self.namespace))
            if not self._publishing.cancelled() and self._publishing.exception() is None:
                await self._publishing.result().close()
        except BaseException as error:
            failures.append(error)
        for writer in list(self._writers):
            try:
                await writer.close()
            except BaseException as error:
                failures.append(error)
        # A registration that leaving cancelled holds its track name until it was undone.
        await self._session._released_tracks(self._namespace)
        if self._media_broadcast is not None:
            try:
                await self._media_broadcast.close()
            except BaseException as error:
                failures.append(error)
        natives.clear()
        if failures:
            raise failures[0]


def _media_retentions(names: Iterable[str]) -> dict[str, float]:
    return {name: 0.0 if name == CATALOG_TRACK_NAME else MEDIA_RETENTION_SECONDS for name in names}


def create_broadcast(session: Session, namespace: list[str], *, keys: KeyRing | None = None) -> LocalBroadcast:
    """Use it with `async with`: entering publishes the namespace, leaving withdraws it."""
    return LocalBroadcast(session, namespace, keys=keys)

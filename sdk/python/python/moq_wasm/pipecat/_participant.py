import asyncio
import logging
import math
from collections.abc import Awaitable, Callable
from contextlib import aclosing
from contextvars import ContextVar
from dataclasses import dataclass, field
from typing import Literal, Protocol

from pipecat.frames.frames import UserImageRequestFrame

from moq_wasm._errors import SessionEnded
from moq_wasm._native import Location, Object
from moq_wasm._once import in_thread, retrieve, wait_through_cancellation
from moq_wasm.codecs import DecodedPicture, OpusDecoder, _decoder_name, _is_opus_silence, follow_pictures
from moq_wasm.media import Catalog, CatalogTrack, Following, RemoteBroadcast
from moq_wasm.media._remote_broadcast import (
    DEFAULT_DELIVERY_TIMEOUT_SECONDS,
    RESUBSCRIBE_DELAY_SECONDS,
    UnreadableCatalog,
)

logger = logging.getLogger("moq_wasm")

CAMERA_SOURCE = "camera"
RETRY_DELAY_SECONDS = 1.0
MAX_RETRY_DELAY_SECONDS = 30.0
IMAGE_REQUEST_TIMEOUT_SECONDS = 5.0
JITTER_TOLERANCE_SECONDS = 0.05
SILENCE_STEP_SECONDS = 0.02
# A silent microphone says so every 400 ms: after a second without, two were lost or it is gone.
MAX_SILENCE_SECONDS = 1.0

ON_REQUEST_ONLY = 0.0
EVERY_PICTURE = math.inf

_IN_ANSWER: ContextVar[bool] = ContextVar("_IN_ANSWER", default=False)


@dataclass(frozen=True)
class MoqWasmTrack:
    """A participant's track the transport subscribed to, for `on_track_subscribed`."""

    participant_id: str
    name: str
    kind: Literal["audio", "video", "data"]


@dataclass(frozen=True)
class MoqWasmTrackMessage:
    """An object of a participant's data track, the `message` of an `InputTransportMessageFrame`."""

    participant_id: str
    track: str
    payload: bytes
    location: Location


@dataclass(frozen=True)
class ReceiveOptions:
    audio_in: bool
    video_sources: dict[str, float]
    video_in_track: Callable[[Catalog], CatalogTrack | None] | None
    data_tracks: list[str] = field(default_factory=list)
    video_in: bool = False
    audio_in_channels: int = 1

    @property
    def receives_media(self) -> bool:
        return self.audio_in or self.video_in or bool(self.video_sources)


@dataclass(frozen=True)
class ReceivedPicture:
    participant_id: str
    video_source: str
    rgb: bytes
    size: tuple[int, int]
    location: Location
    request: UserImageRequestFrame | None


class ParticipantSink(Protocol):
    def audio_in_sample_rate(self) -> int: ...
    async def push_audio(self, pcm: bytes, sample_rate: int, participant_id: str) -> None: ...
    async def push_picture(self, picture: ReceivedPicture) -> bool:
        ...
    async def push_message(self, message: MoqWasmTrackMessage) -> None: ...
    async def answer_image_requests(self, requests: list[UserImageRequestFrame], error: str) -> None: ...
    async def event(self, name: str, *args: object) -> None: ...


class ParticipantReceiver:
    def __init__(
        self, remote: RemoteBroadcast, options: ReceiveOptions, sink: ParticipantSink, *, stream_audio: bool = True
    ):
        self.participant_id = remote.namespace[-1]
        self._remote = remote
        self._options = options
        self._sink = sink
        self._stream_audio = stream_audio
        self._sources = dict(options.video_sources)
        self._samplers: dict[str, _Sampler] = {}
        self._receiving: dict[str, tuple[tuple, asyncio.Task]] = {}
        self._retiring: dict[asyncio.Task, str] = {}
        self._deadlines: set[asyncio.Task] = set()
        self._activations: set[asyncio.Task] = set()
        self._answering: dict[asyncio.Task, str | None] = {}
        self._catalog: Catalog | None = None
        self._picking = asyncio.Lock()
        self._closed = False

    async def run(self) -> None:
        data = [asyncio.create_task(self._receive_data(track)) for track in self._options.data_tracks]
        warned: set[str] = set()
        try:
            if not self._options.receives_media:
                await asyncio.Event().wait()
            while True:
                try:
                    async with aclosing(self._remote.catalogs()) as catalogs:
                        async for catalog in catalogs:
                            self._catalog = catalog
                            await self._pick_tracks()
                    logger.info("catalog of %s ended", self._remote.namespace)
                except UnreadableCatalog as error:
                    if str(error) not in warned:
                        warned.add(str(error))
                        logger.warning("%s", error)
                except RuntimeError as error:
                    logger.info("catalog of %s ended: %s", self._remote.namespace, error)
                await asyncio.sleep(RESUBSCRIBE_DELAY_SECONDS)
        finally:
            self._closed = True
            tearing_down = asyncio.create_task(self._tear_down(data))
            tearing_down.add_done_callback(retrieve)
            await wait_through_cancellation([tearing_down])
            tearing_down.result()

    async def _tear_down(self, data: list[asyncio.Task]) -> None:
        tasks = [*data, *(task for _, task in self._receiving.values()), *self._deadlines, *self._activations]
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, *self._retiring, return_exceptions=True)
        # A cancelled task's traceback keeps its locals, as its decoder, last picture or last
        # object: a receiver the application still holds once it left keeps none of them.
        self._receiving.clear()
        data.clear()
        tasks.clear()
        requests = [request for sampler in self._samplers.values() for request in sampler.take_requests()]
        try:
            await self._answer(None, requests, self._left())
        finally:
            if self._answering:
                await asyncio.wait(list(self._answering))

    async def request_image(self, request: UserImageRequestFrame) -> None:
        if self._closed:
            await self._sink.answer_image_requests([request], self._left())
            return
        source = request.video_source or CAMERA_SOURCE
        sampler = self._sampler(source)
        sampler.add_request(request)
        deadline = asyncio.create_task(self._expire_request(source, sampler, request))
        self._deadlines.add(deadline)
        deadline.add_done_callback(self._deadlines.discard)
        if source not in self._sources:
            self._activate(source)

    def _activate(self, source: str) -> None:
        self._sources[source] = ON_REQUEST_ONLY
        activation = asyncio.create_task(self._pick_tracks(source))
        self._activations.add(activation)
        activation.add_done_callback(self._activations.discard)

    async def start_audio(self) -> None:
        if self._stream_audio:
            return
        self._stream_audio = True
        await self._pick_tracks()

    async def capture(self, source: str, framerate: float) -> None:
        async with self._picking:
            self._sources[source] = framerate
            self._sampler(source).set_framerate(framerate)
            failures = await self._pick_tracks_locked(source)
        await self._report_pick_failures(failures)

    async def release(self, source: str) -> None:
        sampler = self._sampler(source)
        released = sampler.requests()
        async with self._picking:
            self._sources.pop(source, None)
            key = f"video:{source}"
            self._stop(key)
            active = self._samplers.get(source)
            if active is not None:
                active.set_framerate(ON_REQUEST_ONLY)
                if any(all(request is not old for old in released) for request in active.requests()):
                    self._activate(source)
            retiring = self._retiring_tasks(key)
            error = f"{source} of {self.participant_id} released"

            async def withdraw() -> None:
                if retiring:
                    await asyncio.wait(retiring)
                    # Their tracebacks keep the track's decoder and last picture, which the
                    # release, waiting for the answers, would keep; its own wait took them already.
                    retiring.clear()
                requests = [request for request in released if sampler.remove_request(request)]
                if source not in self._sources and not sampler.requests() and self._samplers.get(source) is sampler:
                    del self._samplers[source]
                if requests:
                    await self._sink.answer_image_requests(requests, error)

            withdrawing = self._start_answering(source, withdraw)
            if retiring:
                await asyncio.wait(retiring)
        await asyncio.shield(withdrawing)
        if _IN_ANSWER.get():
            return
        answering = [task for task, answered in self._answering.items() if answered == source]
        if answering:
            await asyncio.wait(answering)

    def _left(self) -> str:
        return departure_error(self.participant_id)

    async def _answer(self, source: str | None, requests: list[UserImageRequestFrame], error: str) -> None:
        if requests:
            answering = self._start_answering(source, lambda: self._sink.answer_image_requests(requests, error))
            await asyncio.shield(answering)

    def _start_answering(self, source: str | None, answer: Callable[[], Awaitable[None]]) -> asyncio.Task:
        answering = asyncio.create_task(self._deliver(answer))
        answering.add_done_callback(retrieve)
        self._answering[answering] = source
        answering.add_done_callback(self._answering.pop)
        return answering

    async def _deliver(self, answer: Callable[[], Awaitable[None]]) -> None:
        _IN_ANSWER.set(True)
        await answer()

    async def _pick_tracks(self, only: str | None = None) -> None:
        async with self._picking:
            failures = await self._pick_tracks_locked(only)
        await self._report_pick_failures(failures)

    async def _pick_tracks_locked(self, only: str | None = None) -> list[tuple[str, Exception]]:
        failures: list[tuple[str, Exception]] = []
        catalog = self._catalog
        if catalog is None:
            return failures
        if only is None and self._options.audio_in and self._stream_audio:
            audio = catalog.select(role="audio", packaging="loc", codec="opus", prefer="lowest_bitrate")
            await self._receive("audio", "audio", audio, self._receive_audio)
        for source in [source for source in self._sources if only is None or source == only]:
            try:
                track = self._video_track(catalog, source)
            except Exception as error:
                logger.exception("picking the %s track of %s failed", source, self.participant_id)
                failures.append((source, error))
                continue
            config = None if track is None else self._video_config(catalog, track)
            known = _KnownConfig(config)
            await self._receive(
                f"video:{source}",
                "video",
                track,
                lambda track, source=source, known=known: self._receive_video(source, track, known),
                init_data=config,
            )
        return failures

    async def _report_pick_failures(self, failures: list[tuple[str, Exception]]) -> None:
        for source, error in failures:
            await self._sink.event("on_error", f"picking the {source} track of {self.participant_id} failed", error)

    def _video_config(self, catalog: Catalog, track: CatalogTrack) -> bytes | None:
        try:
            return catalog.init_data(track)
        except ValueError as error:
            logger.warning("video config of %s of %s ignored: %s", track.name, self.participant_id, error)
            return None

    async def _expire_request(self, source: str, sampler: "_Sampler", request: UserImageRequestFrame) -> None:
        await asyncio.sleep(IMAGE_REQUEST_TIMEOUT_SECONDS)
        await sampler.delivered(request)
        if not sampler.remove_request(request):
            return
        if self._catalog is None:
            error = f"{self.participant_id} has published no catalog"
        elif f"video:{source}" not in self._receiving:
            error = f"{self.participant_id} has no {source} track"
        else:
            error = f"no picture of {source} of {self.participant_id} came in time"
        await self._answer(source, [request], error)

    def _video_track(self, catalog: Catalog, source: str) -> CatalogTrack | None:
        if source != CAMERA_SOURCE:
            named = (track for track in catalog.tracks if track.name == source and track.role == "video")
            return next((track for track in named if _decodable(track)), None)
        if self._options.video_in_track is not None:
            return self._options.video_in_track(catalog)
        decodable = Catalog([track for track in catalog.tracks if _decodable(track)])
        return decodable.select(role="video", prefer="lowest_bitrate")

    async def _receive(
        self,
        key: str,
        kind: Literal["audio", "video"],
        track: CatalogTrack | None,
        follow: Callable[[CatalogTrack], Awaitable[None]],
        *,
        init_data: bytes | None = None,
    ) -> None:
        if self._closed:
            return
        current = self._receiving.get(key)
        identity = None if track is None else _track_identity(track, init_data)
        if current is not None and current[0] == identity:
            return
        self._stop(key)
        if track is not None:
            source = key.removeprefix("video:") if kind == "video" else None
            receiving = asyncio.create_task(
                self._keep_receiving(track.name, lambda: follow(track), source, self._retiring_tasks(key))
            )
            self._receiving[key] = (_track_identity(track, init_data), receiving)

    def _stop(self, key: str) -> None:
        current = self._receiving.pop(key, None)
        if current is None:
            return
        current[1].cancel()
        self._retiring[current[1]] = key
        current[1].add_done_callback(self._retire)

    def _retiring_tasks(self, key: str) -> list[asyncio.Task]:
        return [task for task, retiring_key in self._retiring.items() if retiring_key == key]

    def _retire(self, task: asyncio.Task) -> None:
        self._retiring.pop(task, None)

    async def _keep_receiving(
        self,
        track_name: str,
        receive: Callable[[], Awaitable[None]],
        video_source: str | None,
        predecessors: list[asyncio.Task],
    ) -> None:
        try:
            if predecessors:
                await asyncio.wait(predecessors)
        finally:
            # A cancelled predecessor's traceback keeps its locals, as its decoder and last picture,
            # and its own predecessors in turn: kept for this track's whole life, they would
            # outlive it.
            predecessors.clear()
        loop = asyncio.get_running_loop()
        delay = RETRY_DELAY_SECONDS
        while True:
            started = loop.time()
            if not await self._report_failure(track_name, receive, video_source):
                return
            if loop.time() - started >= MAX_RETRY_DELAY_SECONDS:
                delay = RETRY_DELAY_SECONDS
            await asyncio.sleep(delay)
            delay = min(delay * 2, MAX_RETRY_DELAY_SECONDS)

    async def _report_failure(
        self, track_name: str, receive: Callable[[], Awaitable[None]], video_source: str | None = None
    ) -> bool:
        try:
            await receive()
            return False
        except Exception as error:
            logger.exception("receiving %s of %s failed", track_name, self.participant_id)
            message = f"receiving {track_name} of {self.participant_id} failed"
            if video_source is not None:
                await self._answer(video_source, self._sampler(video_source).take_requests(), message)
            await self._sink.event("on_error", message, error)
            return not isinstance(error, SessionEnded)

    def _follow(
        self,
        name: str,
        namespace: list[str] | None,
        kind: Literal["audio", "video", "data"],
        on_subscribed: Callable[[], None] | None = None,
    ) -> Following[Object]:
        return self._remote.follow(
            name,
            namespace=namespace,
            on_subscribed=self._subscribed(name, kind, on_subscribed),
            delivery_timeout=None if kind == "data" else DEFAULT_DELIVERY_TIMEOUT_SECONDS,
        )

    def _subscribed(
        self, name: str, kind: Literal["audio", "video", "data"], on_subscribed: Callable[[], None] | None = None
    ) -> Callable[[], Awaitable[None]]:
        async def subscribed() -> None:
            if on_subscribed is not None:
                on_subscribed()
            await self._sink.event("on_track_subscribed", MoqWasmTrack(self.participant_id, name, kind))

        return subscribed

    async def _receive_audio(self, track: CatalogTrack) -> None:
        sample_rate = 0
        decoder: OpusDecoder | None = None
        newest: tuple[int, int] | None = None
        silence: _Silence | None = None

        def subscribed() -> None:
            nonlocal newest
            newest = None

        async with aclosing(self._follow(track.name, track.namespace, "audio", subscribed)) as objects:
            while (audio_object := await self._next_audio(objects, silence)) is not None:
                location = (audio_object.group_id, audio_object.object_id)
                if newest is not None and location <= newest:
                    continue
                following = None if newest is None else ((newest[0], newest[1] + 1), (newest[0] + 1, 0))
                rate = self._sink.audio_in_sample_rate()
                if decoder is None or following is None or location not in following or rate != sample_rate:
                    sample_rate = rate
                    decoder = OpusDecoder(sample_rate, self._options.audio_in_channels)
                newest = location
                pcm = decoder.decode(audio_object.payload)
                captured_at = audio_object.timestamp_micros
                if silence is not None and captured_at is not None:
                    await self._push_silence(silence, silence.until(captured_at))
                if _is_opus_silence(audio_object.payload) and captured_at is not None:
                    # A publisher that started again may count its capture time from an earlier one.
                    if silence is not None and captured_at >= silence.announced_micros:
                        filled_to = max(silence.filled_to_micros, captured_at)
                    else:
                        filled_to = captured_at
                    now = asyncio.get_running_loop().time()
                    silence = _Silence(sample_rate, self._options.audio_in_channels, captured_at, now, filled_to)
                    continue
                silence = None
                if pcm:
                    await self._sink.push_audio(pcm, sample_rate, self.participant_id)

    async def _next_audio(self, objects: Following[Object], silence: "_Silence | None") -> Object | None:
        """The track's next object. While a microphone skips its silence, passes it on as it is
        captured: a voice activity detector tells that speech ended from the silence after it."""
        loop = asyncio.get_running_loop()
        while silence is not None and not silence.is_over(loop.time()):
            try:
                return await asyncio.wait_for(anext(objects, None), SILENCE_STEP_SECONDS)
            except asyncio.TimeoutError:
                await self._push_silence(silence, silence.until_now(loop.time()))
        return await anext(objects, None)

    async def _push_silence(self, silence: "_Silence", pcm: bytes) -> None:
        if pcm:
            await self._sink.push_audio(pcm, silence.sample_rate, self.participant_id)

    async def _receive_video(self, source: str, track: CatalogTrack, known: "_KnownConfig") -> None:
        sampler = self._sampler(source)
        subscribed = self._subscribed(track.name, "video", sampler.new_subscription)
        pictures = follow_pictures(
            self._remote,
            track.name,
            track.codec or "",
            namespace=track.namespace,
            on_subscribed=subscribed,
            config=known.config,
        )
        try:
            async with aclosing(pictures):
                async for decoded in pictures:
                    await self._pass_picture(source, sampler, decoded)
        finally:
            known.config = pictures.config

    async def _pass_picture(self, source: str, sampler: "_Sampler", decoded: DecodedPicture) -> None:
        largest = decoded.largest
        location = decoded.location
        located = (location.group_id, location.object_id)
        fresh = largest is None or located >= (largest.group_id, largest.object_id)
        due, request = sampler.sample(decoded.decoded_at, located, fresh=fresh)
        if not due:
            return
        picture = decoded.picture
        try:
            rgb = await in_thread(lambda: picture.to_ndarray(format="rgb24").tobytes())
            size = (picture.width, picture.height)
            passed = await self._sink.push_picture(
                ReceivedPicture(self.participant_id, source, rgb, size, decoded.location, request)
            )
        except BaseException:
            if request is not None:
                sampler.return_request(request)
            raise
        if request is not None:
            if passed:
                sampler.answered(request)
            else:
                sampler.return_request(request)

    async def _receive_data(self, track_name: str) -> None:
        await self._report_failure(track_name, lambda: self._forward_data(track_name))

    async def _forward_data(self, track_name: str) -> None:
        async with aclosing(self._follow(track_name, None, "data")) as objects:
            async for data_object in objects:
                location = Location(data_object.group_id, data_object.object_id)
                await self._sink.push_message(
                    MoqWasmTrackMessage(self.participant_id, track_name, data_object.payload, location)
                )

    def _sampler(self, source: str) -> "_Sampler":
        if source not in self._samplers:
            self._samplers[source] = _Sampler(self._sources.get(source, ON_REQUEST_ONLY))
        return self._samplers[source]


@dataclass
class _Silence:
    """The silence a microphone announced, as far as it was passed on: up to the capture time
    `filled_to_micros`."""

    sample_rate: int
    channels: int
    announced_micros: int
    received_at: float
    filled_to_micros: float

    def is_over(self, now: float) -> bool:
        return now - self.received_at >= MAX_SILENCE_SECONDS

    def until_now(self, now: float) -> bytes:
        return self.until(self.announced_micros + (now - self.received_at) * 1_000_000)

    def until(self, captured_micros: float) -> bytes:
        """The silence not passed on yet of what was captured before `captured_micros`."""
        end = min(captured_micros, self.announced_micros + MAX_SILENCE_SECONDS * 1_000_000)
        samples = max(int((end - self.filled_to_micros) * self.sample_rate / 1_000_000), 0)
        self.filled_to_micros += samples * 1_000_000 / self.sample_rate
        return bytes(samples * self.channels * 2)


@dataclass
class _KnownConfig:
    config: bytes | None


@dataclass
class _Waiting:
    request: UserImageRequestFrame
    seen: tuple[int, int] | None


class _Sampler:
    def __init__(self, framerate: float):
        self.set_framerate(framerate)
        self._next_at = 0.0
        self._requests: list[_Waiting] = []
        self._delivering: list[tuple[_Waiting, asyncio.Event]] = []
        self._newest: tuple[int, int] | None = None

    def set_framerate(self, framerate: float) -> None:
        self._interval = math.inf if framerate == ON_REQUEST_ONLY else 1 / framerate

    def new_subscription(self) -> None:
        self._newest = None
        for waiting in self._requests:
            waiting.seen = None

    def add_request(self, request: UserImageRequestFrame) -> None:
        self._requests.append(_Waiting(request, self._newest))

    def return_request(self, request: UserImageRequestFrame) -> None:
        waiting = self._end_delivery(request)
        self._requests.insert(0, waiting if waiting is not None else _Waiting(request, None))

    def answered(self, request: UserImageRequestFrame) -> None:
        self._end_delivery(request)

    async def delivered(self, request: UserImageRequestFrame) -> None:
        while (delivery := self._delivery(request)) is not None:
            await delivery.wait()

    def _delivery(self, request: UserImageRequestFrame) -> asyncio.Event | None:
        return next((ended for delivering, ended in self._delivering if delivering.request is request), None)

    def _end_delivery(self, request: UserImageRequestFrame) -> _Waiting | None:
        for index, (delivering, ended) in enumerate(self._delivering):
            if delivering.request is request:
                del self._delivering[index]
                ended.set()
                return delivering
        return None

    def remove_request(self, request: UserImageRequestFrame) -> bool:
        for index, waiting in enumerate(self._requests):
            if waiting.request is request:
                del self._requests[index]
                return True
        return False

    def requests(self) -> list[UserImageRequestFrame]:
        return [waiting.request for waiting in self._requests] + [waiting.request for waiting, _ in self._delivering]

    def take_requests(self) -> list[UserImageRequestFrame]:
        requests, self._requests = self._requests, []
        return [waiting.request for waiting in requests]

    def sample(
        self, now: float, location: tuple[int, int], *, fresh: bool = True
    ) -> tuple[bool, UserImageRequestFrame | None]:
        first = self._requests[0] if self._requests else None
        answers = first is not None and fresh and (first.seen is None or location > first.seen)
        self._newest = location if self._newest is None else max(self._newest, location)
        waiting = self._requests.pop(0) if answers else None
        interval = self._interval
        if math.isinf(interval):
            if waiting is None:
                return False, None
        else:
            tolerance = min(JITTER_TOLERANCE_SECONDS, interval / 2)
            if waiting is None and now < self._next_at - tolerance:
                return False, None
            if waiting is not None or now - self._next_at > interval:
                self._next_at = now + interval
            else:
                self._next_at = max(self._next_at, now - tolerance) + interval
        if waiting is not None:
            self._delivering.append((waiting, asyncio.Event()))
        return True, None if waiting is None else waiting.request


def departure_error(participant_id: str) -> str:
    return f"{participant_id} left"


def _track_identity(track: CatalogTrack, init_data: bytes | None) -> tuple:
    return (track.namespace, track.name, track.packaging, track.codec, init_data)


def _decodable(track: CatalogTrack) -> bool:
    return track.packaging == "loc" and _decoder_name(track.codec or "") is not None

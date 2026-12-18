import asyncio
import logging
import operator
from collections.abc import Awaitable, Callable
from typing import Literal, TypeVar, get_args

from moq_wasm import _native
from moq_wasm._ended import Ended
from moq_wasm._once import retrieve

logger = logging.getLogger("moq_wasm")

T = TypeVar("T")

AudioDelivery = Literal["stream", "datagram"]

VIDEO_CODECS = {"avc1", "avc3", "hvc1", "hev1", "vp8", "vp09", "av01"}
DEFAULT_VIDEO = "video"
DEFAULT_AUDIO = "audio"
CHAT = "chat"


class MediaSource:
    """Video and audio source for a `LocalBroadcast` (MSF catalog, LOC tracks, media timeline).

    Frames pushed before the broadcast is announced, after exit, or after session end are dropped.
    Once publishing fails (e.g. relay rejection or push error), subsequent calls raise `RuntimeError`.
    """

    def __init__(
        self,
        video: str,
        audio: str | None,
        *,
        label: str,
        video_bitrate: int | None = None,
        video_framerate: int | None = None,
        cmaf: bool = False,
        on_demand: bool = True,
        audio_delivery: AudioDelivery = "stream",
    ):
        _check_type("video", video, str)
        if audio is not None:
            _check_type("audio", audio, str)
        _check_type("label", label, str)
        _check_optional_unsigned("video_bitrate", video_bitrate, 64)
        _check_optional_unsigned("video_framerate", video_framerate, 32)
        _check_type("cmaf", cmaf, bool)
        _check_type("on_demand", on_demand, bool)
        if audio_delivery not in get_args(AudioDelivery):
            raise ValueError(f"audio_delivery must be 'stream' or 'datagram': {audio_delivery!r}")
        self._video = video
        self._audio = audio
        self._label = label
        self._video_bitrate = video_bitrate
        self._video_framerate = video_framerate
        self._cmaf = cmaf
        self._on_demand = on_demand
        self._audio_delivery = audio_delivery
        self._source: _native.MediaSource | None = None
        self._video_codec: str | None = None
        self._audio_config: tuple[str, int, int, bytes | None] | None = None
        self._renditions: list[Rendition] = []
        self._built = asyncio.Event()
        self._announced = asyncio.Event()
        self._ended = Ended()
        self._session_ended: asyncio.Future[None] | None = None
        self._requests: dict[str, asyncio.Future] = {}
        self._awaited: set[str] = set()
        self._removing: dict[str, asyncio.Future[None]] = {}
        self._claim_tracks: Callable[[list[str]], None] | None = None

    @property
    def video(self) -> str:
        """The video track's name; read-only, as the broadcast claimed the source's tracks by it."""
        return self._video

    @property
    def audio(self) -> str | None:
        """The audio track's name, None for a video-only source; read-only, as `video` is."""
        return self._audio

    def configure_video(self, codec: str) -> None:
        """`codec` is a WebCodecs codec string: `avc1.*` (Annex B), `hvc1.*` (Annex B), `vp8`,
        `vp09.*` or `av01.*`. Raises ValueError for another codec."""
        _check_video_codec(codec)
        self._publish(lambda source: source.configure_video(codec))
        self._video_codec = codec

    def add_rendition(
        self, name: str, *, label: str, bitrate: int | None = None, framerate: int | None = None
    ) -> "Rendition":
        """Add a video rendition `<video>_<name>` (plus `_cmaf` if enabled).

        Feed the same pictures and keyframe positions as the primary video
        (`bitrate` in bits/s and `framerate` go in the catalog).
        Raises `ValueError`/`TypeError` for invalid options or conflicting prior registrations,
        and `RuntimeError` on track-name collision or after publishing failure.
        """
        _check_type("name", name, str)
        _check_type("label", label, str)
        _check_optional_unsigned("bitrate", bitrate, 64)
        _check_optional_unsigned("framerate", framerate, 32)
        self._raise_if_failed()
        if self._claim_tracks is not None:
            self._claim_tracks(self._with_cmaf(f"{self.video}_{name}"))
        rendition = Rendition(name, {"label": label, "bitrate": bitrate, "framerate": framerate})
        self._renditions.append(rendition)
        if self._source is not None:
            assert self._session_ended is not None, "a built source knows its session"
            rendition._build(self._source, self._session_ended, self._announced)
        return rendition

    def push_video(self, data: bytes, timestamp_micros: int) -> bool:
        """Push one encoded video frame (`timestamp_micros` must be monotonic; keyframes start a new group).

        Returns `False` if dropped (before announce, after exit/session end, on backpressure, or non-picture AU).
        Raises `RuntimeError` before `configure_video()` or after publishing failure.
        """
        if self._video_codec is None:
            raise RuntimeError("call configure_video first")
        return self._publish(lambda source: source.push_video(data, timestamp_micros), push=True)

    def configure_audio(
        self, codec: str, sample_rate: int, channels: int, *, description: bytes | None = None
    ) -> None:
        """`"opus"`, or an AAC `"mp4a.40.*"` whose `description` is the AudioSpecificConfig;
        raises ValueError for another codec, an AAC without it, and a negative `sample_rate` or
        `channels`, or one too large, TypeError for one that is no integer, as None, and
        RuntimeError once publishing the source failed. Raises ValueError for a video-only source.
        A refused configuration changes nothing."""
        if self._audio is None:
            raise ValueError("the source has no audio track")
        _check_unsigned("sample_rate", sample_rate, 32)
        _check_unsigned("channels", channels, 8)
        if codec != "opus" and not codec.startswith("mp4a.40."):
            raise ValueError(f"unsupported audio codec: {codec}")
        if codec != "opus":
            if description is None:
                raise ValueError("AAC needs its AudioSpecificConfig")
            _native.check_audio_specific_config(description)
        self._publish(lambda source: source.configure_audio(codec, sample_rate, channels, description=description))
        self._audio_config = (codec, sample_rate, channels, description)

    def push_audio(
        self, data: bytes, timestamp_micros: int, *, level: int | None = None, voice_activity: bool = False
    ) -> bool:
        """One encoded audio frame; `level` and `voice_activity` as in
        `_native.MediaSource.push_audio`. Returns whether the native source took it, as
        `push_video` does. Raises RuntimeError before `configure_audio`, and once publishing the
        source failed."""
        if self._audio_config is None:
            raise RuntimeError("call configure_audio first")
        return self._publish(
            lambda source: source.push_audio(data, timestamp_micros, level=level, voice_activity=voice_activity),
            push=True,
        )

    def end_audio_group(self) -> bool:
        """End the open audio-only group with an End of Group status object after the audio
        pushed before it; the next audio starts a new group. Does nothing while the source
        follows video groups, has no audio track, or has no open audio group. Returns whether
        the end was queued, as `push_audio` does. Raises RuntimeError before `configure_audio`
        and once publishing the source failed."""
        if self._audio is None:
            self._raise_if_failed()
            return False
        if self._audio_config is None:
            raise RuntimeError("call configure_audio first")
        return self._publish(lambda source: source.end_audio_group(), push=True)

    def _publish(self, call: Callable[[_native.MediaSource], bool | None], *, push: bool = False) -> bool:
        self._raise_if_failed()
        if (source := self._source) is None or (push and not self._announced.is_set()):
            return False
        try:
            return _call_native(lambda: call(source), self._session_ended)
        except RuntimeError as failure:
            self._detach(failure, failure=True)
            raise

    def _drops_pushes(self) -> bool:
        if self._ended.failed:
            return False
        session_ended = self._session_ended is not None and self._session_ended.done()
        return self._source is None or not self._announced.is_set() or self._ended.ended or session_ended

    def _raise_if_failed(self) -> None:
        if self._ended.failed:
            raise RuntimeError("the media source stopped publishing") from self._ended.error()

    async def remove_track(self, kind: str) -> None:
        """`_native.MediaSource.remove_track` (`kind` is `"video"` or `"audio"`): stop pushing its
        media first; `configure_video` or `configure_audio` and the media pushed after it publish
        the track again. Before the broadcast is published, it forgets the kind's configuration
        (the renditions' too, for the video). Raises ValueError for another kind, and RuntimeError
        once publishing the source failed. The native removal runs to its end, the renditions'
        removals after the video's included, even when its caller is cancelled, as by a timeout;
        a call while it runs awaits it."""
        if kind not in ("video", "audio"):
            raise ValueError(f"unknown track kind: {kind}")
        self._raise_if_failed()
        if self._source is not None:
            removing = self._removing.get(kind)
            if removing is None or removing.done():
                removing = self._removing[kind] = asyncio.ensure_future(self._source.remove_track(kind))
                removing.add_done_callback(retrieve)
            await asyncio.shield(removing)
        elif kind == "video":
            self._video_codec = None
            for rendition in self._renditions:
                rendition._video_codec = None
        else:
            self._audio_config = None

    async def keyframe_request(self) -> None:
        """Resolves the next time a subscriber asks for a new group (NEW_GROUP_REQUEST), starts
        taking the video or a rendition of an `on_demand` source, or the broadcast needs a new
        group: encode the next frame as a keyframe then. Waits while the broadcast is
        not published; raises RuntimeError once the broadcast was left or the session ended, and
        what kept the broadcast from being published or stopped publishing the source. One caller
        at a time: a call while another waits raises RuntimeError."""
        await self._while_publishing("keyframe_request", lambda source: source.keyframe_request())

    async def demand_change(self) -> _native.Demand:
        """`_native.MediaSource.demand_change`; waits while the broadcast is not published. Raises
        RuntimeError for a source added with `on_demand=False`, and once the broadcast was left or
        the session ended; raises what kept the broadcast from being published or stopped
        publishing the source. One caller at a time: a call while another waits raises
        RuntimeError."""
        if not self._on_demand:
            raise RuntimeError("the source was added with on_demand=False")
        return await self._while_publishing("demand_change", lambda source: source.demand_change())

    async def _while_publishing(self, kind: str, request: Callable[[_native.MediaSource], Awaitable[T]]) -> T:
        if kind in self._awaited:
            raise RuntimeError(f"{kind} is already awaited")
        self._awaited.add(kind)
        try:
            return await self._request_while_publishing(kind, request)
        finally:
            self._awaited.discard(kind)

    async def _request_while_publishing(
        self, kind: str, request: Callable[[_native.MediaSource], Awaitable[T]]
    ) -> T:
        built = asyncio.ensure_future(self._built.wait())
        try:
            await self._ended.until(built)
        finally:
            built.cancel()
        if self._ended.ended or self._source is None:
            raise self._stopped_error()
        answered = self._requests.get(kind)
        if answered is None:
            answered = self._requests[kind] = asyncio.ensure_future(request(self._source))
        await self._ended.until(answered)
        if not answered.done() or answered.cancelled():
            raise self._stopped_error()
        if self._requests.get(kind) is answered:
            del self._requests[kind]
        return answered.result()

    def _track_names(self) -> list[str]:
        audio = self._with_cmaf(self.audio) if self.audio is not None else []
        return [*self._with_cmaf(self.video), *audio, f"{self.video}_timeline"]

    def _implied_track_names(self) -> list[str]:
        return [CHAT] if self.video == DEFAULT_VIDEO or self.audio == DEFAULT_AUDIO else []

    def _with_cmaf(self, track: str) -> list[str]:
        return [track, f"{track}_cmaf"] if self._cmaf else [track]

    def _build(self, broadcast: _native.MediaBroadcast, session_ended: asyncio.Future[None]) -> None:
        source = broadcast.add_source(
            self.video,
            self.audio,
            label=self._label,
            video_bitrate=self._video_bitrate,
            video_framerate=self._video_framerate,
            cmaf=self._cmaf,
            on_demand=self._on_demand,
            audio_datagrams=self._audio_delivery == "datagram",
        )
        if self._video_codec is not None:
            source.configure_video(self._video_codec)
        if self._audio_config is not None:
            codec, sample_rate, channels, description = self._audio_config
            source.configure_audio(codec, sample_rate, channels, description=description)
        self._source = source
        self._session_ended = session_ended
        for rendition in self._renditions:
            rendition._build(source, session_ended, self._announced)
        self._built.set()

    def _stopped_error(self) -> BaseException:
        return self._ended.error() if self._ended.ended else RuntimeError("the media source stopped publishing")

    def _detach(
        self, error: Exception | None = None, *, failure: bool = False, raised: Callable[[], None] | None = None
    ) -> None:
        self._end(error or RuntimeError("the media source stopped publishing"), failure=failure, raised=raised)
        self._source = None
        for rendition in self._renditions:
            rendition._rendition = None

    def _natives(self) -> list[object]:
        """The native source and renditions; released, each drops the media it still queues."""
        return [self._source, *(rendition._rendition for rendition in self._renditions)]

    def _stop_with_session(self, _: BaseException) -> None:
        self._end(RuntimeError("the media source stopped publishing"), failure=False)

    def _end(self, error: BaseException, *, failure: bool, raised: Callable[[], None] | None = None) -> None:
        if self._ended.end(error, failure=failure, raised=raised) and failure:
            for rendition in self._renditions:
                rendition._ended.end(error, raised=raised)
        for answered in self._requests.values():
            answered.cancel()
        self._requests.clear()


class Rendition:
    """Another encoding of a `MediaSource`'s video. Frames pushed before the broadcast is
    published, the relay having accepted its namespace, or after it was left or the session ended,
    are dropped. Once publishing the rendition or its source failed, its configuration and pushes
    raise RuntimeError."""

    def __init__(self, name: str, options: dict):
        self._name = name
        self._options = options
        self._rendition: _native.Rendition | None = None
        self._session_ended: asyncio.Future[None] | None = None
        self._announced: asyncio.Event | None = None
        self._video_codec: str | None = None
        self._ended = Ended()

    @property
    def name(self) -> str:
        """Read-only, as the broadcast claimed the rendition's tracks by it."""
        return self._name

    def configure_video(self, codec: str) -> None:
        """As `MediaSource.configure_video`; it may differ from the video's codec."""
        _check_video_codec(codec)
        self._publish(lambda rendition: rendition.configure_video(codec))
        self._video_codec = codec

    def push_video(self, data: bytes, timestamp_micros: int) -> bool:
        """An encoded frame of the same picture as a video frame, at that frame's timestamp.
        Returns whether the native rendition took it, as `MediaSource.push_video` does. Raises
        RuntimeError before `configure_video`, and once publishing the rendition failed while the
        session was live."""
        if self._video_codec is None:
            raise RuntimeError("call configure_video first")
        return self._publish(lambda rendition: rendition.push_video(data, timestamp_micros), push=True)

    def _publish(self, call: Callable[[_native.Rendition], bool | None], *, push: bool = False) -> bool:
        if self._ended.failed:
            raise RuntimeError(f"rendition {self.name} stopped publishing") from self._ended.error()
        if (rendition := self._rendition) is None:
            return False
        if push and not (self._announced is not None and self._announced.is_set()):
            return False
        try:
            return _call_native(lambda: call(rendition), self._session_ended)
        except RuntimeError as failure:
            self._ended.end(failure)
            raise

    def _build(
        self, source: _native.MediaSource, session_ended: asyncio.Future[None], announced: asyncio.Event
    ) -> None:
        rendition = source.add_rendition(self.name, **self._options)
        if self._video_codec is not None:
            rendition.configure_video(self._video_codec)
        self._rendition = rendition
        self._session_ended = session_ended
        self._announced = announced


def _check_optional_unsigned(what: str, value: int | None, bits: int) -> None:
    if value is not None:
        _check_unsigned(what, value, bits)


def _check_unsigned(what: str, value: int, bits: int) -> None:
    try:
        number = operator.index(value)
    except TypeError:
        raise TypeError(f"{what} must be an integer: {value!r}") from None
    if not 0 <= number < 1 << bits:
        raise ValueError(f"{what} must be between 0 and {(1 << bits) - 1}: {value}")


def _check_type(what: str, value: object, kind: type) -> None:
    if not isinstance(value, kind):
        raise TypeError(f"{what} must be a {kind.__name__}: {value!r}")


def _check_video_codec(codec: str) -> None:
    if codec.split(".")[0] not in VIDEO_CODECS:
        raise ValueError(f"unsupported video codec: {codec}")


def _call_native(call: Callable[[], bool | None], session_ended: asyncio.Future[None] | None) -> bool:
    if session_ended is not None and session_ended.done():
        return False
    try:
        taken = call()
    except RuntimeError as error:
        if session_ended is not None and session_ended.done():
            logger.warning("media dropped: %s", error)
            return False
        raise
    return taken is not False

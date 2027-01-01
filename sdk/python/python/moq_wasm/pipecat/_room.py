import asyncio
import logging
import time
from collections.abc import Callable
from dataclasses import dataclass, field

from pipecat.frames.frames import UserImageRequestFrame

from moq_wasm._errors import SessionEnded
from moq_wasm._once import wait_through_cancellation
from moq_wasm._session import NamespaceWatch, Session, TrackWriter
from moq_wasm.codecs import OPUS_BITRATE, OPUS_SAMPLE_RATE, AudioLevel, OpusEncoder, VideoEncoder
from moq_wasm.media import (
    EventRecord,
    EventTimeline,
    LocalBroadcast,
    MediaSource,
    RemoteBroadcast,
    create_broadcast,
)
from moq_wasm.media._remote_broadcast import follow_watch
from moq_wasm.pipecat._participant import ParticipantReceiver, ParticipantSink, ReceiveOptions

logger = logging.getLogger("moq_wasm")

OPUS_FRAME_MICROS = 20_000
MAX_AUDIO_AHEAD_MICROS = 100_000


@dataclass(frozen=True)
class RoomOptions:
    room: list[str]
    participant_id: str
    receive: ReceiveOptions
    audio_out: bool
    video_out: bool
    video_out_codec: str
    video_out_size: tuple[int, int]
    video_out_framerate: int
    broadcast: list[str]
    audio_out_bitrate: int = OPUS_BITRATE
    audio_out_channels: int = 1
    video_out_bitrate: int | None = None
    data_out_tracks: dict[str, float] = field(default_factory=dict)
    event_timelines_out: dict[str, float] = field(default_factory=dict)
    empty_timeout: float | None = None


@dataclass(frozen=True)
class MoqWasmTrackObject:
    """An object to write on one of the transport's `data_out_tracks`, the `message` of an
    `OutputTransportMessageFrame`."""

    track: str
    payload: bytes
    new_group: bool = True


@dataclass(frozen=True)
class MoqWasmEventRecord:
    """A record to append to one of the transport's `event_timelines_out`, the `message` of an
    `OutputTransportMessageFrame`."""

    track: str
    record: EventRecord


class Room:
    def __init__(self, session: Session, options: RoomOptions, sink: ParticipantSink):
        self._session = session
        self._options = options
        self._sink = sink
        self._opened: _OpenedRoom | None = None
        self._audio_clock = _MediaClock()
        self._audio_generation = 0
        self._video_clock = _MediaClock()
        self._encoding = asyncio.Lock()
        self._users: set[object] = set()
        self._opening: asyncio.Task[_OpenedRoom] | None = None
        self._closing: asyncio.Task[None] | None = None
        self._receivers: dict[str, ParticipantReceiver] = {}
        self._audio_streaming = False

    async def start(self, user: object) -> None:
        self._users.add(user)
        if self._opening is None:
            self._opening = asyncio.create_task(self._start(self._closing))
        opening = self._opening
        try:
            await asyncio.shield(opening)
        except BaseException:
            self._users.discard(user)
            if not self._users and self._opening is opening:
                self._end()
            await self._torn_down()
            raise

    async def _start(self, closing: asyncio.Task[None] | None) -> "_OpenedRoom":
        if closing is not None:
            await asyncio.wait([closing])
        # A kept failure of this opening keeps these locals. Without the `del` it would also keep an
        # earlier failed teardown, and with it the encoders of an opening that has ended.
        del closing
        opened = _OpenedRoom()
        try:
            await self._open(opened)
            if self._opening is asyncio.current_task():
                self._opened = opened
            await self._sink.event("on_connected")
        except BaseException:
            rollback = asyncio.create_task(opened.close())
            if self._opening is asyncio.current_task():
                self._closing = rollback
                self._opening = None
                self._audio_streaming = False
            if self._opened is opened:
                self._opened = None
            await wait_through_cancellation([rollback])
            raise
        return opened

    async def stop(self, user: object) -> None:
        if user in self._users:
            self._users.discard(user)
            if not self._users:
                self._end()
        await self._torn_down()

    def _end(self) -> None:
        opening, self._opening = self._opening, None
        self._opened = None
        self._audio_streaming = False
        if opening is not None:
            self._closing = asyncio.create_task(self._close(opening, self._closing))

    async def _torn_down(self) -> None:
        closing = self._closing
        if not self._users and closing is not None:
            await asyncio.shield(closing)

    async def _close(self, opening: asyncio.Task["_OpenedRoom"], previous: asyncio.Task[None] | None) -> None:
        opening.cancel()
        await asyncio.gather(opening, return_exceptions=True)
        if previous is not None:
            await asyncio.wait([previous])
        opened = None if opening.cancelled() or opening.exception() is not None else opening.result()
        # The room keeps a failed teardown, and its traceback keeps these locals. Without the `del` it
        # would also keep an earlier failed teardown, and with it the encoders of an opening that has ended.
        del opening, previous
        if opened is None:
            return
        await opened.close()
        await self._sink.event("on_disconnected")

    async def _open(self, opened: "_OpenedRoom") -> None:
        options = self._options
        broadcast = create_broadcast(self._session, options.broadcast)
        if options.audio_out or options.video_out:
            opened.media = media = broadcast.add_media_source(
                label=options.participant_id,
                video_bitrate=options.video_out_bitrate,
                video_framerate=options.video_out_framerate,
            )
            if options.audio_out:
                opened.opus = self._new_opus_encoder()
                media.configure_audio("opus", OPUS_SAMPLE_RATE, options.audio_out_channels)
            if options.video_out:
                opened.video = video = VideoEncoder(
                    options.video_out_codec,
                    *options.video_out_size,
                    options.video_out_framerate,
                    options.video_out_bitrate,
                )
                media.configure_video(video.codec_string)
                opened.tasks.append(asyncio.create_task(self._answer_keyframe_requests(media, video)))
        opened.broadcast = entered = await broadcast.__aenter__()
        for name, retention in options.data_out_tracks.items():
            opened.data_writers[name] = entered.publish_track(name, retention_seconds=retention)
        for name, retention in options.event_timelines_out.items():
            opened.timelines[name] = entered.event_timeline(name, retention_seconds=retention)
        try:
            await entered.published()
        except RuntimeError as error:
            await self._sink.event("on_error", f"cannot publish {entered.namespace}", error)
            raise
        try:
            watch = await self._session.watch_namespaces(options.room)
        except RuntimeError as error:
            await self._sink.event("on_error", f"cannot follow the room {options.room}", error)
            raise
        opened.tasks.append(asyncio.create_task(self._follow_participants(watch)))

    def _new_opus_encoder(self) -> OpusEncoder:
        return OpusEncoder(self._options.audio_out_bitrate, self._options.audio_out_channels)

    @property
    def media_failed(self) -> bool:
        return self._opened is not None and self._opened.media_failed

    async def start_audio(self) -> None:
        self._audio_streaming = True
        for receiver in list(self._receivers.values()):
            await receiver.start_audio()

    async def write_audio(
        self, pcm: bytes, sample_rate: int, num_channels: int = 1, *, interruptible: bool = True
    ) -> bool:
        opened = self._opened
        if opened is None or opened.opus is None or not opened.takes_media():
            return False
        generation = self._audio_generation
        packets: list[tuple[bytes, AudioLevel, bool]] = []
        if interruptible and opened.opus_holds_interruptible is False:
            finished, opened.opus = opened.opus, self._new_opus_encoder()
            packets = [(packet, level, False) for packet, level in finished.finish_with_level()]
        opened.opus_holds_interruptible = interruptible
        packets.extend(
            (packet, level, interruptible)
            for packet, level in opened.opus.encode_with_level(pcm, sample_rate, num_channels)
        )
        for packet, level, packet_interruptible in packets:
            ahead = self._audio_clock.ahead_micros()
            if ahead > MAX_AUDIO_AHEAD_MICROS:
                await asyncio.sleep((ahead - MAX_AUDIO_AHEAD_MICROS) / 1_000_000)
            if packet_interruptible and generation != self._audio_generation:
                return False
            if not self._push_audio(opened, packet, level):
                return False
        return True

    def finish_audio(self) -> None:
        opened = self._opened
        if opened is None or opened.opus is None or opened.media_failed:
            return
        finished, opened.opus = opened.opus, self._new_opus_encoder()
        opened.opus_holds_interruptible = None
        for packet, level in finished.finish_with_level():
            self._push_audio(opened, packet, level)
        self._end_audio_group(opened)

    def _push_audio(self, opened: "_OpenedRoom", packet: bytes, level: AudioLevel) -> bool:
        taken = self._push_media(
            opened,
            lambda media: media.push_audio(
                packet,
                self._audio_clock.next(OPUS_FRAME_MICROS),
                level=level.level,
                voice_activity=level.voice_activity,
            ),
        )
        if taken:
            opened.audio_group_open = True
        return taken

    def _end_audio_group(self, opened: "_OpenedRoom") -> None:
        if not opened.audio_group_open:
            return
        try:
            if opened.media is not None and opened.takes_media():
                self._push_media(opened, lambda media: media.end_audio_group())
        finally:
            opened.audio_group_open = False

    def interrupt_audio(self) -> None:
        self._audio_generation += 1
        opened = self._opened
        if opened is None:
            return
        if opened.opus is not None and opened.opus_holds_interruptible:
            opened.opus = self._new_opus_encoder()
            opened.opus_holds_interruptible = None
        self._end_audio_group(opened)

    def speech_end_micros(self, pending_micros: float) -> int | None:
        opened = self._opened
        if opened is None or opened.opus is None:
            return None
        next_packet = self._audio_clock.following(OPUS_FRAME_MICROS)
        return next_packet + round(opened.opus.held_micros + pending_micros)

    async def write_picture(
        self, image: bytes, size: tuple[int, int], color_format: str, *, timestamp_micros: int | None = None
    ) -> bool:
        opened = self._opened
        if opened is None or opened.video is None or not opened.takes_media():
            return False
        video = opened.video
        await self._encoding.acquire()
        dropped = False
        pushed = True
        failure: RuntimeError | None = None

        def finished(encoded: asyncio.Future[list[bytes]]) -> None:
            nonlocal failure, pushed
            try:
                if encoded.cancelled() or encoded.exception() is not None or dropped:
                    if dropped:
                        video.request_keyframe()
                    return
                for packet in encoded.result():
                    timestamp = self._video_clock.next(1, at=timestamp_micros)
                    if not self._push_media(opened, lambda media: media.push_video(packet, timestamp)):
                        pushed = False
                        return
            except RuntimeError as error:
                failure = error
            finally:
                self._encoding.release()

        encoding = asyncio.ensure_future(asyncio.to_thread(video.encode, image, size, color_format))
        encoding.add_done_callback(finished)
        try:
            await asyncio.shield(encoding)
        except asyncio.CancelledError:
            dropped = True
            raise
        if failure is not None:
            raise failure
        return pushed

    @staticmethod
    def _push_media(opened: "_OpenedRoom", push: Callable[[MediaSource], bool]) -> bool:
        if opened.media is None or opened.media_failed:
            return False
        try:
            return push(opened.media)
        except RuntimeError:
            opened.media_failed = True
            raise

    async def write_message(self, message: object) -> bool:
        opened = self._opened
        if opened is None:
            return False
        if isinstance(message, MoqWasmTrackObject) and message.track in opened.data_writers:
            await opened.data_writers[message.track].write(message.payload, new_group=message.new_group)
            return True
        if isinstance(message, MoqWasmEventRecord) and message.track in opened.timelines:
            await opened.timelines[message.track].append(message.record)
            return True
        return False

    async def capture(self, participant_id: str, source: str, framerate: float) -> None:
        receiver = self._receivers.get(participant_id)
        if receiver is None:
            logger.warning("cannot capture %s of %s: not in the room", source, participant_id)
            return
        await receiver.capture(source, framerate)

    async def release(self, participant_id: str, source: str) -> None:
        receiver = self._receivers.get(participant_id)
        if receiver is not None:
            await receiver.release(source)

    async def request_image(self, request: UserImageRequestFrame) -> None:
        receiver = self._receivers.get(request.user_id)
        if receiver is None:
            await self._sink.answer_image_requests([request], f"no participant {request.user_id}")
            return
        await receiver.request_image(request)

    async def _follow_participants(self, watch: NamespaceWatch) -> None:
        try:
            await follow_watch(
                self._session, watch, self._follow, filter=self._is_participant, empty_timeout=self._options.empty_timeout
            )
        except SessionEnded:
            return
        await self._sink.event("on_room_empty")

    def _is_participant(self, namespace: list[str]) -> bool:
        room = self._options.room
        return len(namespace) == len(room) + 1 and namespace[: len(room)] == room

    async def _answer_keyframe_requests(self, media: MediaSource, encoder: VideoEncoder) -> None:
        try:
            while True:
                await media.keyframe_request()
                encoder.request_keyframe()
        except RuntimeError as error:
            logger.info("keyframe requests ended: %s", error)

    async def _follow(self, remote: RemoteBroadcast) -> None:
        participant_id = remote.namespace[-1]
        receiver = ParticipantReceiver(remote, self._options.receive, self._sink, stream_audio=self._audio_streaming)
        self._receivers[participant_id] = receiver
        await self._sink.event("on_client_connected", participant_id)
        try:
            await receiver.run()
        finally:
            if self._receivers.get(participant_id) is receiver:
                del self._receivers[participant_id]
            await self._sink.event("on_client_disconnected", participant_id)


class _OpenedRoom:
    def __init__(self):
        self.broadcast: LocalBroadcast | None = None
        self.media: MediaSource | None = None
        self.opus: OpusEncoder | None = None
        self.opus_holds_interruptible: bool | None = None
        self.audio_group_open = False
        self.video: VideoEncoder | None = None
        self.media_failed = False
        self.tasks: list[asyncio.Task] = []
        self.data_writers: dict[str, TrackWriter] = {}
        self.timelines: dict[str, EventTimeline] = {}

    def takes_media(self) -> bool:
        return self.media is not None and not self.media_failed and not self.media._drops_pushes()

    async def close(self) -> None:
        for task in self.tasks:
            task.cancel()
        await asyncio.gather(*self.tasks, return_exceptions=True)
        self.tasks.clear()
        self.data_writers.clear()
        self.timelines.clear()
        broadcast, self.broadcast = self.broadcast, None
        if broadcast is not None:
            await broadcast.__aexit__(None, None, None)


class _MediaClock:
    def __init__(self):
        self._last: int | None = None

    def next(self, duration_micros: int, *, at: int | None = None) -> int:
        if at is None:
            timestamp = self.following(duration_micros)
        else:
            timestamp = at if self._last is None else max(at, self._last + 1)
        self._last = timestamp
        return timestamp

    def following(self, duration_micros: int) -> int:
        now = _now_micros()
        return now if self._last is None else max(self._last + duration_micros, now)

    def ahead_micros(self) -> int:
        return 0 if self._last is None else self._last - _now_micros()


_WALL_MINUS_MONOTONIC_NS = time.time_ns() - time.monotonic_ns()


def _now_micros() -> int:
    return (time.monotonic_ns() + _WALL_MINUS_MONOTONIC_NS) // 1000

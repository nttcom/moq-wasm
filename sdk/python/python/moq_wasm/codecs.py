"""PyAV codecs for the media of LOC tracks. Needs the `codecs` extra, `moq-wasm[codecs]`: the wheel
carries no codec of its own (docs/architecture/python/sdk.md "No codec in the wheel")."""

import asyncio
import functools
import logging
import math
import operator
import time
from collections import deque
from collections.abc import AsyncIterable, Awaitable, Callable
from dataclasses import dataclass, replace
from fractions import Fraction
from typing import cast

import av
import numpy as np
from av.error import FFmpegError
from av.video.frame import PictureType

from moq_wasm._native import Location, NoiseSuppressor, Object
from moq_wasm._once import in_thread, retrieve, wait_through_cancellation
from moq_wasm.media import Following, RemoteBroadcast
from moq_wasm.media._remote_broadcast import DEFAULT_DELIVERY_TIMEOUT_SECONDS, _Objects

logger = logging.getLogger("moq_wasm")

OPUS_SAMPLE_RATE = 48_000
PCM_LAYOUTS = {1: "mono", 2: "stereo"}
OPUS_BITRATE = 32_000
VOICE_ACTIVITY_MAX_LEVEL = 50
QUIETEST_LEVEL = 127

END_OF_GROUP_STATUS = 3
VIDEO_CONFIG_ID = 0x0D
MAX_OPEN_GROUPS = 4
FINISHED_GROUPS_KEPT = 16
MAX_HELD_OBJECTS = 5
MAX_HELD_BYTES = 4 * 1024 * 1024
MAX_REFUSED_OBJECTS = 3
LENGTH_PREFIXED_CODECS = ("avc1", "avc3", "hvc1", "hev1")
START_CODE = b"\x00\x00\x00\x01"
SHORT_START_CODE = b"\x00\x00\x01"
H264_SPS = 7
HEVC_SPS = 33

# A video codec string's first element, as the catalog writes it, to the PyAV decoders that decode
# it in software, the preferred first. FFmpeg's own AV1 decoder (`av1`) is left out: it decodes only
# through a hardware accelerator, which PyAV does not set up, and refuses every packet otherwise.
VIDEO_DECODERS = {
    "avc1": ("h264",),
    "avc3": ("h264",),
    "hvc1": ("hevc",),
    "hev1": ("hevc",),
    "vp8": ("vp8", "libvpx"),
    "vp09": ("vp9", "libvpx-vp9"),
    "av01": ("libdav1d", "libaom-av1"),
}
# Decoders forced to single-threaded mode: dav1d worker threads release packet payloads/opaque
# references asynchronously while acquiring the GIL, deadlocking against decoder teardown under GIL.
THREADLESS_DECODERS = ("libdav1d",)


def _decoder_name(codec: str) -> str | None:
    family = codec.split(".")[0]
    return _family_decoder_name(family) if family in VIDEO_DECODERS else None


@functools.cache
def _family_decoder_name(family: str) -> str | None:
    for name in VIDEO_DECODERS[family]:
        try:
            av.Codec(name, "r")
        except ValueError:
            continue
        return name
    return None


def _is_opus_silence(packet: bytes) -> bool:
    """Whether the packet is the DTX one (RFC 6716 §2.1.9) a microphone that skips its silence sends
    in place of it, of a table of contents and at most one more byte."""
    return 1 <= len(packet) <= 2


class OpusDecoder:
    """Turns the Opus packets of a LOC audio track into 16-bit PCM at `sample_rate` with `channels`
    interleaved channels, mono or stereo, mixed from the track's own. Raises ValueError for another
    channel count."""

    def __init__(self, sample_rate: int, channels: int = 1):
        self._channels = channels
        # `kind` types the context as audio, which PyAV 15 does not for
        # `CodecContext.create("opus")`.
        self._decoder = av.Codec("opus", "r").create("audio")
        self._resampler = av.AudioResampler(format="s16", layout=_pcm_layout(channels), rate=sample_rate)

    def decode(self, packet: bytes) -> bytes:
        return b"".join(
            bytes(resampled.planes[0])[: resampled.samples * self._channels * 2]
            for decoded in self._decoder.decode(av.Packet(packet))
            for resampled in self._resampler.resample(decoded)
        )


class _PcmResampler:
    def __init__(self, sample_rate: int, num_channels: int):
        self._layout = _pcm_layout(num_channels)
        self._rate = sample_rate
        # A resampler takes the layout and rate of its first frame only, so each input layout and
        # rate gets one of its own.
        self._resampler: av.AudioResampler | None = None
        self._input: tuple[str, int] | None = None
        self._samples_in = 0.0
        self._samples_out = 0

    def resample(self, pcm: bytes, sample_rate: int, num_channels: int = 1) -> bytes:
        layout = _pcm_layout(num_channels)
        sample_rate = _pcm_rate(sample_rate)
        if not pcm:
            return b""
        frame = av.AudioFrame.from_ndarray(np.frombuffer(pcm, np.int16).reshape(1, -1), format="s16", layout=layout)
        frame.sample_rate = sample_rate
        drained = b""
        if self._resampler is None or self._input != (layout, sample_rate):
            drained = self._drain()
            self._resampler = av.AudioResampler(format="s16", layout=self._layout, rate=self._rate)
            self._input = (layout, sample_rate)
        self._samples_in += frame.samples * self._rate / sample_rate
        return drained + self._take(self._resampler.resample(frame))

    def flush(self) -> bytes:
        pcm = self._drain()
        pcm += bytes(self.held_samples * self._channels * 2)
        self.reset()
        return pcm

    @property
    def held_samples(self) -> int:
        return max(round(self._samples_in) - self._samples_out, 0)

    def reset(self) -> None:
        self._resampler = None
        self._input = None
        self._samples_in = 0.0
        self._samples_out = 0

    @property
    def _channels(self) -> int:
        return 2 if self._layout == "stereo" else 1

    def _drain(self) -> bytes:
        """The samples the resampler holds, up to the input's duration; the resampler takes no
        more. A resampler gives nothing of an input shorter than its filter, even flushed, so it is
        given 20 ms of silence first, and what comes of the silence is dropped."""
        if self._resampler is None or self._input is None:
            return b""
        layout, sample_rate = self._input
        channels = 2 if layout == "stereo" else 1
        padding = np.zeros((1, sample_rate // 50 * channels), np.int16)
        silence = av.AudioFrame.from_ndarray(padding, format="s16", layout=layout)
        silence.sample_rate = sample_rate
        drained = [*self._resampler.resample(silence), *self._resampler.resample(None)]
        self._resampler = None
        return self._take(drained, limit=round(self._samples_in) - self._samples_out)

    def _take(self, resampled: list[av.AudioFrame], limit: int | None = None) -> bytes:
        pcm = b""
        for frame in resampled:
            samples = frame.to_ndarray()[:, : frame.samples * self._channels]
            if limit is not None:
                samples = samples[:, : max(limit, 0) * self._channels]
                limit -= samples.shape[1] // self._channels
            pcm += samples.tobytes()
            self._samples_out += samples.shape[1] // self._channels
        return pcm


def _pcm_rate(sample_rate: int) -> int:
    try:
        rate = operator.index(sample_rate)
    except TypeError:
        rate = 0
    if rate <= 0:
        raise ValueError(f"the sample rate must be a positive integer: {sample_rate!r}")
    return rate


def _pcm_layout(num_channels: int) -> str:
    layout = PCM_LAYOUTS.get(num_channels)
    if layout is None:
        raise ValueError(f"cannot take {num_channels} channels: give mono or stereo PCM")
    return layout


def _opus_lookahead(extradata: bytes | None) -> int:
    """The libopus encoder's lookahead at OPUS_SAMPLE_RATE, from its OpusHead extradata
    (RFC 7845 §5.1)."""
    if extradata is None or not extradata.startswith(b"OpusHead") or len(extradata) < 12:
        raise RuntimeError("the libopus encoder did not provide OpusHead extradata")
    return int.from_bytes(extradata[10:12], "little")


@dataclass(frozen=True)
class AudioLevel:
    """An RFC 6464 §3 audio level: `level` in -dBov, from 0 (loudest) to 127 (silence), and
    `voice_activity`, the V bit."""

    level: int
    voice_activity: bool


def _audio_level_of_samples(samples: np.ndarray) -> AudioLevel:
    """The `AudioLevel` of normalized samples in [-1, 1]: RMS in -dBov rounded to the nearest
    level, clamped to 0-127, with voice activity up to level 50."""
    flat = np.asarray(samples, dtype=np.float64).ravel()
    rms = math.sqrt(float(np.dot(flat, flat)) / flat.size) if flat.size else 0.0
    if rms > 0:
        level = 0 if math.isinf(rms) else min(QUIETEST_LEVEL, math.floor(-20 * math.log10(rms) + 0.5))
    else:
        level = QUIETEST_LEVEL
    return AudioLevel(max(0, level), level <= VOICE_ACTIVITY_MAX_LEVEL)


def _audio_level_of_pcm(samples: np.ndarray) -> AudioLevel:
    return _audio_level_of_samples(samples.astype(np.float32) / np.float32(32768.0))


class OpusEncoder:
    """Turns 16-bit PCM at any rate into 20 ms Opus packets at 48 kHz of `channels` channels, mono
    or stereo, at `bitrate` bits a second. Raises ValueError for another channel count. With
    `noise_suppression`, RNNoise removes steady background noise before encoding, 10 ms behind the
    input; it keeps voices."""

    def __init__(self, bitrate: int = OPUS_BITRATE, channels: int = 1, *, noise_suppression: bool = False):
        self._layout = _pcm_layout(channels)
        self._channels = channels
        self._encoder = av.CodecContext.create("libopus", "w")
        self._encoder.sample_rate = OPUS_SAMPLE_RATE
        self._encoder.layout = self._layout
        self._encoder.format = "s16"
        self._encoder.bit_rate = bitrate
        self._encoder.open()
        self._resampler = _PcmResampler(OPUS_SAMPLE_RATE, channels)
        self._suppressor = NoiseSuppressor(channels) if noise_suppression else None
        self._suppressor_held = 0
        self._fifo = av.AudioFifo()
        self.frame_samples = self._encoder.frame_size
        self._lookahead = np.zeros(_opus_lookahead(self._encoder.extradata) * channels, np.int16)

    def encode(self, pcm: bytes, sample_rate: int, num_channels: int = 1) -> list[bytes]:
        """Returns the packets `pcm`, 16-bit PCM at `sample_rate` with `num_channels` interleaved
        channels, downmixed or upmixed to the encoder's, completes; the samples short of a packet
        wait for the next call. The layout and rate may change from one call to the next. Raises
        ValueError, taking none of `pcm`, for more than two channels and for a `sample_rate` that is
        not a positive integer."""
        return [packet for packet, _ in self.encode_with_level(pcm, sample_rate, num_channels)]

    def encode_with_level(
        self, pcm: bytes, sample_rate: int, num_channels: int = 1
    ) -> list[tuple[bytes, AudioLevel]]:
        """As `encode`, each packet paired with the LOC Audio Level (draft-ietf-moq-loc-04
        §2.3.3.2) of the 20 ms of PCM it decodes to: the encoder's lookahead leads the first
        packet with silence, each later packet starts with the previous frame's last lookahead
        samples, and the flush packet ends with silence."""
        self._write(self._resampler.resample(pcm, sample_rate, num_channels))
        return self._encode_fifo()

    def finish(self) -> list[bytes]:
        """The packets of the samples the encoder still holds, at the end of a stream: at least the
        input's duration, the last packet padded with silence. The encoder takes no more PCM after
        it."""
        return [packet for packet, _ in self.finish_with_level()]

    def finish_with_level(self) -> list[tuple[bytes, AudioLevel]]:
        """As `finish`, each packet paired with the LOC Audio Level (draft-ietf-moq-loc-04
        §2.3.3.2) of the 20 ms of PCM it decodes to: the last frame's lookahead samples followed
        by silence."""
        self._write(self._resampler.flush())
        if self._suppressor is not None:
            self._write(bytes(NoiseSuppressor.LATENCY_SAMPLES * self._channels * 2))
        self._write(bytes(-self._fifo.samples % self.frame_samples * self._channels * 2))
        self._suppressor_held = 0
        packets = self._encode_fifo()
        for packet in self._encoder.encode(None):
            packets.append((bytes(packet), self._flush_level()))
        return packets

    @property
    def held_micros(self) -> float:
        """Microseconds of the PCM taken that no packet returned yet carries: the samples short of
        a packet and those the resampler and the noise suppressor hold back."""
        held = self._fifo.samples + self._resampler.held_samples + self._suppressor_held
        return held * 1_000_000 / OPUS_SAMPLE_RATE

    def _write(self, pcm: bytes) -> None:
        if not pcm:
            return
        if self._suppressor is not None:
            pcm = self._suppressor.process(pcm)
            taken = len(pcm) // (2 * self._channels)
            self._suppressor_held = min(self._suppressor_held + taken, NoiseSuppressor.LATENCY_SAMPLES)
        frame = av.AudioFrame.from_ndarray(
            np.frombuffer(pcm, np.int16).reshape(1, -1), format="s16", layout=self._layout
        )
        frame.sample_rate = OPUS_SAMPLE_RATE
        self._fifo.write(frame)

    def _encode_fifo(self) -> list[tuple[bytes, AudioLevel]]:
        packets: list[tuple[bytes, AudioLevel]] = []
        while (chunk := self._fifo.read(self.frame_samples)) is not None:
            chunk.pts = None
            samples = chunk.to_ndarray().reshape(-1)
            level = self._encoded_frame_level(samples)
            packets.extend((bytes(packet), level) for packet in self._encoder.encode(chunk))
        return packets

    def _encoded_frame_level(self, samples: np.ndarray) -> AudioLevel:
        head = len(samples) - len(self._lookahead)
        level = _audio_level_of_pcm(np.concatenate((self._lookahead, samples[:head])))
        self._lookahead = samples[head:]
        return level

    def _flush_level(self) -> AudioLevel:
        tail = np.zeros(self.frame_samples * self._channels - len(self._lookahead), np.int16)
        level = _audio_level_of_pcm(np.concatenate((self._lookahead, tail)))
        self._lookahead = np.zeros_like(self._lookahead)
        return level


class VideoDecoder:
    """Decodes one LOC video group into pictures (create one per group; mid-group joins yield nothing).

    With B-frames, frames may be delayed and finalized by `flush()`, each paired with its input `Location`.
    `config` is the LOC Video Config extradata (e.g. H.264 `avcC` / H.265 `hvcC`).
    """

    def __init__(self, codec: str, config: bytes | None = None):
        name = _decoder_name(codec)
        if name is None:
            raise ValueError(f"no decoder for video codec {codec}")
        self._decoder = cast(av.VideoCodecContext, av.CodecContext.create(name, "r"))
        if name in THREADLESS_DECODERS:
            self._decoder.thread_count = 1
        if config is not None:
            self._decoder.extradata = config
        self._decoder.copy_opaque = True
        self._next_pts = 0

    def decode(self, payload: bytes, location: Location | None = None) -> list[tuple[av.VideoFrame, Location | None]]:
        """The pictures the object completes, in presentation order, each with the `location` of
        the object it was decoded from; none for an object the decoder refuses."""
        try:
            return self._decode(payload, location)
        except FFmpegError:
            return []

    def _decode(self, payload: bytes, location: Location | None) -> list[tuple[av.VideoFrame, Location | None]]:
        packet = av.Packet(payload)
        packet.pts = self._next_pts
        packet.opaque = location
        self._next_pts += 1
        return self._located(self._decoder.decode(packet))

    def flush(self) -> list[tuple[av.VideoFrame, Location | None]]:
        """The pictures the decoder still holds, at the end of the group."""
        try:
            return self._located(self._decoder.decode(None))
        except FFmpegError:
            return []

    def _located(self, pictures: list[av.VideoFrame]) -> list[tuple[av.VideoFrame, Location | None]]:
        return [(picture, cast(Location | None, picture.opaque)) for picture in pictures if picture.pts is not None]


class _Group:
    def __init__(self, codec: str, config: bytes | None, from_keyframe: bool, unconfigured: Callable[[], None]):
        self._codec = codec
        self._unconfigured = unconfigured
        family = codec.split(".")[0]
        self._length_prefixed = family in LENGTH_PREFIXED_CODECS
        self._hevc = family in ("hvc1", "hev1")
        self._in_band_parameter_sets = False
        self._framed_annex_b: bool | None = None
        self.config = config
        self._decoder = VideoDecoder(codec, config)
        self._from_keyframe = from_keyframe
        self._refused_in_a_row = 0
        self._refusal: FFmpegError | None = None
        self._pictured = False

    def decode(
        self, payload: bytes, location: Location, config: bytes | None
    ) -> list[tuple[av.VideoFrame, Location | None]]:
        held_back = []
        if config is not None and config != self.config:
            held_back = self._decoder.flush()
            self._pictured = self._pictured or bool(held_back)
            self.config = config
            self._decoder = VideoDecoder(self._codec, config)
        if self.config is None and self._length_prefixed:
            annex_b = self._annex_b(payload)
            if annex_b is None:
                if self._from_keyframe:
                    self._unconfigured()
                return held_back
            payload = annex_b
        try:
            pictures = self._decoder._decode(payload, location)
        except FFmpegError as error:
            self._refused_in_a_row += 1
            self._refusal = error
            if self._from_keyframe and self._refused_in_a_row >= MAX_REFUSED_OBJECTS:
                raise
            return held_back
        self._refused_in_a_row = 0
        self._pictured = self._pictured or bool(pictures)
        return held_back + pictures

    def _annex_b(self, payload: bytes) -> bytes | None:
        units = _length_prefixed_units(payload)
        annex_b = payload.startswith((SHORT_START_CODE, START_CODE))
        if annex_b and units is not None:
            framed = self._framed_annex_b
            annex_b = payload.startswith(START_CODE) if framed is None else framed
        if annex_b or units is not None:
            self._framed_annex_b = annex_b
        if annex_b:
            return payload
        if units is None:
            return None
        self._in_band_parameter_sets = self._in_band_parameter_sets or any(map(self._is_sps, units))
        return b"".join(START_CODE + unit for unit in units) if self._in_band_parameter_sets else None

    def _is_sps(self, unit: bytes) -> bool:
        if self._hevc:
            return unit[0] >> 1 & 0x3F == HEVC_SPS
        return unit[0] & 0x1F == H264_SPS

    def flush(self) -> list[tuple[av.VideoFrame, Location | None]]:
        pictures = self._decoder.flush()
        if self._from_keyframe and not (self._pictured or pictures) and self._refusal is not None:
            raise self._refusal
        return pictures


@dataclass(frozen=True)
class _PassedConfig:
    config: bytes | None
    supplier: int


@dataclass(frozen=True)
class DecodedPicture:
    picture: av.VideoFrame
    location: Location
    """The Location of the object the picture was decoded from."""
    decoded_at: float
    """`time.monotonic()` when it was decoded."""
    largest: Location | None = None
    """For a picture `follow_pictures` decoded, the Largest Location the SUBSCRIBE_OK of its
    subscription reported: the pictures before it were replayed from what the relay held, older
    than the subscription. None from `decode_pictures`, and for a track that had no object when it
    was subscribed to."""


def decode_pictures(
    objects: AsyncIterable[Object], codec: str, *, interval: float = 0.0, config: bytes | None = None
) -> Following[DecodedPicture]:
    """Decode a single LOC video subscription in a worker thread, yielding pictures in presentation order
    within each group (throttled to at most one every `interval` seconds; overlapping subgroups or
    config-change re-decodes can interleave or repeat across groups). Use `follow_pictures()` across resubscriptions.

    - **Config**: groups inherit the previous group's LOC Video Config (holding up to `MAX_HELD_OBJECTS` /
      `MAX_HELD_BYTES` while waiting for an out-of-order predecessor, falling back to `config`, e.g.
      `Catalog.init_data`) and re-decode if a provisional config changes. Length-prefixed H.264/H.265
      frames arriving before parameter sets or a config are skipped with one warning.
    - **Errors**: raises `ValueError` immediately for unsupported `codec`, and `av.error.FFmpegError` on
      read if a keyframe-joined group fails to decode.
    - **Lifecycle**: each group gets its own `VideoDecoder` (flushed on End-of-Group, after
      `MAX_OPEN_GROUPS` newer groups, or at EOF; `follow()` / `subscriptions()` yield End-of-Group
      only with `end_of_group=True`). Does not close `objects`; timing out a read can cancel
      an async generator (use `Subscription`, `RemoteBroadcast.subscriptions()`, or `follow_pictures()`
      with timeouts). `aclose()` stops reads immediately and returns once any in-flight worker step finishes,
      with the decoders and the pictures it decoded freed.
    """
    return _DecodedPictures(objects, codec, interval, config)


class _DecodedPictures(Following[DecodedPicture]):
    _interrupts = False

    def __init__(self, objects: AsyncIterable[Object], codec: str, interval: float, config: bytes | None):
        super().__init__("the pictures")
        self._decoder: _PictureDecoder | None = _PictureDecoder(codec, interval, config)
        self._objects = aiter(objects)
        self._objects_ended = False
        self._decoding: asyncio.Future[list[DecodedPicture]] | None = None
        self._pictures: deque[DecodedPicture] = deque()

    async def _next(self) -> DecodedPicture:
        while not self._pictures:
            decoding = self._decoding
            if decoding is None:
                if self._objects_ended or self._closing.started:
                    raise StopAsyncIteration
                try:
                    video_object = await anext(self._objects)
                except StopAsyncIteration:
                    self._objects_ended = True
                    video_object = None
                decoder = self._decoder
                if decoder is None or self._closing.started:
                    raise StopAsyncIteration
                step = decoder.finish if video_object is None else functools.partial(decoder.take, video_object)
                decoding = self._decoding = in_thread(step)
                decoding.add_done_callback(retrieve)
                # The read may wait on the next object once this one gave no picture: it holds no
                # decoder meanwhile, so closing the decoding frees it.
                del decoder, step
            await asyncio.wait([decoding])
            if self._closing.started:
                raise StopAsyncIteration
            self._decoding = None
            self._pictures.extend(decoding.result())
        return self._pictures.popleft()

    async def _release(self) -> None:
        decoding = self._decoding
        self._decoder = None
        self._decoding = None
        self._pictures.clear()
        if decoding is not None:
            await wait_through_cancellation([decoding])


class _PictureDecoder:
    def __init__(self, codec: str, interval: float, initial_config: bytes | None):
        VideoDecoder(codec)
        self._codec = codec
        self._interval = interval
        self._initial_config = initial_config
        self._next_picture_at = 0.0
        self._groups: dict[int, _Group | list[Object]] = {}
        self._finished: deque[int] = deque(maxlen=FINISHED_GROUPS_KEPT)
        self._configs: dict[int, _PassedConfig] = {}
        self._provisional: dict[int, list[Object]] = {}
        self._carries_configs = False
        self._warned_unconfigured = False

    def take(self, video_object: Object) -> list[DecodedPicture]:
        groups = self._groups
        group_id = video_object.group_id
        if video_object.status is not None:
            return self._finish(group_id) if video_object.status == END_OF_GROUP_STATUS else []
        if group_id in self._finished:
            return []
        config = _video_config(video_object.extension_headers)
        self._carries_configs = self._carries_configs or config is not None
        group = groups.get(group_id)
        if isinstance(group, _Group):
            return self._decode(group, video_object)
        pictures = []
        if group is None:
            holding = sorted(held_id for held_id, held in groups.items() if isinstance(held, list) and held_id < group_id)
            for held_id in holding:
                pictures.extend(self._release(held_id))
            if len(groups) >= MAX_OPEN_GROUPS:
                pictures.extend(self._finish(next(iter(groups))))
            first = all(seen > group_id for seen in (*self._configs, *self._finished))
            if config is None and self._carries_configs and not first and group_id - 1 not in (*self._configs, *self._finished):
                group = groups[group_id] = []
            else:
                pictures.extend(self._start(group_id, [video_object]))
        if isinstance(group, list):
            if config is not None:
                pictures.extend(self._start(group_id, [video_object]))
            else:
                group.append(video_object)
                if len(group) >= MAX_HELD_OBJECTS or _payload_bytes(group) >= MAX_HELD_BYTES:
                    pictures.extend(self._release(group_id))
        return pictures

    def finish(self) -> list[DecodedPicture]:
        pictures = []
        while self._groups:
            pictures.extend(self._finish(min(self._groups)))
        return pictures

    def _unconfigured(self) -> None:
        if not self._warned_unconfigured:
            self._warned_unconfigured = True
            logger.warning(
                "%s objects skipped until a group carries its Video Config: they are length-prefixed "
                "without their parameter sets in band, and the subscription joined past the object "
                "carrying it with none given beforehand",
                self._codec,
            )

    def _sampled(self, pictures: list[tuple[av.VideoFrame, Location | None]]) -> list[DecodedPicture]:
        decoded_at = time.monotonic()
        passed = []
        for picture, location in pictures:
            if location is None or decoded_at < self._next_picture_at:
                continue
            self._next_picture_at = decoded_at + self._interval
            passed.append(DecodedPicture(picture, location, decoded_at))
        return passed

    def _remember(self, group_id: int, passed: _PassedConfig) -> None:
        self._configs[group_id] = passed
        if len(self._configs) > FINISHED_GROUPS_KEPT + MAX_OPEN_GROUPS:
            del self._configs[min(self._configs)]

    def _supplier(self, group_id: int) -> int:
        passed = self._configs.get(group_id)
        return group_id if passed is None else passed.supplier

    def _inherited(self, group_id: int) -> _PassedConfig:
        configs = self._configs
        earlier = [earlier_id for earlier_id, passed in configs.items() if earlier_id < group_id and passed.config is not None]
        return configs[max(earlier)] if earlier else _PassedConfig(self._initial_config, -1)

    def _decode(self, group: _Group, video_object: Object) -> list[DecodedPicture]:
        group_id = video_object.group_id
        location = Location(group_id, video_object.object_id)
        config = _video_config(video_object.extension_headers)
        previous = group.config
        supplied = config is not None and self._supplier(group_id) != group_id
        pictures = group.decode(video_object.payload, location, config)
        if config is not None or self._supplier(group_id) == group_id:
            self._remember(group_id, _PassedConfig(group.config, group_id))
        kept = self._provisional.get(group_id)
        if kept is not None:
            kept.append(video_object)
            if config is not None or len(kept) > MAX_HELD_OBJECTS or _payload_bytes(kept) > MAX_HELD_BYTES:
                del self._provisional[group_id]
        decoded = self._sampled(pictures)
        if group.config != previous or supplied:
            decoded.extend(self._reconfigure(group_id, group.config))
        return decoded

    def _reconfigure(self, group_id: int, config: bytes | None) -> list[DecodedPicture]:
        passing = self._supplier(group_id)
        pictures = []
        for later_id, passed in sorted(self._configs.items()):
            if later_id <= group_id or passed.supplier == later_id or passed.supplier > passing:
                continue
            self._remember(later_id, _PassedConfig(config, passing))
            if passed.config == config:
                continue
            kept = self._provisional.get(later_id)
            if not kept or not isinstance(self._groups.get(later_id), _Group):
                continue
            group = self._groups[later_id] = _Group(self._codec, config, kept[0].object_id == 0, self._unconfigured)
            for video_object in kept:
                location = Location(later_id, video_object.object_id)
                pictures.extend(group.decode(video_object.payload, location, None))
        return self._sampled(pictures)

    def _start(self, group_id: int, held: list[Object]) -> list[DecodedPicture]:
        passed = _PassedConfig(_video_config(held[0].extension_headers), group_id)
        own = passed.config is not None
        if not own:
            passed = self._inherited(group_id)
        group = self._groups[group_id] = _Group(self._codec, passed.config, held[0].object_id == 0 or own, self._unconfigured)
        self._remember(group_id, passed)
        if not own and isinstance(self._groups.get(group_id - 1), _Group):
            self._provisional[group_id] = []
        decoded = []
        for video_object in held:
            decoded.extend(self._decode(group, video_object))
        passing = self._configs[group_id].config if group_id in self._configs else group.config
        decoded.extend(self._reconfigure(group_id, passing))
        return decoded + self._release(group_id + 1)

    def _release(self, group_id: int) -> list[DecodedPicture]:
        held = self._groups.get(group_id)
        return self._start(group_id, held) if isinstance(held, list) else []

    def _finish(self, group_id: int) -> list[DecodedPicture]:
        decoded = self._release(group_id)
        self._finished.append(group_id)
        self._provisional.pop(group_id, None)
        self._provisional.pop(group_id + 1, None)
        group = self._groups.pop(group_id, None)
        if group is not None:
            decoded.extend(self._sampled(cast(_Group, group).flush()))
        return decoded + self._release(group_id + 1)


def follow_pictures(
    remote: RemoteBroadcast,
    name: str,
    codec: str,
    *,
    namespace: list[str] | None = None,
    interval: float = 0.0,
    on_subscribed: Callable[[], Awaitable[None]] | None = None,
    config: bytes | None = None,
) -> "FollowedPictures":
    """Follow and decode LOC video track `name` across resubscriptions (`from_group_start=True`).

    Runs a fresh `decode_pictures()` per subscription while carrying forward the newest learned Video
    Config (accessible via `FollowedPictures.config`, falling back to `config`).
    Raises `ValueError` for unsupported `codec`; reads raise `SessionEnded` or `FFmpegError`.
    Use with `contextlib.aclosing`.
    """
    return FollowedPictures(remote, name, codec, namespace, interval, on_subscribed, config)


class FollowedPictures(Following[DecodedPicture]):
    """What `follow_pictures` returns: the pictures of each subscription, decoded by a
    `decode_pictures` of its own."""

    def __init__(
        self,
        remote: RemoteBroadcast,
        name: str,
        codec: str,
        namespace: list[str] | None,
        interval: float,
        on_subscribed: Callable[[], Awaitable[None]] | None,
        config: bytes | None,
    ):
        super().__init__(f"the pictures of {name}")
        VideoDecoder(codec)
        self._codec = codec
        self._interval = interval
        self._config = config
        self._subscriptions = remote._subscriptions(
            name, namespace, on_subscribed, True, None, DEFAULT_DELIVERY_TIMEOUT_SECONDS, True
        )
        self._pictures: Following[DecodedPicture] | None = None
        self._largest: Location | None = None

    @property
    def config(self) -> bytes | None:
        """The Video Config the next subscription starts with: the one the newest object that
        carried one brought, or else the `config` given."""
        return self._config

    async def _next(self) -> DecodedPicture:
        while True:
            if self._pictures is None:
                objects = cast(_Objects, await anext(self._subscriptions))
                if self._closing.started:
                    raise StopAsyncIteration
                self._largest = objects._subscription.largest
                self._pictures = decode_pictures(
                    _NotedObjects(objects, self), self._codec, interval=self._interval, config=self._config
                )
            try:
                picture = await anext(self._pictures)
            except StopAsyncIteration:
                self._pictures = None
                continue
            return replace(picture, largest=self._largest)

    async def _release(self) -> None:
        pictures, self._pictures = self._pictures, None
        try:
            await self._subscriptions.aclose()
        finally:
            if pictures is not None:
                await pictures.aclose()


class _NotedObjects:
    def __init__(self, objects: Following[Object], pictures: FollowedPictures):
        self._objects = objects
        self._pictures = pictures
        self._newest: tuple[int, int] | None = None

    def __aiter__(self) -> "_NotedObjects":
        return self

    async def __anext__(self) -> Object:
        video_object = await anext(self._objects)
        config = _video_config(video_object.extension_headers)
        location = (video_object.group_id, video_object.object_id)
        if config is not None and (self._newest is None or location >= self._newest):
            self._pictures._config, self._newest = config, location
        return video_object


def _length_prefixed_units(payload: bytes) -> list[bytes] | None:
    units = []
    offset = 0
    while offset < len(payload):
        length = int.from_bytes(payload[offset : offset + 4], "big")
        offset += 4
        if length == 0 or offset + length > len(payload):
            return None
        units.append(payload[offset : offset + length])
        offset += length
    return units or None


def _payload_bytes(video_objects: list[Object]) -> int:
    return sum(len(video_object.payload) for video_object in video_objects)


def _video_config(extension_headers: list[tuple[int, int | bytes]]) -> bytes | None:
    for header_id, value in extension_headers:
        if header_id == VIDEO_CONFIG_ID and isinstance(value, bytes):
            return value
    return None


# ITU-T H.264 Table A-1: level_idc, MaxMBPS (macroblocks/s), MaxFS (macroblocks/frame), MaxBR
# (Baseline, 1000 bits/s). Level 1b is omitted.
H264_LEVELS = [
    (10, 1485, 99, 64),
    (11, 3000, 396, 192),
    (12, 6000, 396, 384),
    (13, 11880, 396, 768),
    (20, 11880, 396, 2000),
    (21, 19800, 792, 4000),
    (22, 20250, 1620, 4000),
    (30, 40500, 1620, 10000),
    (31, 108000, 3600, 14000),
    (32, 216000, 5120, 20000),
    (40, 245760, 8192, 20000),
    (41, 245760, 8192, 50000),
    (42, 522240, 8704, 50000),
    (50, 589824, 22080, 135000),
    (51, 983040, 36864, 240000),
    (52, 2073600, 36864, 240000),
    (60, 4177920, 139264, 240000),
    (61, 8355840, 139264, 480000),
    (62, 16711680, 139264, 800000),
]


def _h264_level(width: int, height: int, framerate: int, bitrate: int | None) -> int:
    mb_width, mb_height = -(-width // 16), -(-height // 16)
    frame_size = mb_width * mb_height
    for level, max_mbps, max_fs, max_br in H264_LEVELS:
        fits = frame_size <= max_fs and max(mb_width, mb_height) ** 2 <= 8 * max_fs
        if fits and frame_size * framerate <= max_mbps and (bitrate is None or bitrate <= max_br * 1000):
            return level
    return H264_LEVELS[-1][0]


COLOR_FORMATS = {"RGB": ("rgb24", 3), "RGBA": ("rgba", 4), "BGR": ("bgr24", 3), "BGRA": ("bgra", 4)}


def _checked_picture(image: bytes, size: tuple[int, int], color_format: str) -> tuple[bytes, tuple[int, int]]:
    if color_format not in COLOR_FORMATS:
        raise ValueError(f"unsupported color format {color_format!r}: use one of {', '.join(COLOR_FORMATS)}")
    try:
        width, height = (operator.index(side) for side in size)
    except (TypeError, ValueError):
        raise ValueError(f"{size!r} is not a width and a height in pixels") from None
    try:
        view = memoryview(image)
    except TypeError:
        raise ValueError(f"a {type(image).__name__} is no picture: use bytes") from None
    if not view.c_contiguous:
        raise ValueError("a picture's buffer must be contiguous")
    if width <= 0 or height <= 0 or view.nbytes != width * height * COLOR_FORMATS[color_format][1]:
        raise ValueError(f"{view.nbytes} bytes are not {width}x{height} pixels in {color_format}")
    return (image if isinstance(image, bytes) else view.tobytes()), (width, height)


class VideoEncoder:
    """Encodes RGB or BGR pictures into H.264 (Annex B, its parameter sets in every keyframe) or
    VP8, at `bitrate` bits a second, or the encoder's default quality when it is None. A keyframe
    comes every two seconds, and on `request_keyframe`. `codec_string` is the WebCodecs codec
    string; for H.264 it names Constrained Baseline at the level the SPS carries."""

    def __init__(self, codec: str, width: int, height: int, framerate: int, bitrate: int | None = None):
        if codec == "H264":
            level = _h264_level(width, height, framerate, bitrate)
            # x264's baseline sets constraint_set0_flag and constraint_set1_flag: Constrained Baseline.
            self.codec_string = f"avc1.42C0{level:02X}"
            self._encoder = av.CodecContext.create("libx264", "w")
            self._encoder.options = {
                "preset": "ultrafast",
                "tune": "zerolatency",
                "profile": "baseline",
                "x264-params": f"repeat-headers=1:keyint={2 * framerate}:scenecut=0:level={level}",
            }
        elif codec == "VP8":
            self.codec_string = "vp8"
            self._encoder = av.CodecContext.create("libvpx", "w")
            self._encoder.options = {"deadline": "realtime", "lag-in-frames": "0"}
            self._encoder.gop_size = 2 * framerate
        else:
            raise ValueError(f"unsupported video_out_codec {codec!r}: use 'H264' or 'VP8'")
        self._encoder.width = width
        self._encoder.height = height
        self._encoder.pix_fmt = "yuv420p"
        self._encoder.time_base = Fraction(1, framerate)
        self._encoder.framerate = Fraction(framerate)
        if bitrate is not None:
            self._encoder.bit_rate = bitrate
        self._encoder.open()
        self._width = width
        self._height = height
        self._frames = 0
        self._keyframe_requested = False

    def request_keyframe(self) -> None:
        self._keyframe_requested = True

    def encode(self, image: bytes, size: tuple[int, int], color_format: str) -> list[bytes]:
        """Returns the packets of `image`, `size` pixels in `color_format` (`RGB`, `RGBA`, `BGR` or
        `BGRA`, 8 bits per channel), scaled to the encoder's size. Raises ValueError for another
        format, a `size` that is not two integers, or an `image` that is not a contiguous buffer of
        exactly that many bytes."""
        image, (width, height) = _checked_picture(image, size, color_format)
        pixel_format, channels = COLOR_FORMATS[color_format]
        picture = av.VideoFrame.from_ndarray(
            np.frombuffer(image, np.uint8).reshape(height, width, channels), format=pixel_format
        ).reformat(width=self._width, height=self._height, format="yuv420p")
        picture.pts = self._frames
        self._frames += 1
        if self._keyframe_requested:
            picture.pict_type = PictureType.I
            self._keyframe_requested = False
        return [bytes(packet) for packet in self._encoder.encode(picture)]

import asyncio
import copy
import logging
from collections.abc import Callable, Mapping
from dataclasses import dataclass, field
from typing import Any, TypeVar

from PIL import Image
from pipecat.audio.filters.base_audio_filter import BaseAudioFilter
from pipecat.frames.frames import (
    AssistantImageRawFrame,
    BotStoppedSpeakingFrame,
    CancelFrame,
    DataFrame,
    EndFrame,
    Frame,
    InputTransportMessageFrame,
    InterruptionFrame,
    OutputAudioRawFrame,
    OutputImageRawFrame,
    OutputTransportMessageFrame,
    OutputTransportMessageUrgentFrame,
    OutputTransportReadyFrame,
    PipelineFlushFrame,
    SpriteFrame,
    StartFrame,
    StopFrame,
    SystemFrame,
    TTSStoppedFrame,
    UserAudioRawFrame,
    UserImageRawFrame,
    UserImageRequestFrame,
)
from pipecat.processors.frame_processor import FrameDirection, FrameProcessor, FrameProcessorSetup
from pipecat.transports.base_input import BaseInputTransport
from pipecat.transports.base_output import BaseOutputTransport
from pipecat.transports.base_transport import BaseTransport, TransportParams
from pipecat.utils.deprecation import warn_deprecated

from moq_wasm._once import Once
from moq_wasm._session import Session
from moq_wasm._wait import wait
from moq_wasm.codecs import _checked_picture, _PcmResampler
from moq_wasm.media import Catalog, CatalogTrack, RemoteBroadcast
from moq_wasm.pipecat._participant import (
    CAMERA_SOURCE,
    EVERY_PICTURE,
    ON_REQUEST_ONLY,
    MoqWasmTrackMessage,
    ParticipantReceiver,
    ReceivedPicture,
    ReceiveOptions,
    departure_error,
)
from moq_wasm.pipecat._room import Room, RoomOptions

DEFAULT_VIDEO_OUT_CODEC = "H264"
STILL_WRITE_TIMEOUT_SECONDS = 1.0
LIVE_VIDEO_QUEUE_SECONDS = 2.0
LIVE_VIDEO_DRAIN_TIMEOUT_SECONDS = LIVE_VIDEO_QUEUE_SECONDS + 1.0

logger = logging.getLogger("moq_wasm")

FrameT = TypeVar("FrameT", bound=Frame)
ParamsT = TypeVar("ParamsT", bound=TransportParams)


class MoqWasmInputParams(TransportParams):
    """`TransportParams` configuring how participant broadcasts are received.

    - **Video sources**: `"camera"` uses `video_in_track` (default: lowest-bitrate decodable LOC video);
      other source names match that track name directly. `video_in_enabled` subscribes to `video_in_sources`
      on join; other sources subscribe on demand (`capture_participant_video` / `UserImageRequestFrame`).
    - **Audio channels**: `audio_in_channels` (`1` default, or `2`). Keep `1` when using Pipecat's stock
      VAD/turn analyzers (Silero, Smart Turn), which expect mono PCM.
    - **Sample rate**: leave `audio_in_sample_rate` unset and configure `PipelineParams(audio_in_sample_rate=...)`
      so inputs match the pipeline's analyzers (a mismatch causes analyzers to misread audio, e.g. 8 kHz in a
      16 kHz pipeline yields no speech).

    Parameters:
        video_in_track: Selector for each participant's `"camera"` track (errors go to `on_error` / `ErrorFrame`
            without dropping the active track).
        data_in_tracks: Participant data track names emitted as `InputTransportMessageFrame(MoqWasmTrackMessage)`.
    """

    video_in_track: Callable[[Catalog], CatalogTrack | None] | None = None
    data_in_tracks: list[str] = []


class MoqWasmParams(MoqWasmInputParams):
    """`MoqWasmInputParams` plus room namespace and published tracks.

    Parameters:
        room: Room prefix; direct child namespaces are treated as participants.
        participant_id: Media source label and default broadcast suffix (`[*room, participant_id]`).
        broadcast: Explicit broadcast namespace override (e.g. `[*room, "bots", "chat-moderation"]`).
        data_out_tracks: Map of output data track names to `FETCH` retention seconds (`MoqWasmTrackObject`).
        event_timelines_out: Map of output event timeline names to retention seconds (`MoqWasmEventRecord`).
        empty_timeout: Seconds with no participants before `on_room_empty` fires and room watching stops.
    """

    room: list[str]
    participant_id: str = "bot"
    broadcast: list[str] | None = None
    data_out_tracks: dict[str, float] = {}
    event_timelines_out: dict[str, float] = {}
    empty_timeout: float | None = None


def _snapshot(params: ParamsT) -> ParamsT:
    copied = params.model_copy()
    for name, value in params:
        if isinstance(value, list):
            setattr(copied, name, list(value))
        elif isinstance(value, Mapping):
            setattr(copied, name, dict(value))
    return copied


def _capture_rate(framerate: float | None, *, on_request_only: bool) -> float:
    """The internal capture rate for a public `framerate`, where `None` is every picture."""
    if on_request_only:
        return ON_REQUEST_ONLY
    return EVERY_PICTURE if framerate is None else framerate


def _receive_options(params: MoqWasmInputParams) -> ReceiveOptions:
    if params.audio_in_channels not in (1, 2):
        raise ValueError("moq-wasm's pipecat inputs take mono or stereo input audio")
    sources: dict[str, float] = {
        name: _capture_rate(source.framerate, on_request_only=source.on_request_only)
        for name, source in params.video_in_sources.items()
    }
    return ReceiveOptions(
        audio_in=params.audio_in_enabled,
        video_sources=sources,
        video_in_track=params.video_in_track,
        data_tracks=params.data_in_tracks,
        video_in=params.video_in_enabled,
        audio_in_channels=params.audio_in_channels,
    )


class _OneRun(FrameProcessor):
    ran = False
    _set_up = False

    def _audio_filter(self) -> BaseAudioFilter | None:
        return None

    async def setup(self, setup: FrameProcessorSetup):
        # A StopFrame leaves the processor running, uncleaned, and the pipeline that resumes it sets
        # it up again, where pipecat starts its audio filter again at that pipeline's sample rate:
        # the filter is stopped first, so each start has its stop.
        audio_filter = self._audio_filter()
        if self._set_up and not self.ran and audio_filter is not None:
            await audio_filter.stop()
        await super().setup(setup)
        self._set_up = True
        if self.ran:
            raise RuntimeError(f"{self} ran in a pipeline already: give each pipeline new processors")

    async def cleanup(self):
        try:
            await super().cleanup()
        finally:
            self.ran = True


class _ReceivingInput(_OneRun, BaseInputTransport):
    def audio_in_sample_rate(self) -> int:
        return self.sample_rate

    def _audio_filter(self) -> BaseAudioFilter | None:
        return self._params.audio_in_filter

    async def push_audio(self, pcm: bytes, sample_rate: int, participant_id: str) -> None:
        # Drops audio that arrives before set_transport_ready creates the audio queue, or after
        # stop.
        if self._audio_task is None:
            return
        await self.push_audio_frame(
            UserAudioRawFrame(
                audio=pcm, sample_rate=sample_rate, num_channels=self._params.audio_in_channels, user_id=participant_id
            )
        )

    async def push_picture(self, picture: ReceivedPicture) -> bool:
        if not self._params.video_in_enabled or self._paused:
            return False
        request = picture.request
        frame = UserImageRawFrame(
            image=picture.rgb,
            size=picture.size,
            format="RGB",
            user_id=picture.participant_id,
            text=request.text if request else None,
            append_to_context=request.append_to_context if request else None,
            request=request,
        )
        frame.transport_source = picture.video_source
        frame.metadata["location"] = picture.location
        await self.push_video_frame(frame)
        return True

    async def push_message(self, message: MoqWasmTrackMessage) -> None:
        if self._paused:
            return
        await self.push_frame(InputTransportMessageFrame(message=message))

    async def answer_image_requests(self, requests: list[UserImageRequestFrame], error: str) -> None:
        for request in requests:
            try:
                await self._answer_image_requests([request], error)
            except (Exception, asyncio.CancelledError) as failure:
                answering = asyncio.current_task()
                if isinstance(failure, asyncio.CancelledError) and (answering is None or answering.cancelling()):
                    raise
                logger.exception("the result_callback of an image request of %s failed", request.user_id)

    async def request_image(self, request: UserImageRequestFrame) -> None:
        raise NotImplementedError

    def _supports_video_in_source(self, video_source: str) -> bool:
        return True

    async def process_frame(self, frame: Frame, direction: FrameDirection):
        if isinstance(frame, UserImageRequestFrame) and self._params.video_in_enabled:
            await FrameProcessor.process_frame(self, frame, direction)
            await self.request_image(frame)
            return
        await super().process_frame(frame, direction)

    async def push_frame(self, frame: Frame, direction: FrameDirection = FrameDirection.DOWNSTREAM):
        # pipecat's audio task replaces a frame's audio with what the audio_in_filter returns, which
        # a buffering filter makes longer or shorter, and keeps the number of samples it received.
        if isinstance(frame, UserAudioRawFrame):
            frame.num_frames = len(frame.audio) // (2 * frame.num_channels)
        await super().push_frame(frame, direction)


class MoqWasmInputTransport(_ReceivingInput):
    """The input of `MoqWasmTransport`: every participant of its room. With
    `audio_in_stream_on_start` False when it starts, no participant's audio is subscribed to until
    an `InputTransportStartAudioStreamingFrame`. It serves one pipeline run: the next pipeline
    takes a new input from `MoqWasmTransport.input`."""

    def __init__(self, room: Room, params: MoqWasmParams, **kwargs):
        super().__init__(params, **kwargs)
        self._room = room
        self._leaving_at_end: Once[None] = Once()

    async def start(self, frame: StartFrame):
        await super().start(frame)
        if self.ran:
            return
        if self._params.audio_in_stream_on_start:
            await self._room.start_audio()
        if await _open_room(self, self._room):
            await self.set_transport_ready(frame)

    async def process_frame(self, frame: Frame, direction: FrameDirection):
        if isinstance(frame, EndFrame):
            # pipecat's input passes an EndFrame on before it stops, and the pipeline ends once
            # the frame came out of it: the room is left first, so the failure of a withdrawal this
            # input makes, as the room's last processor, goes upstream while the pipeline runs.
            await self._leave_at_end()
        await super().process_frame(frame, direction)

    async def stop(self, frame: EndFrame):
        await super().stop(frame)
        await self._leave_at_end()

    async def _leave_at_end(self) -> None:
        await self._leaving_at_end.run(lambda: _leave_room(self, self._room))

    async def cancel(self, frame: CancelFrame):
        await super().cancel(frame)
        await _leave_room(self, self._room)

    async def cleanup(self):
        try:
            await super().cleanup()
        finally:
            await self._room.stop(self)

    async def _start_audio_in_streaming(self):
        await self._room.start_audio()

    async def request_image(self, request: UserImageRequestFrame) -> None:
        await self._room.request_image(request)


class MoqWasmParticipantInput(_ReceivingInput):
    """Receive-only input for a single participant's `RemoteBroadcast` (use one pipeline per speaker when running VAD).

    - Subscribes from `StartFrame` until `EndFrame`/`CancelFrame`/`cleanup`, returning only after unsubscribing
      and answering pending image requests. `StopFrame` pauses delivery without dropping subscriptions.
    - Single-use per pipeline run; create a new instance for the next pipeline. Snapshots `params` on init.
    - Event handler: `on_track_subscribed(MoqWasmTrack)`. Track decode errors emit a non-fatal `ErrorFrame`
      and retry with exponential backoff.
    """

    def __init__(self, broadcast: RemoteBroadcast, params: MoqWasmInputParams, **kwargs):
        params = _snapshot(params)
        super().__init__(params, **kwargs)
        self._participant_id = broadcast.namespace[-1]
        self._receiver: ParticipantReceiver | None = ParticipantReceiver(
            broadcast, _receive_options(params), self, stream_audio=False
        )
        self._receiving: asyncio.Task | None = None
        self._stopping: Once[None] = Once()
        self._register_event_handler("on_track_subscribed")

    async def start(self, frame: StartFrame):
        await super().start(frame)
        if self.ran:
            return
        await self.set_transport_ready(frame)
        receiver = self._receiver
        if receiver is None:
            return
        if self._params.audio_in_stream_on_start:
            await receiver.start_audio()
        if self._receiving is None and not self._stopping.started:
            self._receiving = asyncio.create_task(receiver.run())
            self._receiving.add_done_callback(_log_failure)

    async def _start_audio_in_streaming(self):
        if self._receiver is not None:
            await self._receiver.start_audio()

    async def request_image(self, request: UserImageRequestFrame) -> None:
        """`ParticipantReceiver.request_image`. A request for another participant, or made once the
        receiving ended, is answered with an error at once, and the call, which the input's frame
        processing awaits, returns once its `result_callback` did."""
        if request.user_id != self._participant_id:
            await self.answer_image_requests([request], f"no participant {request.user_id}")
            return
        if self._receiver is None:
            await self.answer_image_requests([request], departure_error(self._participant_id))
            return
        await self._receiver.request_image(request)

    async def stop(self, frame: EndFrame):
        await self._stop_receiving()
        await super().stop(frame)

    async def cancel(self, frame: CancelFrame):
        await self._stop_receiving()
        await super().cancel(frame)

    async def cleanup(self):
        try:
            await super().cleanup()
        finally:
            await self._stop_receiving()

    async def event(self, name: str, *args: object) -> None:
        if name == "on_error":
            message, error = args
            assert isinstance(message, str) and isinstance(error, Exception)
            await self.push_error(message, error)
        else:
            await self._call_event_handler(name, *args)

    async def _stop_receiving(self) -> None:
        await self._stopping.run(self._end_receiving)

    async def _end_receiving(self) -> None:
        receiving = self._receiving
        if receiving is not None:
            receiving.cancel()
            await asyncio.wait([receiving])
            # Its cancellation's traceback keeps the receiving's locals: an input the application
            # still holds once it stopped keeps none of them.
            self._receiving = None
        self._receiver = None


async def _open_room(processor: FrameProcessor, room: Room) -> bool:
    try:
        await room.start(processor)
    except Exception as error:
        await processor.push_error(f"cannot open the room: {error}", error, force_treat_as_permanent=True)
        return False
    return True


async def _leave_room(processor: FrameProcessor, room: Room) -> None:
    try:
        await room.stop(processor)
    except Exception as error:
        await processor.push_error(f"cannot leave the room: {error}", error)


def _log_failure(receiving: asyncio.Task) -> None:
    if not receiving.cancelled() and receiving.exception() is not None:
        logger.error("receiving a participant failed", exc_info=receiving.exception())


class MoqWasmOutputTransport(_OneRun, BaseOutputTransport):
    """Publishes audio (Opus), video (`video_out_codec`), and immediate `MoqWasmTrackObject` / `MoqWasmEventRecord`
    messages in frame order (not paced to queued audio or `pts`, which only times downstream forwarding; messages
    stay written even if a later interruption drops the frame).

    Single-use per pipeline run; obtain a fresh instance from `MoqWasmTransport.output()` for each pipeline.
    Permanent media failure emits a permanent `ErrorFrame` when no data/timeline tracks are configured.
    """

    def __init__(self, room: Room, params: MoqWasmParams, **kwargs):
        super().__init__(params, **kwargs)
        self._room = room
        self._media_only = not (params.data_out_tracks or params.event_timelines_out)
        self._audio_in: _AudioNormalizer | None = None

    def _audio_filter(self) -> BaseAudioFilter | None:
        return self._params.audio_out_filter

    async def setup(self, setup: FrameProcessorSetup):
        await super().setup(setup)
        self._audio_in = _AudioNormalizer(self.sample_rate, self._params.audio_out_channels)

    async def start(self, frame: StartFrame):
        await super().start(frame)
        if self.ran:
            return
        await self._end_stopped_senders()
        # A sample rate under 100 Hz has no sample in 10 ms: an audio sender would cut empty chunks
        # forever, so the output can write nothing.
        if self._params.audio_out_enabled and self.audio_chunk_size <= 0:
            error = ValueError(f"{self.sample_rate} Hz audio has no sample in 10 ms")
            await self.push_error(f"cannot write audio: {error}", error, force_treat_as_permanent=True)
            return
        if await _open_room(self, self._room):
            await self.set_transport_ready(frame)

    async def set_transport_ready(self, frame: StartFrame):
        self._media_senders[None] = sender = _MediaSender(
            self,
            destination=None,
            sample_rate=self.sample_rate,
            audio_chunk_size=self.audio_chunk_size,
            params=self._params,
        )
        await sender.start(frame)
        await self.push_frame(OutputTransportReadyFrame(), FrameDirection.UPSTREAM)

    async def _end_stopped_senders(self) -> None:
        """Ends the media senders a `StopFrame` left running: pipecat keeps a stopped processor
        running, and `set_transport_ready` starts new senders in their place at the next
        `StartFrame`. The audio queued before the `StopFrame` was written as it went through."""
        senders = list(self._media_senders.values())
        self._media_senders.clear()
        for sender in senders:
            await sender.cleanup()

    async def stop(self, frame: EndFrame):
        # pipecat writes the audio queued before the EndFrame, in chunks of `audio_out_10ms_chunks`;
        # the speech's last chunk, short of one, is queued ahead of it, padded with silence, as
        # pipecat does at a TTSStoppedFrame. The audio task writes the speech's last packet after
        # it.
        try:
            try:
                if self._params.audio_out_enabled:
                    for sender in self._media_senders.values():
                        await sender._enqueue_flushed_audio_buffer()
            finally:
                await super().stop(frame)
        except Exception as error:
            await self._report_write_failure(f"cannot write the end of the speech: {error}", error)
        finally:
            await _leave_room(self, self._room)

    async def cancel(self, frame: CancelFrame):
        try:
            await super().cancel(frame)
        finally:
            await _leave_room(self, self._room)

    async def cleanup(self):
        try:
            await super().cleanup()
        finally:
            await self._room.stop(self)

    async def process_frame(self, frame: Frame, direction: FrameDirection):
        if frame.transport_destination is not None:
            await super().push_frame(frame, direction)
            return
        audio_in = self._audio_in if self._params.audio_out_enabled else None
        if isinstance(frame, InterruptionFrame):
            try:
                self._room.interrupt_audio()
            except Exception as error:
                await self._report_write_failure(f"cannot write the end of the speech: {error}", error)
            sender = self._media_senders.get(None)
            if isinstance(sender, _MediaSender):
                sender.drop_interruptible_audio()
            if audio_in is not None:
                audio_in.interrupt()
        # pipecat's media sender cuts the audio of consecutive frames into chunks, each labelled
        # with the output's sample rate and the channel count of the frame that completed it, and
        # its own resampler takes one input rate and mono only: each frame is queued at the output's
        # rate and channel count, and one that cannot be is dropped here.
        elif direction == FrameDirection.DOWNSTREAM and audio_in is not None and isinstance(frame, OutputAudioRawFrame):
            try:
                frame = audio_in.normalized(frame)
            except ValueError as error:
                await FrameProcessor.process_frame(self, frame, direction)
                await self.push_error(f"cannot write audio: {error}", error)
                return
        # The end of the speech, which makes pipecat write its last chunk. pipecat queues that
        # chunk, short of `audio_out_10ms_chunks`, only at a TTSStoppedFrame, and the output's
        # `stop` does at an EndFrame; the senders a StopFrame leaves are replaced at the next
        # StartFrame, which would drop it, and the pipeline flush probe of
        # `PipelineWorker.flush_pipeline` tells that all the frames before it were handled, which
        # that chunk would belie.
        elif (
            direction == FrameDirection.DOWNSTREAM
            and audio_in is not None
            and isinstance(frame, (TTSStoppedFrame, EndFrame, StopFrame, PipelineFlushFrame))
        ):
            await self._queue_end_of_speech(
                audio_in, direction, last_chunk=isinstance(frame, (StopFrame, PipelineFlushFrame))
            )
        # pipecat writes an urgent message with `send_message` as it comes, either way, and passes
        # on none: one this transport does not write goes on the way it came instead, to the next
        # processor, such as another transport's output.
        elif isinstance(frame, OutputTransportMessageUrgentFrame):
            await FrameProcessor.process_frame(self, frame, direction)
            if not await self._write_message(frame.message):
                await self.push_frame(frame, direction)
            return
        # pipecat passes a message on behind the audio queued or once its `pts` is due, writing it
        # then too (`_MediaSender._handle_frame` and `_write_frame` skip that), and drops it when an
        # interruption or a StopFrame comes first: each is written as it comes instead, timed or
        # not, in frame order, so a group opened by one is the group the next one continues, and a
        # flush probe or a StopFrame after it finds it written.
        elif direction == FrameDirection.DOWNSTREAM and isinstance(frame, OutputTransportMessageFrame):
            await self._write_message(frame.message)
        # pipecat's video sender cycles a sprite's pictures and resizes each picture before
        # `write_video_frame`, and an empty sprite or a picture it cannot resize would end its task
        # for good: each picture is queued as the encoder reads it, and a frame the encoder would
        # refuse or pipecat could not show is dropped here.
        elif (
            direction == FrameDirection.DOWNSTREAM
            and self._params.video_out_enabled
            and isinstance(frame, (OutputImageRawFrame, SpriteFrame))
        ):
            try:
                frame = self._normalized_pictures(frame)
            except ValueError as error:
                await FrameProcessor.process_frame(self, frame, direction)
                await self.push_error(f"cannot write a picture: {error}", error)
                return
            # pipecat shows a sprite, and a picture synchronized with the audio once the audio
            # queued before it was written, by making them the pictures its video sender cycles,
            # which a live sender does not read: a sprite's pictures go to the live queue one after
            # the other, each as interruptible as the sprite, an assistant image among them too,
            # which stays out of the assistant's context, as pipecat passes on no picture of a
            # sprite. A synchronized picture goes behind the chunks queued as a `_SyncedPicture`
            # noting the speech before it that the resampler and pipecat's last chunk hold, which is
            # queued only after it; once pipecat's sender reached it, `write_transport_frame` has it
            # written at the timestamp where that speech ends.
            sender = self._media_senders.get(frame.transport_destination)
            if isinstance(sender, _MediaSender) and isinstance(frame, OutputImageRawFrame) and frame.sync_with_audio:
                await FrameProcessor.process_frame(self, frame, direction)
                pending = audio_in.held_micros() + sender.held_audio_micros() if audio_in is not None else 0.0
                await sender.handle_synced_picture(_SyncedPicture.of(frame, pending))
                return
            if self._params.video_out_is_live and isinstance(sender, _MediaSender) and isinstance(frame, SpriteFrame):
                await FrameProcessor.process_frame(self, frame, direction)
                pictures = [
                    _copied(picture, sync_with_audio=False, interruptible=frame.interruptible) for picture in frame.images
                ]
                await sender.queue_live_pictures(pictures)
                return
        await super().process_frame(frame, direction)

    async def _queue_end_of_speech(self, audio_in: "_AudioNormalizer", direction: FrameDirection, *, last_chunk: bool):
        try:
            tail = audio_in.flush()
            if tail is not None:
                await super().process_frame(tail, direction)
            if last_chunk:
                for sender in self._media_senders.values():
                    await sender._enqueue_flushed_audio_buffer()
        except Exception as error:
            await self.push_error(f"cannot write the end of the speech: {error}", error)

    async def _finish_speech(self) -> None:
        try:
            self._room.finish_audio()
        except Exception as error:
            await self._report_write_failure(f"cannot write the end of the speech: {error}", error)

    async def _handle_frame(self, frame: Frame):
        # pipecat drops a frame for which it has no media sender, and an output whose room never
        # opened has none, which pipecat's default ProcessorUnusablePolicy.CONTINUE keeps running:
        # such a frame goes on, so a StopFrame still stops the pipeline, but the audio and pictures
        # the output did not write do not, and pipecat passed a system frame on already.
        if frame.transport_destination not in self._media_senders and not isinstance(
            frame, (SystemFrame, OutputAudioRawFrame, OutputImageRawFrame, SpriteFrame)
        ):
            await self.push_frame(frame)
            return
        await super()._handle_frame(frame)

    def _normalized_pictures(self, frame: OutputImageRawFrame | SpriteFrame) -> OutputImageRawFrame | SpriteFrame:
        if isinstance(frame, OutputImageRawFrame):
            return self._normalized_picture(frame)
        if not frame.images:
            raise ValueError("a sprite without pictures")
        return _copied(frame, images=[self._normalized_picture(picture) for picture in frame.images])

    def _normalized_picture(self, picture: OutputImageRawFrame) -> OutputImageRawFrame:
        color_format = picture.format or "RGB"
        image, size = _checked_picture(picture.image, picture.size, color_format)
        output_size = (self._params.video_out_width, self._params.video_out_height)
        # The media sender resizes with Pillow, as pipecat's does, which reads no BGR.
        if color_format in ("BGR", "BGRA") and size != output_size:
            raise ValueError(f"pipecat cannot resize a {color_format} picture to {output_size[0]}x{output_size[1]}")
        return _copied(picture, image=image, format=color_format, size=size)

    async def write_transport_frame(self, frame: Frame):
        sender = self._media_senders.get(frame.transport_destination)
        if isinstance(frame, _SyncedPicture) and isinstance(sender, _MediaSender):
            writing = sender.write_synced_picture(frame, self._room.speech_end_micros(frame.pending_micros))
            if isinstance(frame.picture, AssistantImageRawFrame):
                await asyncio.wait([writing])

    async def push_frame(self, frame: Frame, direction: FrameDirection = FrameDirection.DOWNSTREAM):
        if isinstance(frame, (_SyncedPicture, _AssistantImage)):
            return
        sender = self._media_senders.get(frame.transport_destination)
        downstream = direction == FrameDirection.DOWNSTREAM
        if (
            isinstance(frame, (TTSStoppedFrame, BotStoppedSpeakingFrame, StopFrame, PipelineFlushFrame))
            and downstream
        ):
            await self._finish_speech()
        if isinstance(frame, (StopFrame, PipelineFlushFrame)) and downstream and isinstance(sender, _MediaSender):
            await sender.write_given_pictures(frame)
        await super().push_frame(frame, direction)

    # pipecat's media sender writes the audio and the messages in one task and the pictures in
    # another, which a write that raises would end for good: a failed write is pushed upstream as an
    # ErrorFrame instead, and the frames after it are written. Once publishing the media source
    # failed, which it does for good, the room drops the audio and pictures after it, and the write
    # returns False, so pipecat does not pass the audio on as sent.

    async def write_audio_frame(self, frame: OutputAudioRawFrame) -> bool:
        try:
            return await self._room.write_audio(
                frame.audio, frame.sample_rate, frame.num_channels, interruptible=frame.interruptible
            )
        except Exception as error:
            await self._report_write_failure(f"cannot write audio: {error}", error)
            return False

    async def write_video_frame(self, frame: OutputImageRawFrame) -> bool:
        return await self._write_picture(frame, None)

    async def _write_picture(self, frame: OutputImageRawFrame, timestamp_micros: int | None) -> bool:
        try:
            return await self._room.write_picture(
                frame.image, frame.size, frame.format or "RGB", timestamp_micros=timestamp_micros
            )
        except Exception as error:
            await self._report_write_failure(f"cannot write a picture: {error}", error)
            return False

    async def _report_write_failure(self, message: str, error: Exception) -> None:
        await self.push_error(message, error, force_treat_as_permanent=self._media_only and self._room.media_failed)

    async def send_message(self, frame: OutputTransportMessageFrame | OutputTransportMessageUrgentFrame):
        """Writes the message `frame` carries at once when it is for one of the transport's tracks,
        as the output does for a frame that reaches it, and writes nothing for a frame for another
        destination; a failed write is pushed upstream as a non-fatal `ErrorFrame`. pipecat calls
        it for no frame that reaches the output."""
        if frame.transport_destination is None:
            await self._write_message(frame.message)

    async def _write_message(self, message: object) -> bool:
        try:
            return await self._room.write_message(message)
        except Exception as error:
            await self.push_error(f"cannot write the message: {error}", error)
            return True


class _MediaSender(BaseOutputTransport.MediaSender):
    def __init__(self, transport: "MoqWasmOutputTransport", **kwargs):
        super().__init__(transport, **kwargs)
        self._output = transport
        self._still: list[OutputImageRawFrame] | None = None
        self._still_written = False
        self._given_stills = 0
        self._shown_still = 0
        self._drawing = asyncio.Lock()
        self._synced: list[_SyncedPicture] = []
        self._synced_bound = _video_queue_bound(self._params)
        self._synced_dropping = False
        self._live_before: dict[int, list[asyncio.Event]] = {}
        self._given_before: dict[int, int] = {}
        self._interrupting: asyncio.Future[None] | None = None

    def _clear_audio_buffer(self):
        # pipecat clears the audio short of a chunk as a sender starts, holding none, and as the bot
        # stops speaking, which a pause in the speech makes it do: the audio is kept for the speech
        # after the pause or the next flush, as at a TTSStoppedFrame, an EndFrame or a StopFrame.
        # An interruption drops the interruptible part of it itself (`handle_interruptions`).
        pass

    def _create_video_task(self):
        created = self._video_task is None
        # pipecat gives the task it creates again at an interruption a new queue: the live queue is
        # kept instead, so a picture queued while the interruption replaced the task is not lost.
        queue = getattr(self, "_video_queue", None)
        super()._create_video_task()
        if created and self._video_task is not None and self._params.video_out_is_live:
            if isinstance(queue, _LiveVideoQueue):
                queue.abandon_writing()
                self._video_queue = queue
            else:
                self._video_queue = _LiveVideoQueue(_video_queue_bound(self._params))

    async def handle_image_frame(self, frame: OutputImageRawFrame | SpriteFrame):
        # pipecat shows an assistant image here and queues it behind the audio as well
        # (`handle_sync_frame`), where its audio task passes it on to the assistant's context: the
        # image is drawn there only, so it is shown if and only if it is passed on, once, and an
        # interruption drops it from both.
        if isinstance(frame, AssistantImageRawFrame):
            return
        self._shown_still = self._next_still()
        await super().handle_image_frame(frame)
        await self._report_dropping()

    async def queue_live_pictures(self, pictures: list[OutputImageRawFrame]) -> None:
        for picture in pictures:
            await self._video_queue.put(picture)
        await self._report_dropping()

    async def _report_dropping(self) -> None:
        queue = getattr(self, "_video_queue", None)
        if isinstance(queue, _LiveVideoQueue) and queue.began_dropping():
            error = RuntimeError(f"more than {queue.bound} pictures queued")
            await self._transport.push_error(
                f"dropping the oldest pictures: they come faster than {self._params.video_out_framerate} a second",
                error,
            )

    def drop_interruptible_audio(self) -> None:
        self._audio_queue.reset()
        self._synced = [synced for synced in self._synced if synced.writing is not None or not synced.interruptible]

    async def handle_synced_picture(self, synced: "_SyncedPicture") -> None:
        if not self._synced:
            self._synced_dropping = False
        if len(self._synced) >= self._synced_bound:
            if not self._synced_dropping:
                self._synced_dropping = True
                error = RuntimeError(f"more than {self._synced_bound} synchronized pictures wait to be written")
                await self._transport.push_error(f"dropping the synchronized pictures past them: {error}", error)
            return
        synced.sequence = self._next_still()
        self._synced.append(synced)
        await self.handle_sync_frame(synced)

    def write_synced_picture(self, synced: "_SyncedPicture", timestamp_micros: int | None) -> asyncio.Task:
        synced.writing = asyncio.create_task(self._write_synced(synced, timestamp_micros, self._released_write()))
        return synced.writing

    def _released_write(self) -> asyncio.Task | None:
        return next((other.writing for other in reversed(self._synced) if other.writing is not None), None)

    async def _write_synced(
        self, synced: "_SyncedPicture", timestamp_micros: int | None, previous: asyncio.Task | None
    ) -> None:
        try:
            if previous is not None:
                await asyncio.wait([previous])
            async with self._drawing:
                written = await self._output._write_picture(synced.picture, timestamp_micros)
                if written:
                    self._still_written = False
                    await self._show_still(synced.picture, synced.sequence)
        finally:
            self._synced = [other for other in self._synced if other is not synced]
        if written:
            await self._transport.push_frame(synced.picture)

    async def cleanup(self):
        writes = [synced.writing for synced in self._synced if synced.writing is not None]
        self._synced.clear()
        try:
            for write in writes:
                write.cancel()
            await asyncio.gather(*writes, return_exceptions=True)
        finally:
            await super().cleanup()

    async def handle_interruptions(self, _: InterruptionFrame):
        interrupting = self._interrupting = asyncio.get_running_loop().create_future()
        try:
            queue = self._video_queue if self._video_task is not None else None
            if isinstance(queue, _LiveVideoQueue):
                queue.drop_interruptible()
                await queue.written(uninterruptible_only=True, task=self._video_task)
            await super().handle_interruptions(_)
        finally:
            interrupting.set_result(None)
            if self._interrupting is interrupting:
                self._interrupting = None

    async def _set_video_image(self, image: OutputImageRawFrame):
        await super()._set_video_image(image)
        self._still, self._still_written = [image], False

    async def _set_video_images(self, images: list[OutputImageRawFrame]):
        await super()._set_video_images(images)
        self._still, self._still_written = images, False

    def _next_still(self) -> int:
        self._given_stills += 1
        return self._given_stills

    async def _show_still(self, image: OutputImageRawFrame, sequence: int):
        if self._params.video_out_is_live:
            return
        if isinstance(image, AssistantImageRawFrame) and sequence < self._shown_still:
            return
        self._shown_still = sequence
        await self._set_video_image(image)
        self._still_written = True

    async def _draw_image(self, frame: OutputImageRawFrame):
        if self._params.video_out_is_live:
            await self._draw(frame)
            return
        # A still replaced while the video task waited is not drawn: the one replacing it is next.
        async with self._drawing:
            if self._still is not None and any(frame is picture for picture in self._still):
                await self._draw(frame)

    async def _handle_frame(self, frame: Frame):
        if isinstance(frame, _AssistantImage):
            await self._draw_assistant_image(frame)
            return
        # The output wrote a message as it reached it (`MoqWasmOutputTransport.process_frame`):
        # pipecat's `send_message` would write it again.
        if isinstance(frame, OutputTransportMessageFrame):
            return
        await super()._handle_frame(frame)

    async def _write_frame(self, frame: Frame) -> bool:
        # pipecat 1.19 and later also writes a timed message once its `pts` is due, from a task
        # that bypasses `_handle_frame`; earlier releases have no `_write_frame` and only pass it on.
        if isinstance(frame, OutputTransportMessageFrame):
            return True
        return await super()._write_frame(frame)  # pyright: ignore[reportAttributeAccessIssue]

    async def _draw_assistant_image(self, queued: "_AssistantImage") -> None:
        image = queued.picture
        if self._params.video_out_enabled:
            previous = self._released_write()
            if previous is not None:
                await asyncio.wait([previous])
            async with self._drawing:
                if not await self._draw(image):
                    return
                await self._show_still(image, queued.sequence)
        await self._transport.push_frame(image)

    async def _draw(self, frame: OutputImageRawFrame) -> bool:
        size = (self._params.video_out_width, self._params.video_out_height)
        resized = frame
        if frame.size != size:
            try:
                resized = await self._transport.get_event_loop().run_in_executor(self._executor, _resized, frame, size)
            except Exception as error:
                await self._transport.push_error(f"cannot write a picture: {error}", error)
                return False
        written = await self._output.write_video_frame(resized)
        if self._still is not None and any(frame is picture for picture in self._still):
            self._still_written = True
        elif written:
            self._still_written = False
        return written

    def held_audio_micros(self) -> float:
        return self._buffered_audio_bytes * 1_000_000 / (2 * self._params.audio_out_channels * self._sample_rate)

    async def _audio_task_handler(self):
        await super()._audio_task_handler()
        await self._output._finish_speech()
        # The audio task returns only at an EndFrame, after which pipecat cancels the video task.
        await self.write_given_pictures()

    async def handle_sync_frame(self, frame: Frame):
        if isinstance(frame, (StopFrame, PipelineFlushFrame)):
            await self._write_given_still()
            self._live_before[frame.id] = self._given_live_pictures()
            self._given_before[frame.id] = self._given_stills
        elif isinstance(frame, AssistantImageRawFrame):
            frame = _AssistantImage.of(frame, self._next_still())
        await super().handle_sync_frame(frame)

    async def write_given_pictures(self, frame: Frame | None = None) -> None:
        writes = [synced.writing for synced in self._synced if synced.writing is not None]
        if writes:
            _, unwritten = await wait(writes, timeout=LIVE_VIDEO_DRAIN_TIMEOUT_SECONDS)
            if unwritten:
                await self._report_unwritten(
                    f"the synchronized pictures were not written in {LIVE_VIDEO_DRAIN_TIMEOUT_SECONDS} s"
                )
        given_before = self._given_before.pop(frame.id, None) if frame is not None else None
        await self._write_given_still(given_before)
        live = self._live_before.pop(frame.id, None) if frame is not None else None
        if live is None:
            live = self._given_live_pictures()
        if not live:
            return
        loop = asyncio.get_running_loop()
        deadline = loop.time() + LIVE_VIDEO_DRAIN_TIMEOUT_SECONDS
        written = asyncio.ensure_future(asyncio.gather(*(picture.wait() for picture in live)))
        try:
            while True:
                ending = self._interrupting or self._video_task
                if ending is None:
                    return
                done, _ = await wait(
                    [written, ending], timeout=deadline - loop.time(), return_when=asyncio.FIRST_COMPLETED
                )
                if not done:
                    break
                if written in done or (ending is self._video_task and self._interrupting is None):
                    return
        finally:
            written.cancel()
            # A cancelled gather ends with a CancelledError as its exception, which the loop reports
            # as never retrieved unless it is.
            written.add_done_callback(lambda gathered: gathered.cancelled() or gathered.exception())
        await self._report_unwritten(f"the pictures queued were not written in {LIVE_VIDEO_DRAIN_TIMEOUT_SECONDS} s")

    def _given_live_pictures(self) -> list[asyncio.Event]:
        queue = getattr(self, "_video_queue", None)
        return queue.unfinished() if isinstance(queue, _LiveVideoQueue) else []

    async def _write_given_still(self, given_before: int | None = None) -> None:
        still = self._still
        if self._video_task is None or still is None or self._still_written:
            return
        if given_before is not None and self._shown_still > given_before:
            return
        try:
            await asyncio.wait_for(self._draw_image(still[0]), STILL_WRITE_TIMEOUT_SECONDS)
        except TimeoutError:
            await self._report_unwritten(f"the last still was not written in {STILL_WRITE_TIMEOUT_SECONDS} s")

    async def _report_unwritten(self, message: str) -> None:
        await self._transport.push_error(f"cannot write the pictures given: {message}", TimeoutError(message))


def _video_queue_bound(params: TransportParams) -> int:
    return max(1, round(LIVE_VIDEO_QUEUE_SECONDS * params.video_out_framerate))


@dataclass(eq=False)
class _QueuedPicture:
    picture: OutputImageRawFrame
    done: asyncio.Event = field(default_factory=asyncio.Event)


class _LiveVideoQueue(asyncio.Queue):
    def __init__(self, bound: int):
        super().__init__()
        self.bound = bound
        self._writing: _QueuedPicture | None = None
        self._unfinished: list[_QueuedPicture] = []
        self._dropping = False
        self._dropping_reported = False

    def put_nowait(self, item: OutputImageRawFrame) -> None:
        if self.qsize() >= self.bound:
            queued = self._take_queued()
            dropped = next((entry for entry in queued if entry.picture.interruptible), queued[0])
            self._finish(dropped)
            for entry in queued:
                if entry is not dropped:
                    super().put_nowait(entry)
            self._dropping = True
        entry = _QueuedPicture(item)
        self._unfinished.append(entry)
        super().put_nowait(entry)

    def unfinished(self) -> list[asyncio.Event]:
        return [entry.done for entry in self._unfinished]

    def _finish(self, entry: _QueuedPicture) -> None:
        entry.done.set()
        self._unfinished.remove(entry)

    def began_dropping(self) -> bool:
        if not self._dropping or self._dropping_reported:
            return False
        self._dropping_reported = True
        return True

    async def get(self) -> OutputImageRawFrame:
        entry = await super().get()
        self._writing = entry
        if self.empty():
            self._dropping = self._dropping_reported = False
        return entry.picture

    def task_done(self) -> None:
        super().task_done()
        writing, self._writing = self._writing, None
        if writing is not None:
            self._finish(writing)

    def drop_interruptible(self) -> None:
        for entry in self._take_queued():
            if entry.picture.interruptible:
                self._finish(entry)
            else:
                super().put_nowait(entry)

    def abandon_writing(self) -> None:
        writing, self._writing = self._writing, None
        if writing is None:
            return
        super().task_done()
        if writing.picture.interruptible:
            self._finish(writing)
            return
        for entry in [writing, *self._take_queued()]:
            super().put_nowait(entry)

    def _take_queued(self) -> list[_QueuedPicture]:
        taken = []
        while not self.empty():
            taken.append(self.get_nowait())
            super().task_done()
        return taken

    async def written(self, *, uninterruptible_only: bool, task: asyncio.Task | None) -> None:
        writing = self._writing
        if writing is None or (uninterruptible_only and writing.picture.interruptible) or task is None:
            return
        done = asyncio.ensure_future(writing.done.wait())
        try:
            await wait([done, task], return_when=asyncio.FIRST_COMPLETED)
        finally:
            done.cancel()


@dataclass
class _SyncedPicture(DataFrame):
    picture: OutputImageRawFrame
    pending_micros: float
    writing: asyncio.Task | None = None
    sequence: int = 0

    @classmethod
    def of(cls, picture: OutputImageRawFrame, pending_micros: float) -> "_SyncedPicture":
        synced = cls(picture=picture, pending_micros=pending_micros)
        synced.interruptible = picture.interruptible
        synced.transport_destination = picture.transport_destination
        return synced


@dataclass
class _AssistantImage(DataFrame):
    picture: AssistantImageRawFrame
    sequence: int

    @classmethod
    def of(cls, picture: AssistantImageRawFrame, sequence: int) -> "_AssistantImage":
        queued = cls(picture=picture, sequence=sequence)
        queued.interruptible = picture.interruptible
        queued.transport_destination = picture.transport_destination
        return queued


class _AudioNormalizer:
    def __init__(self, sample_rate: int, num_channels: int):
        self._sample_rate = sample_rate
        self._num_channels = num_channels
        self._resampler = _PcmResampler(sample_rate, num_channels)
        self._last: OutputAudioRawFrame | None = None

    def normalized(self, frame: OutputAudioRawFrame) -> OutputAudioRawFrame:
        audio = self._resampler.resample(frame.audio, frame.sample_rate, frame.num_channels)
        self._last = frame
        return self._frame(frame, audio)

    def flush(self) -> OutputAudioRawFrame | None:
        last, self._last = self._last, None
        if last is None:
            return None
        try:
            audio = self._resampler.flush()
        except BaseException:
            self._resampler.reset()
            raise
        return self._frame(last, audio) if audio else None

    def held_micros(self) -> float:
        return self._resampler.held_samples * 1_000_000 / self._sample_rate

    def interrupt(self) -> None:
        if self._last is not None and self._last.interruptible:
            self._resampler.reset()
            self._last = None

    def _frame(self, frame: OutputAudioRawFrame, audio: bytes) -> OutputAudioRawFrame:
        return _copied(
            frame,
            audio=audio,
            sample_rate=self._sample_rate,
            num_channels=self._num_channels,
            num_frames=len(audio) // (self._num_channels * 2),
        )


def _resized(frame: OutputImageRawFrame, size: tuple[int, int]) -> OutputImageRawFrame:
    image = Image.frombytes(frame.format or "RGB", frame.size, frame.image).resize(size)
    return OutputImageRawFrame(image.tobytes(), image.size, image.mode)


def _copied(frame: FrameT, **changes: object) -> FrameT:
    copied = copy.copy(frame)
    for name, value in changes.items():
        setattr(copied, name, value)
    return copied


def _has_soundfile_mixer(mixer: object) -> bool:
    if mixer is None:
        return False
    try:
        from pipecat.audio.mixers.soundfile_mixer import SoundfileMixer
    except ImportError:
        return False
    mixers = mixer.values() if isinstance(mixer, Mapping) else [mixer]
    return any(isinstance(each, SoundfileMixer) for each in mixers)


class MoqWasmTransport(BaseTransport):
    """Pipecat transport backed by a `moq_wasm.Session` (each child namespace under `params.room` is a participant).

    - **Events**: `on_connected`, `on_disconnected`, `on_client_connected(id)`, `on_client_disconnected(id)`,
      `on_track_subscribed(MoqWasmTrack)`, `on_error(message, exc)`, `on_room_empty`.
    - **Errors**: If opening the room fails, input and output emit a permanent `ErrorFrame`; configure
      `PipelineWorker(processor_unusable_policy=ProcessorUnusablePolicy.CANCEL)` (or `END`) to stop the pipeline.
      Leave errors emit a non-fatal `ErrorFrame` so shutdown still completes.
    - **Validation**: Raises `ValueError` for output destinations, `audio_in_filter` (use per-participant
      `MoqWasmParticipantInput` instead), non-mono/stereo `audio_out_channels`, `SoundfileMixer` with stereo,
      or non-positive `audio_out_10ms_chunks`. Snapshots `params` on init.
    - **Lifecycle**: Each `input()`/`output()` serves one pipeline run; after cleanup, calling `input()`/`output()`
      returns a fresh instance. `StopFrame` pauses without leaving the room and flushes queued audio/pictures
      (as does `PipelineWorker.flush_pipeline`).
    """

    def __init__(
        self,
        session: Session,
        params: MoqWasmParams,
        input_name: str | None = None,
        output_name: str | None = None,
    ):
        super().__init__(input_name=input_name, output_name=output_name)
        params = _snapshot(params)
        if params.audio_out_destinations or params.video_out_destinations:
            raise ValueError("MoqWasmTransport publishes one broadcast: it takes no output destinations")
        if params.audio_in_filter is not None:
            raise ValueError(
                "MoqWasmTransport's input carries every participant's audio through one filter, which would mix"
                " their state: give each participant a MoqWasmParticipantInput with an audio_in_filter of its own"
            )
        if params.audio_out_channels not in (1, 2):
            raise ValueError("MoqWasmTransport takes mono or stereo output audio")
        if params.audio_out_channels != 1 and _has_soundfile_mixer(params.audio_out_mixer):
            raise ValueError(
                "pipecat's SoundfileMixer mixes its mono files into mono output audio only: set audio_out_channels=1"
            )
        # pipecat's media sender cuts the audio into chunks of this many 10 ms: with none, its loop
        # would queue empty chunks forever.
        if params.audio_out_10ms_chunks <= 0:
            raise ValueError("MoqWasmTransport takes a positive audio_out_10ms_chunks")
        self._params = params
        options = RoomOptions(
            room=params.room,
            participant_id=params.participant_id,
            broadcast=params.broadcast or [*params.room, params.participant_id],
            receive=_receive_options(params),
            audio_out=params.audio_out_enabled,
            video_out=params.video_out_enabled,
            video_out_codec=params.video_out_codec or DEFAULT_VIDEO_OUT_CODEC,
            video_out_size=(params.video_out_width, params.video_out_height),
            video_out_framerate=params.video_out_framerate,
            audio_out_bitrate=params.audio_out_bitrate,
            audio_out_channels=params.audio_out_channels,
            video_out_bitrate=params.video_out_bitrate,
            data_out_tracks=params.data_out_tracks,
            event_timelines_out=params.event_timelines_out,
            empty_timeout=params.empty_timeout,
        )
        self._room = Room(session, options, self)
        self._input: MoqWasmInputTransport | None = None
        self._output: MoqWasmOutputTransport | None = None
        for event in (
            "on_connected",
            "on_disconnected",
            "on_client_connected",
            "on_client_disconnected",
            "on_track_subscribed",
            "on_error",
            "on_room_empty",
        ):
            self._register_event_handler(event)

    async def capture_participant_video(
        self,
        participant_id: str,
        framerate: int | None = 30,
        video_source: str = CAMERA_SOURCE,
        *,
        on_request_only: bool = False,
    ):
        """Receives a video source of a participant in the room at `framerate` pictures a second, or
        every picture when it is None, or only for image requests with `on_request_only`. As in
        pipecat, a `framerate` of 0 means `on_request_only`, and is deprecated."""
        if framerate == 0 and not on_request_only:
            warn_deprecated(
                "`MoqWasmTransport.capture_participant_video(framerate=0)` is deprecated since 1.13.0 and "
                "will be removed in 2.0.0. Use `on_request_only=True` instead.",
                stacklevel=2,
            )
        await self._room.capture(participant_id, video_source, _capture_rate(framerate, on_request_only=on_request_only))

    async def release_participant_video(self, participant_id: str, video_source: str = CAMERA_SOURCE):
        """Stops receiving a video source of a participant, for a publisher that serves one profile to
        all its subscribers, such as ingest-gateway pull; the image requests waiting on it get an error.
        Returns once the source's track is unsubscribed, also when called again after a cancelled
        release. Not part of pipecat's API."""
        await self._room.release(participant_id, video_source)

    def get_client_id(self, client: Any) -> str:
        """The participant id `on_client_connected` passed as `client`."""
        return client

    def input(self) -> MoqWasmInputTransport:
        """The input of the pipeline being built: the same one until it ran, then a new one."""
        if self._input is None or self._input.ran:
            self._input = MoqWasmInputTransport(self._room, self._params, name=self._input_name)
        return self._input

    def output(self) -> MoqWasmOutputTransport:
        """The output of the pipeline being built: the same one until it ran, then a new one."""
        if self._output is None or self._output.ran:
            self._output = MoqWasmOutputTransport(self._room, self._params, name=self._output_name)
        return self._output

    def _receiving_input(self) -> MoqWasmInputTransport:
        return self._input if self._input is not None else self.input()

    def audio_in_sample_rate(self) -> int:
        return self._receiving_input().audio_in_sample_rate()

    async def push_audio(self, pcm: bytes, sample_rate: int, participant_id: str) -> None:
        await self._receiving_input().push_audio(pcm, sample_rate, participant_id)

    async def push_picture(self, picture: ReceivedPicture) -> bool:
        return await self._receiving_input().push_picture(picture)

    async def push_message(self, message: MoqWasmTrackMessage) -> None:
        await self._receiving_input().push_message(message)

    async def answer_image_requests(self, requests: list[UserImageRequestFrame], error: str) -> None:
        await self._receiving_input().answer_image_requests(requests, error)

    async def event(self, name: str, *args: object) -> None:
        await self._call_event_handler(name, *args)

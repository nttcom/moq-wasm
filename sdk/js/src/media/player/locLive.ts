import { latencyMsFromCaptureMicros } from '../internal/clock'
import { parseAudioChannelCount } from '../internal/audioChannelConfig'
import { createBitrateLogger } from '../internal/bitrate'
import { readLocHeader } from '../internal/loc'
import { isOpusSilence } from '../internal/opusSilence'
import type { AudioCatalogMessage, SubgroupObjectWithLoc, SubgroupWorkerMessage } from '../internal/jitterBufferTypes'
import type { DredRecovery } from '../internal/decoders/dredPlayout'
import type {
  AudioDecoderInput,
  AudioDecoderOutput,
  DecodeLag,
  VideoDecoderInput,
  VideoDecoderOutput
} from '../internal/decoders/decoderMessages'
import type { BufferPolicy } from './jitterBuffer'
import { ArrivalGaps } from './arrivalGaps'
import { type AudioVideoSync, LivePlayout } from './livePlayout'
import { type LivePictureKind, type LivePictureSink, createLivePictureSink } from './livePictureSink'
import type { MediaKind } from './trackContext'
import type { MediaCatalogTrack } from '../catalog'
import { type LogSession, receiveWorkerLog } from '../../core/log'

const PRESENTATION_MARGIN_MS = 200
const MICROS_PER_MILLI = 1_000
const MAX_DECODED_FRAME_IDS = 1024

export type DecodedFrameIds = { groupId: bigint; objectId: bigint }

type LocLiveCallbacks = {
  onPresented(picture: HTMLElement): void
  onFrameShown(ids: DecodedFrameIds | undefined, captureMicros: number): void
  onKeyFrameNeeded(groupId: bigint): void
}

export type LiveStats = {
  frameSize: { width: number; height: number } | undefined
  /// Frames per second of video presented over the last second;
  /// undefined while no video is shown.
  videoFramesPerSecond: number | undefined
  /// How long ago, on the shared wall clock, the publisher captured what is
  /// presented now. Live LOC samples carry that capture timestamp.
  viewerDelayMs: number | undefined
  bufferMs: number | undefined
  targetBufferMs: number
  fixedBuffer: boolean
  outputLatencyMs: number
  arrivalSpreadMs: number | undefined
  fastestArrivalDelayMs: number | undefined
  receivedKbps: Record<MediaKind, number>
  syncOffsetMs: number | undefined
  audioBreaks: number
  audioConcealedMs: number
  /// Since playback started: audio rebuilt from the in-band FEC (LBRR) or the
  /// Deep REDundancy (DRED, Opus 1.5) of a later packet, on a track whose
  /// catalog entry marks it.
  audioRecoveredMs: number
  /// Since playback started: video frames never shown, and frames shown more than a frame period late.
  videoDroppedFrames: number
  videoLateFrames: number
  /// Samples dropped for arriving after their time, which happens only with
  /// late samples set to `drop`.
  audioDroppedLateSamples: number
  videoDroppedLateFrames: number
  /// The capture timestamp of the sound heard now; undefined while none plays.
  audioCaptureMicros: number | undefined
  shedMs: number
  /// Longest wait between two objects of that kind within the last
  /// 10 s; undefined until two have arrived. The wait after a silent object
  /// (`SourceOptions.skipSilence`) does not count.
  maxArrivalGapMs: Record<MediaKind, number | undefined>
  /// Median delay from capture to arrival of the live samples of that kind
  /// within the last 10 s. Each carries the offset between the publisher's
  /// and the viewer's clocks; the difference between audio and video cancels it.
  arrivalDelayMs: Record<MediaKind, number | undefined>
}

export class LocLive {
  readonly playout: LivePlayout
  readonly picture: LivePictureSink
  private readonly videoWorker = new Worker(new URL('../internal/decoders/videoDecoder.ts', import.meta.url), {
    type: 'module'
  })
  private readonly audioWorker = new Worker(new URL('../internal/decoders/audioDecoder.ts', import.meta.url), {
    type: 'module'
  })
  private readonly decodedFrameIds = new Map<number, DecodedFrameIds>()
  private readonly cachedFrameKeys = new Set<string>()
  private readonly arrivals: Record<MediaKind, ArrivalGaps> = { video: new ArrivalGaps(), audio: new ArrivalGaps() }
  private audioCodec: string | undefined
  private videoHoldMs = 0
  private readonly receivedKbps: Record<MediaKind, number> = { video: 0, audio: 0 }
  private readonly addReceivedBytes: Record<MediaKind, (byteLength: number) => void> = {
    video: createBitrateLogger((kbps) => {
      this.receivedKbps.video = kbps
    }),
    audio: createBitrateLogger((kbps) => {
      this.receivedKbps.audio = kbps
    })
  }
  /// Audio the decode worker made for frames that had no packet.
  private readonly madeAudioMs: Record<DredRecovery, number> = { lbrr: 0, dred: 0, concealed: 0 }
  shownCaptureMicros: number | undefined
  frameSize: { width: number; height: number } | undefined
  /// The newest decode backlog the video decoder reported.
  decodeLag: DecodeLag = { lagMs: 0, queued: 0 }

  constructor(
    video: HTMLVideoElement,
    canvas: HTMLCanvasElement,
    livePicture: LivePictureKind | undefined,
    private readonly callbacks: LocLiveCallbacks,
    logSession: () => LogSession,
    audioContext?: AudioContext
  ) {
    this.picture = createLivePictureSink(video, canvas, (picture) => callbacks.onPresented(picture), livePicture)
    this.playout = new LivePlayout(
      (frame) => this.show(frame),
      (origin) => {
        if (this.videoHoldMs > 0) {
          this.videoWorker.postMessage({
            type: 'timeline',
            captureMicros: origin?.captureMicros,
            dueAtUnixMs: origin && performance.timeOrigin + origin.atMs
          } satisfies VideoDecoderInput)
        }
        this.audioWorker.postMessage({
          type: 'timeline',
          captureMicros: origin?.captureMicros,
          handOverAtUnixMs: origin && performance.timeOrigin + origin.atMs - this.playout.outputLatencyMs()
        } satisfies AudioDecoderInput)
      },
      audioContext
    )
    this.applyDecoderConfig()
    this.videoWorker.onmessage = (event: MessageEvent<VideoDecoderOutput>) => {
      if (receiveWorkerLog(event.data, logSession())) {
        return
      }
      if (event.data.type === 'keyFrameNeeded') {
        callbacks.onKeyFrameNeeded(event.data.groupId)
        return
      }
      if (event.data.type === 'backlogDropped') {
        this.playout.videoBacklogDropped(event.data.frames)
        return
      }
      if (event.data.type === 'decodeLag') {
        this.decodeLag = event.data
        return
      }
      if (event.data.type === 'frame') {
        const frame = event.data.frame
        const { groupId, objectId } = event.data
        this.decodedFrameIds.set(frame.timestamp, { groupId, objectId })
        if (this.decodedFrameIds.size > MAX_DECODED_FRAME_IDS) {
          this.decodedFrameIds.delete(this.decodedFrameIds.keys().next().value!)
        }
        if (this.cachedFrameKeys.delete(frameKey(groupId, objectId))) {
          this.playout.presentCachedVideo(frame)
        } else {
          this.playout.presentVideo(frame, event.data.receivedAtUnixMs - performance.timeOrigin)
        }
      }
    }
    this.audioWorker.onmessage = (event: MessageEvent<AudioDecoderOutput>) => {
      if (receiveWorkerLog(event.data, logSession())) {
        return
      }
      if (event.data.type === 'audioData') {
        const { audioData, recovery, captureTimestampMicros, silent } = event.data
        if (recovery) {
          this.madeAudioMs[recovery] += audioData.duration / MICROS_PER_MILLI
        }
        this.playout.playAudio(audioData, captureTimestampMicros, silent)
      }
    }
  }

  configureTrack(kind: MediaKind, track: MediaCatalogTrack): void {
    if (kind === 'video') {
      this.videoWorker.postMessage({
        type: 'catalog',
        codec: track.codec,
        descriptionBase64: track.initData
      } satisfies VideoDecoderInput)
      return
    }
    this.audioCodec = track.codec
    this.playout.setVideoArrivalsPaceBuffer(track.datagram !== true)
    this.audioWorker.postMessage(audioCatalogMessage(track))
  }

  push(
    kind: MediaKind,
    groupId: bigint,
    object: SubgroupObjectWithLoc,
    codec: string | undefined,
    cached: boolean
  ): void {
    this.addReceivedBytes[kind](object.objectPayloadLength)
    if (kind === 'audio' && object.objectStatus == null && object.objectPayloadLength > 0) {
      const { timestampMicros, audioLevel } = readLocHeader(object.locHeader)
      if (timestampMicros !== undefined) {
        this.playout.recordAudioLevel(timestampMicros, audioLevel)
      }
    }
    if (cached) {
      this.cachedFrameKeys.add(frameKey(groupId, object.objectId))
    } else if (object.objectPayloadLength > 0) {
      const silent = kind === 'audio' && isOpusSilence(this.audioCodec, object.objectPayloadLength)
      this.arrivals[kind].add(performance.now(), silent)
    }
    const [message, transfer] = objectMessage(groupId, object, codec)
    const worker = kind === 'video' ? this.videoWorker : this.audioWorker
    worker.postMessage(message, transfer)
  }

  setBufferPolicy(policy: BufferPolicy): void {
    this.playout.setBufferPolicy(policy)
    this.applyDecoderConfig()
  }

  setAudioVideoSync(audioVideoSync: AudioVideoSync): void {
    this.playout.setAudioVideoSync(audioVideoSync)
    this.applyDecoderConfig()
  }

  reset(): void {
    this.shownCaptureMicros = undefined
    this.decodeLag = { lagMs: 0, queued: 0 }
    this.picture.detach()
    this.decodedFrameIds.clear()
    this.arrivals.video.reset()
    this.arrivals.audio.reset()
    this.playout.reset()
  }

  dispose(): void {
    this.reset()
    this.videoWorker.terminate()
    this.audioWorker.terminate()
    this.playout.close()
  }

  stats(): Omit<LiveStats, 'videoFramesPerSecond'> {
    const positionMicros = this.playout.positionMicros()
    return {
      frameSize: this.frameSize,
      viewerDelayMs: positionMicros === undefined ? undefined : latencyMsFromCaptureMicros(positionMicros),
      bufferMs: this.playout.bufferMs(),
      targetBufferMs: this.playout.targetBufferMs(),
      fixedBuffer: this.playout.fixedBuffer(),
      outputLatencyMs: this.playout.outputLatencyMs(),
      arrivalSpreadMs: this.playout.arrivalSpreadMs(),
      fastestArrivalDelayMs: this.playout.fastestArrivalDelayMs(),
      receivedKbps: { ...this.receivedKbps },
      syncOffsetMs: this.playout.syncOffsetMs(),
      audioBreaks: this.playout.audioBreaks(),
      audioConcealedMs: this.playout.audioConcealedMs() + this.madeAudioMs.concealed,
      audioRecoveredMs: this.madeAudioMs.lbrr + this.madeAudioMs.dred,
      videoDroppedFrames: this.playout.videoDroppedFrames(),
      videoLateFrames: this.playout.videoLateFrames(),
      audioDroppedLateSamples: this.playout.droppedLateAudio,
      videoDroppedLateFrames: this.playout.droppedLateVideo,
      audioCaptureMicros: this.playout.audioPositionMicros(),
      shedMs: this.playout.shedMs(),
      maxArrivalGapMs: { video: this.arrivals.video.longestMs(), audio: this.arrivals.audio.longestMs() },
      arrivalDelayMs: { video: this.playout.arrivalDelayMs('video'), audio: this.playout.arrivalDelayMs('audio') }
    }
  }

  private show(frame: VideoFrame): void {
    this.shownCaptureMicros = frame.timestamp || undefined
    this.frameSize = { width: frame.displayWidth, height: frame.displayHeight }
    const ids = this.decodedFrameIds.get(frame.timestamp)
    this.decodedFrameIds.delete(frame.timestamp)
    this.callbacks.onFrameShown(ids, frame.timestamp)
    this.picture.present(frame)
  }

  private applyDecoderConfig(): void {
    const holdMs =
      this.playout.audioVideoSync === 'independent'
        ? 0
        : Math.max(0, this.playout.bufferPolicy().minimumMs - PRESENTATION_MARGIN_MS)
    this.videoHoldMs = holdMs
    this.videoWorker.postMessage({
      type: 'config',
      holdMs,
      releaseMarginMs: PRESENTATION_MARGIN_MS
    } satisfies VideoDecoderInput)
  }
}

export function audioCatalogMessage(track: MediaCatalogTrack): AudioCatalogMessage {
  return {
    type: 'catalog',
    codec: track.codec,
    sampleRate: track.samplerate,
    channels: parseAudioChannelCount(track.channelConfig),
    descriptionBase64: track.initData,
    datagram: track.datagram,
    dred: track.dred
  }
}

export function objectMessage(
  groupId: bigint,
  object: SubgroupObjectWithLoc,
  codec?: string
): [SubgroupWorkerMessage, Transferable[]] {
  const objectPayload = new Uint8Array(object.objectPayload)
  const message: SubgroupWorkerMessage = {
    type: 'object',
    groupId,
    codec,
    subgroupStreamObject: {
      subgroupId: object.subgroupId,
      objectId: object.objectId,
      objectPayloadLength: object.objectPayloadLength,
      objectPayload,
      objectStatus: object.objectStatus,
      locHeader: object.locHeader
    }
  }
  return [message, [objectPayload.buffer]]
}

export function formatSyncOffset(offsetMs: number | undefined): string {
  if (offsetMs === undefined) {
    return '--'
  }
  const rounded = Math.round(offsetMs)
  return `${rounded < 0 ? '-' : '+'}${Math.abs(rounded)} ms`
}

export function formatLiveStats(stats: LiveStats): string {
  const size = stats.frameSize ? `${stats.frameSize.width}x${stats.frameSize.height}` : 'no video yet'
  const delay = stats.viewerDelayMs === undefined ? '' : ` · pub to sub delay ${Math.round(stats.viewerDelayMs)} ms`
  const buffer =
    stats.bufferMs === undefined
      ? ''
      : ` · buffer ${Math.round(stats.bufferMs)} ms (${stats.fixedBuffer ? 'fixed' : `target ${Math.round(stats.targetBufferMs)}`})`
  return (
    `${size}${delay}${buffer} · video ${Math.round(stats.receivedKbps.video)} kbps · audio ${Math.round(stats.receivedKbps.audio)} kbps` +
    ` · A/V ${formatSyncOffset(stats.syncOffsetMs)} · audio breaks ${stats.audioBreaks}` +
    ` · concealed ${Math.round(stats.audioConcealedMs)} ms · recovered ${Math.round(stats.audioRecoveredMs)} ms · video ${stats.videoDroppedFrames} dropped / ${stats.videoLateFrames} late` +
    ` · shed ${Math.round(stats.shedMs)} ms` +
    ` · arrival gap A ${formatMs(stats.maxArrivalGapMs.audio)} / V ${formatMs(stats.maxArrivalGapMs.video)} ms` +
    ` · arrival delay A ${formatMs(stats.arrivalDelayMs.audio)} / V ${formatMs(stats.arrivalDelayMs.video)} ms`
  )
}

function frameKey(groupId: bigint, objectId: bigint): string {
  return `${groupId}:${objectId}`
}

function formatMs(gapMs: number | undefined): string {
  return gapMs === undefined ? '--' : String(Math.round(gapMs))
}

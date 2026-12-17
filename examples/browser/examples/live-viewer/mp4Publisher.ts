import {
  Mp4Broadcast,
  Mp4Index,
  type Mp4SampleTable,
  type Mp4VideoTrack,
  type Mp4AudioTrack,
  type StatusState,
  monotonicUnixMicros
} from 'moq-wasm/media'
import { loadMoqt, MoqSession } from 'moq-wasm'
import type { PublishPreview } from './publishPreview'
import { StreamMonitor, type StreamRecord } from './streamMonitor'
import { getErrorMessage } from '../../utils/page'
import { connectOptions } from '../../utils/access'
import { t } from '../../utils/i18n'

const MILLIS_PER_MICRO = 1 / 1_000
const ATOM_HEADER_LENGTH = 8
const LARGE_ATOM_HEADER_LENGTH = 16
const MOOV = 'moov'
const AUDIO_SAMPLE_KIND = 1

type LogLevel = 'info' | 'warn' | 'error'

export type Mp4PublisherCallbacks = {
  onStatus(text: string, state: StatusState): void
  onLog(level: LogLevel, message: string): void
}

export type Mp4PublishOptions = {
  file: File
  url: string
  namespace: string[]
  loop: boolean
}

/// The columns of `Mp4SampleTable` are copied out of wasm memory on every
/// access, so they are read once.
type SampleColumns = {
  kind: Uint8Array
  offset: Float64Array
  size: Uint32Array
  dtsMicros: Float64Array
  ptsMicros: Float64Array
  sync: Uint8Array
}

type Mp4Media = {
  file: File
  index: Mp4Index
  samples: SampleColumns
  video: Mp4VideoTrack
  audio?: Mp4AudioTrack
  firstPresentationMicros: number
  /// Timestamps pushed to the broadcast count from this, so neither
  /// presentation nor decode time is negative.
  firstDecodeMicros: number
  reorderDelayMicros: number
  durationMicros: number
}

/// Reads the samples of an MP4 file and paces them like a live encoder into
/// `Mp4Broadcast`, which publishes them as ingest-gateway does. It publishes on a
/// session of its own, so stopping it leaves the viewer's session open.
export class Mp4Publisher {
  readonly sentStreams = new StreamMonitor()
  private broadcast: Mp4Broadcast | undefined
  private readonly trackDeliveryIds = new Map<string, bigint>()
  private running: Promise<void> | undefined
  private stopRequested = false

  constructor(
    private readonly callbacks: Mp4PublisherCallbacks,
    private readonly preview: PublishPreview
  ) {}

  async start(options: Mp4PublishOptions): Promise<void> {
    await this.stop()
    const media = await openMp4(options.file)
    let session: MoqSession | undefined
    let broadcast: Mp4Broadcast | undefined
    try {
      this.sentStreams.reset()
      this.trackDeliveryIds.clear()
      session = await MoqSession.connect(options.url, connectOptions())
      broadcast = session.mp4Broadcast(options.namespace, media.index)
      await broadcast.announce()
    } catch (error) {
      broadcast?.free()
      session?.close()
      media.index.free()
      throw error
    }
    this.broadcast = broadcast
    this.stopRequested = false
    this.preview.start(media.video.codec, media.reorderDelayMicros)
    this.running = this.publish(session, broadcast, media, options)
    this.callbacks.onStatus(
      t(
        `${options.file.name} (${describeMedia(media)}) を ${options.namespace.join('/')} へ Publish 中`,
        `Publishing ${options.file.name} (${describeMedia(media)}) to ${options.namespace.join('/')}`
      ),
      'ok'
    )
    this.callbacks.onLog('info', `publishing ${options.file.name} to ${options.url} ${options.namespace.join('/')}`)
  }

  async stop(): Promise<void> {
    this.stopRequested = true
    await this.running
    this.running = undefined
  }

  get publishing(): boolean {
    return this.broadcast !== undefined
  }

  /// Refreshes `sentStreams` from the broadcast and returns its snapshot.
  sentStreamRecords(): StreamRecord[] {
    if (this.broadcast) {
      this.sentStreams.replace(this.broadcast.streams().map((stream) => this.toStreamRecord(stream)))
    }
    return this.sentStreams.snapshot()
  }

  /// The final status is reported once the session is closed, so a reader of
  /// `Publish を停止しました` knows the relay has seen the publisher leave.
  private async publish(
    session: MoqSession,
    broadcast: Mp4Broadcast,
    media: Mp4Media,
    options: Mp4PublishOptions
  ): Promise<void> {
    let status: Parameters<Mp4PublisherCallbacks['onStatus']>
    try {
      const completed = await this.pace(broadcast, media, options)
      status = [
        completed ? t('Publish が完了しました', 'Publish finished') : t('Publish を停止しました', 'Publish stopped'),
        'idle'
      ]
    } catch (error) {
      status = [
        t(`Publish に失敗しました: ${getErrorMessage(error)}`, `Publish failed: ${getErrorMessage(error)}`),
        'error'
      ]
      this.callbacks.onLog('error', `publish: ${getErrorMessage(error)}`)
    }
    this.broadcast = undefined
    this.preview.stop()
    media.index.free()
    session.close()
    await session.closed
    broadcast.free()
    this.callbacks.onStatus(...status)
  }

  /// Samples go out in decode order, each at its decode time plus the file's
  /// reorder delay on the wall clock, the way a live encoder with B-frames
  /// emits them. Sending at the presentation time instead would hold a
  /// P-frame until it is shown and deliver the B-frames that precede it late.
  private async pace(broadcast: Mp4Broadcast, media: Mp4Media, options: Mp4PublishOptions): Promise<boolean> {
    let passOriginMicros = monotonicUnixMicros()
    let passOffsetMicros = 0
    do {
      for (let index = 0; index < media.samples.size.length; index++) {
        if (this.stopRequested) {
          return false
        }
        const sendMicros =
          passOriginMicros + (media.samples.dtsMicros[index] - media.firstPresentationMicros) + media.reorderDelayMicros
        const payload = await readSamplePayload(media, index)
        await sleepUntilUnixMicros(sendMicros)
        const ptsMicros = passOffsetMicros + media.samples.ptsMicros[index] - media.firstDecodeMicros
        if (isAudioSample(media, index)) {
          broadcast.pushAudio(payload, ptsMicros)
          continue
        }
        const isSync = media.samples.sync[index] === 1
        const dtsMicros = passOffsetMicros + media.samples.dtsMicros[index] - media.firstDecodeMicros
        this.preview.decode(
          payload,
          isSync,
          passOriginMicros + (media.samples.ptsMicros[index] - media.firstPresentationMicros)
        )
        broadcast.pushVideo(payload, isSync, ptsMicros, dtsMicros)
      }
      passOriginMicros += media.durationMicros
      passOffsetMicros += media.durationMicros
    } while (options.loop)
    return true
  }

  private toStreamRecord(stream: ReturnType<Mp4Broadcast['streams']>[number]): StreamRecord {
    try {
      let deliveryId = this.trackDeliveryIds.get(stream.track)
      if (deliveryId === undefined) {
        deliveryId = BigInt(this.trackDeliveryIds.size)
        this.trackDeliveryIds.set(stream.track, deliveryId)
      }
      return {
        kind: 'subscribe',
        deliveryId,
        track: stream.track,
        groupId: stream.groupId,
        lastGroupId: stream.groupId,
        openedAt: stream.openedAtMs,
        finishedAt: stream.finishedAtMs,
        bytes: stream.bytes,
        objects: stream.objectSentAtMs.length,
        groups: new Map([
          [
            stream.groupId,
            {
              receivedAt: new Map(Array.from(stream.objectSentAtMs, (sentAt, objectId) => [BigInt(objectId), sentAt])),
              captureAt: new Map()
            }
          ]
        ])
      }
    } finally {
      stream.free()
    }
  }
}

function isAudioSample(media: Mp4Media, index: number): boolean {
  return media.samples.kind[index] === AUDIO_SAMPLE_KIND
}

async function readSamplePayload(media: Mp4Media, index: number): Promise<Uint8Array> {
  const offset = media.samples.offset[index]
  const data = new Uint8Array(await media.file.slice(offset, offset + media.samples.size[index]).arrayBuffer())
  return isAudioSample(media, index) ? data : media.index.annexBVideoSample(data, media.samples.sync[index] === 1)
}

async function sleepUntilUnixMicros(dueMicros: number): Promise<void> {
  const delayMs = (dueMicros - monotonicUnixMicros()) * MILLIS_PER_MICRO
  if (delayMs > 0) {
    await new Promise((resolve) => setTimeout(resolve, delayMs))
  }
}

async function openMp4(file: File): Promise<Mp4Media> {
  await loadMoqt()
  const index = new Mp4Index(await readMoovAtom(file), file.size)
  try {
    const video = index.video()
    if (!video) {
      throw new Error('the file has no H.264 video track')
    }
    const samples = readSampleColumns(index.samples())
    return {
      file,
      index,
      samples,
      video,
      audio: index.audio(),
      firstPresentationMicros: samples.ptsMicros.reduce((earliest, pts) => Math.min(earliest, pts), Infinity),
      firstDecodeMicros: samples.dtsMicros.reduce((earliest, dts) => Math.min(earliest, dts), Infinity),
      reorderDelayMicros: index.reorderDelayMicros(),
      durationMicros: index.durationMicros()
    }
  } catch (error) {
    index.free()
    throw error
  }
}

/// ISO/IEC 14496-12 §4.2: a top-level atom starts with its 32-bit size and
/// type; a size of 1 puts the 64-bit size next and a size of 0 runs to the
/// end of the file. Only the headers are read until the `moov` atom is found.
async function readMoovAtom(file: File): Promise<Uint8Array> {
  let offset = 0
  while (offset + ATOM_HEADER_LENGTH <= file.size) {
    const header = new DataView(await file.slice(offset, offset + LARGE_ATOM_HEADER_LENGTH).arrayBuffer())
    const kind = String.fromCharCode(header.getUint8(4), header.getUint8(5), header.getUint8(6), header.getUint8(7))
    let size = header.getUint32(0)
    if (size === 1) {
      size = Number(header.getBigUint64(ATOM_HEADER_LENGTH))
    } else if (size === 0) {
      size = file.size - offset
    }
    if (size < ATOM_HEADER_LENGTH) {
      throw new Error(`invalid ${kind} atom size ${size}`)
    }
    if (kind === MOOV) {
      return new Uint8Array(await file.slice(offset, offset + size).arrayBuffer())
    }
    offset += size
  }
  throw new Error('the file has no moov atom')
}

function readSampleColumns(table: Mp4SampleTable): SampleColumns {
  try {
    return {
      kind: table.kind,
      offset: table.offset,
      size: table.size,
      dtsMicros: table.dtsMicros,
      ptsMicros: table.ptsMicros,
      sync: table.sync
    }
  } finally {
    table.free()
  }
}

function describeMedia(media: Mp4Media): string {
  const video = `${media.video.width}x${media.video.height} ${media.video.codec}`
  return media.audio ? `${video}, ${media.audio.codec}` : video
}

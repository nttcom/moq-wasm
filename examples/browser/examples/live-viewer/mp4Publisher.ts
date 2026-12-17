import { type Mp4Broadcast, type Mp4File, type StatusState, monotonicUnixMicros, openMp4 } from 'moq-wasm/media'
import { MoqSession } from 'moq-wasm'
import type { PublishPreview } from './publishPreview'
import { StreamMonitor, type StreamRecord } from './streamMonitor'
import { getErrorMessage } from '../../utils/page'
import { connectOptions } from '../../utils/access'
import { t } from '../../utils/i18n'

const MILLIS_PER_MICRO = 1 / 1_000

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
      broadcast = media.mp4Broadcast(session, options.namespace)
      await broadcast.announce()
    } catch (error) {
      broadcast?.free()
      session?.close()
      media.free()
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
    media: Mp4File,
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
    media.free()
    session.close()
    await session.closed
    broadcast.free()
    this.callbacks.onStatus(...status)
  }

  /// Samples go out in decode order, each at its decode time plus the file's
  /// reorder delay on the wall clock, the way a live encoder with B-frames
  /// emits them. Sending at the presentation time instead would hold a
  /// P-frame until it is shown and deliver the B-frames that precede it late.
  private async pace(broadcast: Mp4Broadcast, media: Mp4File, options: Mp4PublishOptions): Promise<boolean> {
    let passOriginMicros = monotonicUnixMicros()
    let passOffsetMicros = 0
    do {
      for (let index = 0; index < media.sampleCount; index++) {
        if (this.stopRequested) {
          return false
        }
        const dtsMicros = media.sampleDtsMicros(index)
        const ptsMicros = media.samplePtsMicros(index)
        const sendMicros = passOriginMicros + (dtsMicros - media.firstPresentationMicros) + media.reorderDelayMicros
        const payload = await media.readSamplePayload(index)
        await sleepUntilUnixMicros(sendMicros)
        const presentationMicros = passOffsetMicros + ptsMicros - media.firstDecodeMicros
        if (media.isAudioSample(index)) {
          broadcast.pushAudio(payload, presentationMicros)
          continue
        }
        const isSync = media.isSyncSample(index)
        const decodeMicros = passOffsetMicros + dtsMicros - media.firstDecodeMicros
        this.preview.decode(payload, isSync, passOriginMicros + (ptsMicros - media.firstPresentationMicros))
        broadcast.pushVideo(payload, isSync, presentationMicros, decodeMicros)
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

async function sleepUntilUnixMicros(dueMicros: number): Promise<void> {
  const delayMs = (dueMicros - monotonicUnixMicros()) * MILLIS_PER_MICRO
  if (delayMs > 0) {
    await new Promise((resolve) => setTimeout(resolve, delayMs))
  }
}

function describeMedia(media: Mp4File): string {
  const video = `${media.video.width}x${media.video.height} ${media.video.codec}`
  return media.audio ? `${video}, ${media.audio.codec}` : video
}

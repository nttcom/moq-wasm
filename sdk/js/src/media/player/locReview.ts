import { CanvasSink } from './livePictureSink'
import type { ReviewClock } from './reviewClock'
import { ReviewPlayout } from './reviewPlayout'
import type { ReviewFrame } from './rewind'
import type { Playhead } from './deliveryObserver'
import type { PlayerLogLevel } from './trackContext'

const REVIEW_VIDEO_AHEAD_FRAMES = 30
const REVIEW_HANDOVER_MICROS = 500_000

type LocReviewCallbacks = {
  onFrameShown(captureMicros: number, playhead: Playhead | undefined): void
  onSoundPlayed(captureMicros: number): void
  onClockStarted(): void
  onLog(level: PlayerLogLevel, message: string): void
}

export class LocReview {
  readonly playout: ReviewPlayout
  private readonly frameIds = new Map<number, Omit<Playhead, 'captureMicros'>>()
  private readonly picture: CanvasSink

  constructor(
    readonly canvas: HTMLCanvasElement,
    private readonly callbacks: LocReviewCallbacks,
    clock: ReviewClock
  ) {
    this.picture = new CanvasSink(canvas)
    this.playout = new ReviewPlayout(
      (frame) => this.show(frame),
      (message) => callbacks.onLog('error', message),
      clock,
      () => callbacks.onClockStarted()
    )
  }

  clearFrameIds(): void {
    this.frameIds.clear()
  }

  async play(
    frames: ReviewFrame[],
    audio: ReviewFrame[],
    config: VideoDecoderConfig | undefined,
    audioConfig: AudioDecoderConfig | undefined,
    originMicros: number,
    isCurrent: () => boolean
  ): Promise<boolean> {
    const decodesVideo = frames.length > 0 && config !== undefined
    if (!decodesVideo) {
      this.playout.releaseClock()
    }
    if (audioConfig) {
      this.playout.decodeAudio(audio, audioConfig)
    }
    if (decodesVideo) {
      await this.decodeVideo(frames, config, originMicros, isCurrent)
      if (isCurrent()) {
        // A decoder that closed before showing a frame has not released it.
        this.playout.releaseClock()
      }
    }
    const last = (frames.length > 0 ? frames : audio).at(-1)?.captureMicros
    if (last !== undefined) {
      const onWait =
        frames.length > 0 ? undefined : (captureMicros: number) => this.callbacks.onSoundPlayed(captureMicros)
      await this.playout.waitUntilDue(last - REVIEW_HANDOVER_MICROS, isCurrent, onWait)
    }
    return isCurrent()
  }

  private async decodeVideo(
    frames: ReviewFrame[],
    config: VideoDecoderConfig,
    originMicros: number,
    isCurrent: () => boolean
  ): Promise<void> {
    const decoder = new VideoDecoder({
      output: (frame) => {
        if (!isCurrent()) {
          frame.close()
          return
        }
        this.playout.presentVideo(frame)
      },
      error: (error) => this.callbacks.onLog('error', `review decoder: ${error.message}`)
    })
    decoder.configure(config)

    const origin = frames[0].captureMicros ?? originMicros
    for (const frame of frames) {
      while (isCurrent() && this.playout.queuedVideo + decoder.decodeQueueSize > REVIEW_VIDEO_AHEAD_FRAMES) {
        await new Promise((resolve) => setTimeout(resolve, 20))
      }
      if (!isCurrent() || decoder.state === 'closed') {
        break
      }
      if (frame.captureMicros !== undefined && frame.deliveryId !== undefined) {
        this.frameIds.set(frame.captureMicros, {
          kind: 'fetch',
          deliveryId: frame.deliveryId,
          groupId: frame.groupId,
          objectId: frame.objectId
        })
      }
      decoder.decode(
        new EncodedVideoChunk({
          type: frame.objectId === 0n ? 'key' : 'delta',
          timestamp: frame.captureMicros ?? origin,
          data: frame.data
        })
      )
    }
    if (decoder.state !== 'closed') {
      await decoder.flush().catch(() => undefined)
      decoder.close()
    }
  }

  private show(frame: VideoFrame): void {
    const captureMicros = frame.timestamp
    const ids = this.frameIds.get(captureMicros)
    this.frameIds.delete(captureMicros)
    this.picture.present(frame)
    this.callbacks.onFrameShown(captureMicros, ids && { ...ids, captureMicros })
  }
}

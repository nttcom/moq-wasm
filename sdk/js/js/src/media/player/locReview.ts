import { CanvasSink } from './livePictureSink'
import type { ReviewClock } from './reviewClock'
import { ReviewPlayout } from './reviewPlayout'
import type { ReviewFrame } from './rewind'
import type { Playhead } from './deliveryObserver'
import type { LogLevel } from './trackContext'

const REVIEW_VIDEO_AHEAD_FRAMES = 30
const REVIEW_HANDOVER_MICROS = 500_000

type LocReviewCallbacks = {
  onFrameShown(captureMicros: number, playhead: Playhead | undefined): void
  /// The capture time of the sound playing now, while a window without video plays.
  onSoundPlayed(captureMicros: number): void
  onLog(level: LogLevel, message: string): void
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
      clock
    )
  }

  clearFrameIds(): void {
    this.frameIds.clear()
  }

  /// The window's audio is decoded up front. Frames are decoded a little ahead
  /// of their presentation, not the whole window at once: decoded frames hold
  /// GPU memory until they are shown. The function returns shortly before the
  /// last frame is due so the next window is decoded in time to follow on; a
  /// window without video returns shortly before its last sound is due instead,
  /// reporting the position of its sound while it waits. `config` may be
  /// undefined only for a window without video.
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
      // No frame at the position will be shown to release a held clock.
      this.playout.releaseClock()
    }
    if (audioConfig) {
      this.playout.decodeAudio(audio, audioConfig)
    }
    if (decodesVideo) {
      await this.decodeVideo(frames, config, originMicros, isCurrent)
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
      if (frame.captureMicros !== undefined && frame.requestId !== undefined) {
        this.frameIds.set(frame.captureMicros, {
          kind: 'fetch',
          trackAlias: frame.requestId,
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

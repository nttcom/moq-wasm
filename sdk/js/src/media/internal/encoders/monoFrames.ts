const MICROS_PER_SECOND = 1_000_000

export type MonoFrame = { pcm: Float32Array; timestampMicros: number }

/// Cuts planar PCM batches of any length into mono frames of `frameSize`
/// samples, each the average of the channels. A frame is stamped from the
/// first batch's timestamp and the samples before it, as Chrome's encoder
/// stamps its outputs, so the frames sit exactly `frameSize` samples apart.
export class MonoFrames {
  private readonly frame: Float32Array
  private filled = 0
  private originMicros: number | undefined
  private framesEmitted = 0

  constructor(
    private readonly frameSize: number,
    private readonly sampleRate: number
  ) {
    this.frame = new Float32Array(frameSize)
  }

  /// Whether the next sample starts a frame.
  get atFrameStart(): boolean {
    return this.filled === 0
  }

  push(channels: readonly Float32Array[], timestampMicros: number): MonoFrame[] {
    this.originMicros ??= timestampMicros
    const frames: MonoFrame[] = []
    const length = channels[0]?.length ?? 0
    for (let index = 0; index < length; index += 1) {
      let sum = 0
      for (const channel of channels) {
        sum += channel[index]
      }
      this.frame[this.filled] = sum / channels.length
      this.filled += 1
      if (this.filled === this.frameSize) {
        frames.push({ pcm: this.frame.slice(), timestampMicros: this.timestampOf(this.framesEmitted) })
        this.framesEmitted += 1
        this.filled = 0
      }
    }
    return frames
  }

  private timestampOf(frame: number): number {
    return this.originMicros! + Math.round((frame * this.frameSize * MICROS_PER_SECOND) / this.sampleRate)
  }
}

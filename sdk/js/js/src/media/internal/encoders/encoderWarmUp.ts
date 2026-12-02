export interface WarmableEncoder {
  warmUp(frame: VideoFrame): Promise<void>
}

/// Drops live frames until every new encoder has flushed one warm-up frame.
///
/// Chrome's first encoder of a process takes seconds to become ready on a Mac.
/// Meanwhile the camera stops capturing, and the frames captured just before
/// arrive together once the encoder is ready; encoded, they would go out
/// seconds late as if live. The warm-up waits on `flush()`, not on an output,
/// because an encoder that looks ahead (latencyMode 'quality') may hold the
/// output of a single frame until it is flushed.
export class EncoderWarmUp {
  private warming: Promise<unknown> | undefined
  private warm = false

  constructor(private readonly onFailed: (error: unknown) => void) {}

  reset(): void {
    this.warming = undefined
    this.warm = false
  }

  admit(frame: VideoFrame, encoders: WarmableEncoder[]): boolean {
    if (this.warm) {
      return true
    }
    if (!this.warming) {
      const warming = Promise.all(encoders.map((encoder) => encoder.warmUp(frame)))
      this.warming = warming
      warming.then(
        () => this.finish(warming),
        (error) => {
          if (this.finish(warming)) {
            this.onFailed(error)
          }
        }
      )
    }
    return false
  }

  private finish(warming: Promise<unknown>): boolean {
    if (this.warming !== warming) {
      return false
    }
    this.warm = true
    return true
  }
}

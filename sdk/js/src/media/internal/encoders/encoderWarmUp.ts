export interface WarmableEncoder {
  warmUp(frame: VideoFrame): Promise<void>
}

/// Drops live frames until every new encoder has flushed one warm-up frame: see
/// *映像 encoder ウォームアップ* in docs/architecture/wasm/browser-sdk.md. Waits on
/// `flush()`, not on an output, because an encoder that looks ahead
/// (latencyMode 'quality') may hold a single frame's output until then.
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

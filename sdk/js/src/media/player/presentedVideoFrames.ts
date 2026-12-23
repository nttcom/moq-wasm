const WINDOW_MS = 1_000

/// Frames presented over the last second. `present` records each frame at the
/// wall time it is shown; `framesPerSecond` counts those still within the
/// window, so a picture whose frames stop reports 0.
export class PresentedVideoFrames {
  private readonly presentedAtMs: number[] = []
  private shown = false

  present(nowMs: number): void {
    this.presentedAtMs.push(nowMs)
    while (nowMs - this.presentedAtMs[0] >= WINDOW_MS) {
      this.presentedAtMs.shift()
    }
    this.shown = true
  }

  /// `undefined` until a frame has been presented since the last `reset`.
  framesPerSecond(nowMs: number): number | undefined {
    if (!this.shown) {
      return undefined
    }
    let frames = 0
    for (let index = this.presentedAtMs.length - 1; index >= 0; index -= 1) {
      if (nowMs - this.presentedAtMs[index] >= WINDOW_MS) {
        break
      }
      frames += 1
    }
    return frames
  }

  reset(): void {
    this.presentedAtMs.length = 0
    this.shown = false
  }
}

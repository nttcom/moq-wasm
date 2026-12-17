const WINDOW_MS = 1_000
const MAX_FRAMES = 512

/// Frames presented over the last second. `present` records each frame at the
/// wall time it is shown; `framesPerSecond` counts those still within the
/// window, so a picture whose frames stop reports 0.
export class PresentedVideoFrames {
  private readonly presentedAtMs = new Float64Array(MAX_FRAMES)
  private next = 0
  private stored = 0
  private shown = false

  present(nowMs: number): void {
    this.presentedAtMs[this.next] = nowMs
    this.next = (this.next + 1) % MAX_FRAMES
    if (this.stored < MAX_FRAMES) {
      this.stored += 1
    }
    this.shown = true
  }

  /// `undefined` until a frame has been presented since the last `reset`.
  framesPerSecond(nowMs: number): number | undefined {
    if (!this.shown) {
      return undefined
    }
    let frames = 0
    for (let index = 0; index < this.stored; index += 1) {
      const atMs = this.presentedAtMs[(this.next - 1 - index + MAX_FRAMES) % MAX_FRAMES]
      if (nowMs - atMs >= WINDOW_MS) {
        break
      }
      frames += 1
    }
    return frames
  }

  reset(): void {
    this.next = 0
    this.stored = 0
    this.shown = false
  }
}

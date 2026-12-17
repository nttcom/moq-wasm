export const RESEND_AFTER_MS = 1_000

export function capturesOnlyOnChange(track: MediaStreamTrack): boolean {
  return track.getSettings().displaySurface !== undefined || 'canvas' in track
}

/// Has the last frame encoded again while the source brings no newer one.
/// Chrome captures a still screen or canvas only when it changes, and a player
/// counts a picture that stands still as held up on the path. The repeat of an
/// unchanged picture encodes to a small delta frame.
export class StillFrameResend {
  private held: { frame: VideoFrame; atMs: number } | undefined
  private timer: ReturnType<typeof setTimeout> | undefined
  private stopped = false

  constructor(
    private readonly resend: (frame: VideoFrame, timestampMicros: number) => void,
    private readonly nowMs: () => number = () => performance.now()
  ) {}

  arrived(frame: VideoFrame): void {
    if (this.stopped) {
      return
    }
    this.held?.frame.close()
    this.held = { frame: frame.clone(), atMs: this.nowMs() }
    clearTimeout(this.timer)
    this.timer = setTimeout(() => this.fire(), RESEND_AFTER_MS)
  }

  stop(): void {
    this.stopped = true
    clearTimeout(this.timer)
    this.held?.frame.close()
    this.held = undefined
  }

  private fire(): void {
    if (this.held) {
      const { frame, atMs } = this.held
      this.resend(frame, frame.timestamp + Math.round((this.nowMs() - atMs) * 1000))
    }
  }
}

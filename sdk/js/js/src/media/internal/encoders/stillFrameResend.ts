import { STALL_MS } from '../../player/stallWatch'

/// Half a player's stall timeout, so a resent frame arrives in time despite the
/// path's jitter.
export const RESEND_AFTER_MS = STALL_MS / 2

/// Has the last frame encoded again while the source brings no newer one.
/// Chrome captures a still screen or canvas only when it changes, and a player
/// counts a picture that stands still as held up on the path, so every video
/// sends a frame at least each `RESEND_AFTER_MS`. A source that brings frames
/// faster never sees a resend. The repeat of an unchanged picture encodes to a
/// small delta frame.
export class StillFrameResend {
  private held: { frame: VideoFrame; atMs: number } | undefined
  private timer: ReturnType<typeof setTimeout> | undefined
  private stopped = false

  /// `resend` takes the held frame, which stays open until another one is
  /// held, and the timestamp of its repeat: the held frame's, advanced by the
  /// time since it was held.
  constructor(
    private readonly resend: (frame: VideoFrame, timestampMicros: number) => void,
    private readonly nowMs: () => number = () => performance.now()
  ) {}

  /// Call for every frame given to the encoders, encoded or dropped: holds a
  /// clone of it in place of the frame held and restarts the wait.
  arrived(frame: VideoFrame): void {
    if (this.stopped) {
      return
    }
    this.held?.frame.close()
    this.held = { frame: frame.clone(), atMs: this.nowMs() }
    clearTimeout(this.timer)
    this.timer = setTimeout(() => this.fire(), RESEND_AFTER_MS)
  }

  /// Closes the frame held; later calls do nothing.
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

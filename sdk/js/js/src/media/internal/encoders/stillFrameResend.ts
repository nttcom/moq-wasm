/// About one frame a second: a still 1080p picture costs a few kbps, a
/// subscriber taking the track up again waits at most this long for its
/// keyframe, and a player counts three missed repeats, 3 s, as stalled.
export const RESEND_AFTER_MS = 1_000

/// Whether `track` brings a frame only when its picture changes: a shared
/// screen (`getDisplayMedia`, whose settings name a `displaySurface`) or a
/// canvas (`captureStream`, a `CanvasCaptureMediaStreamTrack`). A camera keeps
/// bringing frames, so one that stops is held up and should show as stalled.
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

  /// `resend` takes the held frame, which stays open until another one is
  /// held, and the timestamp of its repeat: the held frame's, advanced by the
  /// time since it was held.
  constructor(
    private readonly resend: (frame: VideoFrame, timestampMicros: number) => void,
    private readonly nowMs: () => number = () => performance.now()
  ) {}

  /// Call for every frame given to the encoders, encoded or dropped.
  arrived(frame: VideoFrame): void {
    if (this.stopped) {
      return
    }
    this.held?.frame.close()
    this.held = { frame: frame.clone(), atMs: this.nowMs() }
    clearTimeout(this.timer)
    this.timer = setTimeout(() => this.fire(), RESEND_AFTER_MS)
  }

  /// Closes the frame held; later `arrived` calls do nothing.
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

const MICROS_PER_MILLI = 1_000
const POSITION_STALE_MS = 1_000

/// Maps capture timestamps onto the local clock so that audio and video
/// captured at the same instant are presented at the same instant.
export type PlayoutOrigin = { captureMicros: number; atMs: number }

export class PlayoutClock {
  private origin: PlayoutOrigin | undefined

  /// `originListener` is called whenever the mapping from capture time to local time changes.
  constructor(private readonly originListener?: (origin: PlayoutOrigin | undefined) => void) {}

  private originChanged(): void {
    this.originListener?.(this.origin && { ...this.origin })
  }

  get anchored(): boolean {
    return this.origin !== undefined
  }

  /// How long after its capture a sample is presented, measured with the
  /// capture timestamp in local milliseconds.
  get offsetMs(): number | undefined {
    return this.origin && this.origin.atMs - this.origin.captureMicros / MICROS_PER_MILLI
  }

  anchor(captureMicros: number, atMs: number): void {
    this.origin = { captureMicros, atMs }
    this.originChanged()
  }

  dueAt(captureMicros: number): number | undefined {
    if (!this.origin) {
      return undefined
    }
    return this.origin.atMs + (captureMicros - this.origin.captureMicros) / MICROS_PER_MILLI
  }

  /// Moves every playout time by `deltaMs`; the audio playout reports how far
  /// the device clock has run from this one.
  shift(deltaMs: number): void {
    if (this.origin) {
      this.origin = { ...this.origin, atMs: this.origin.atMs + deltaMs }
      this.originChanged()
    }
  }

  reset(): void {
    this.origin = undefined
    this.originChanged()
  }
}

/// The capture timestamp presented at `nowMs`, extrapolated from `last`;
/// undefined when `last` is older than `POSITION_STALE_MS`.
export function positionMicrosFrom(
  last: { captureMicros: number | undefined; atMs: number } | undefined,
  nowMs: number
): number | undefined {
  if (!last || last.captureMicros === undefined || nowMs - last.atMs > POSITION_STALE_MS) {
    return undefined
  }
  return last.captureMicros + (nowMs - last.atMs) * MICROS_PER_MILLI
}

type PlayoutPosition = { positionMicrosAt(nowMs: number): number | undefined }

export function syncOffsetMs(video: PlayoutPosition, audio: PlayoutPosition): number | undefined {
  const nowMs = performance.now()
  const videoMicros = video.positionMicrosAt(nowMs)
  const audioMicros = audio.positionMicrosAt(nowMs)
  if (videoMicros === undefined || audioMicros === undefined) {
    return undefined
  }
  return (videoMicros - audioMicros) / MICROS_PER_MILLI
}

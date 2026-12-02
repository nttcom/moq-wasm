const MICROS_PER_MILLI = 1_000
const POSITION_STALE_MS = 1_000

export type PlayoutOrigin = { captureMicros: number; atMs: number }

export class PlayoutClock {
  private origin: PlayoutOrigin | undefined

  constructor(private readonly originListener?: (origin: PlayoutOrigin | undefined) => void) {}

  private originChanged(): void {
    this.originListener?.(this.origin && { ...this.origin })
  }

  get anchored(): boolean {
    return this.origin !== undefined
  }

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

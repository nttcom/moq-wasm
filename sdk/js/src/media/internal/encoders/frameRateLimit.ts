const EARLY_TOLERANCE = 0.4

export class FrameRateLimit {
  private readonly intervalMicros: number
  private nextDueMicros: number | undefined

  constructor(framerate: number) {
    this.intervalMicros = 1_000_000 / framerate
  }

  admit(timestampMicros: number, keyframe: boolean): boolean {
    const due = this.nextDueMicros
    if (keyframe || due === undefined || Math.abs(timestampMicros - due) >= 2 * this.intervalMicros) {
      this.nextDueMicros = timestampMicros + this.intervalMicros
      return true
    }
    if (timestampMicros < due - EARLY_TOLERANCE * this.intervalMicros) {
      return false
    }
    this.nextDueMicros = due + this.intervalMicros
    return true
  }
}

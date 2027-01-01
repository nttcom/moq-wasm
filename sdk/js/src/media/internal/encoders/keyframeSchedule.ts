export class KeyframeSchedule {
  private lastKeyframeMicros: number | undefined

  constructor(private readonly intervalMicros: number) {}

  reset(): void {
    this.lastKeyframeMicros = undefined
  }

  isKeyframe(timestampMicros: number, forced: boolean): boolean {
    const keyframe =
      forced ||
      this.lastKeyframeMicros === undefined ||
      timestampMicros - this.lastKeyframeMicros >= this.intervalMicros
    if (keyframe) {
      this.lastKeyframeMicros = timestampMicros
    }
    return keyframe
  }
}

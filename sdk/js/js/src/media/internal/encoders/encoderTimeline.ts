export class EncoderTimeline {
  private offsetMicros: number | undefined

  constructor(
    private readonly publicationStartMicros: number,
    private readonly fallbackOffsetMicros: number
  ) {}

  place(chunkTimestampMicros: number, captureMicros: number | undefined): number {
    this.offsetMicros ??=
      captureMicros === undefined
        ? this.fallbackOffsetMicros
        : captureMicros - this.publicationStartMicros - chunkTimestampMicros
    return chunkTimestampMicros + this.offsetMicros
  }
}

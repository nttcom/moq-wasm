import { monotonicUnixMicros } from '../internal/clock'
import { type LocHeader, readLocHeader } from '../internal/loc'

export class ArrivalLag {
  private lagMicros: number | undefined

  observe(locHeader: LocHeader | undefined): number | undefined {
    const { timestampMicros, mediaTime } = readLocHeader(locHeader)
    if (timestampMicros !== undefined && !mediaTime) {
      this.lagMicros = monotonicUnixMicros() - timestampMicros
    }
    return timestampMicros
  }

  liveCaptureMicros(): number | undefined {
    return this.lagMicros === undefined ? undefined : monotonicUnixMicros() - this.lagMicros
  }

  reset(): void {
    this.lagMicros = undefined
  }
}

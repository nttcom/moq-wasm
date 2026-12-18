import { monotonicUnixMicros } from '../internal/clock'
import { type LocHeader, readLocHeader } from '../internal/loc'

export class ArrivalLag {
  private lagMicros: number | undefined
  private newestCaptureMicros: number | undefined

  /// Returns the capture timestamp of the object and updates the lag for a
  /// live object only: cached joining FETCH frames and out-of-order objects do
  /// not update it, and the fastest observed lag is kept so the estimated live
  /// capture time never moves backwards as jitter varies.
  observe(locHeader: LocHeader | undefined, cached = false): number | undefined {
    const { timestampMicros, mediaTime } = readLocHeader(locHeader)
    if (
      !cached &&
      timestampMicros !== undefined &&
      !mediaTime &&
      (this.newestCaptureMicros === undefined || timestampMicros >= this.newestCaptureMicros)
    ) {
      this.newestCaptureMicros = timestampMicros
      const lagMicros = monotonicUnixMicros() - timestampMicros
      if (this.lagMicros === undefined || lagMicros < this.lagMicros) {
        this.lagMicros = lagMicros
      }
    }
    return timestampMicros
  }

  liveCaptureMicros(): number | undefined {
    return this.lagMicros === undefined ? undefined : monotonicUnixMicros() - this.lagMicros
  }

  reset(): void {
    this.lagMicros = undefined
    this.newestCaptureMicros = undefined
  }
}

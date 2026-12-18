import { monotonicUnixMicros } from '../internal/clock'
import { type LocHeader, readLocHeader } from '../internal/loc'

const STEP_DEVIATION_MICROS = 10_000_000
const STEP_CONFIRM_MICROS = 5_000_000

export type ArrivalObservation = {
  captureMicros: number | undefined
  /// False for a live timestamp that is an untrusted outlier or one of the
  /// first samples of a clock step, so callers do not place a group mark there.
  accepted: boolean
  /// True when the observation re-baselined the capture clock.
  resynced: boolean
}

type PendingShift = {
  direction: 1 | -1
  firstArrivalMicros: number
  samples: number
  minLagMicros: number
}

export class ArrivalLag {
  private lagMicros: number | undefined
  private pendingShift: PendingShift | undefined
  private latestLiveObjectCaptureMicros: number | undefined

  /// Returns the capture timestamp of the object and updates the lag for a
  /// live object only: cached joining FETCH frames and media-time objects do
  /// not update it. The fastest observed lag is kept so the estimated live
  /// capture time never moves backwards as jitter varies; a shift further than
  /// `STEP_DEVIATION_MICROS` from that minimum and sustained for
  /// `STEP_CONFIRM_MICROS` re-baselines it, so a clock step or a bad timestamp
  /// recovers instead of skewing the live edge.
  observe(locHeader: LocHeader | undefined, cached = false): ArrivalObservation {
    const { timestampMicros, mediaTime } = readLocHeader(locHeader)
    if (cached || timestampMicros === undefined || mediaTime) {
      return { captureMicros: timestampMicros, accepted: timestampMicros !== undefined, resynced: false }
    }
    const now = monotonicUnixMicros()
    const lagMicros = now - timestampMicros
    if (this.lagMicros === undefined) {
      this.lagMicros = lagMicros
      this.latestLiveObjectCaptureMicros = timestampMicros
      return { captureMicros: timestampMicros, accepted: true, resynced: false }
    }
    const deviation = lagMicros - this.lagMicros
    if (Math.abs(deviation) <= STEP_DEVIATION_MICROS) {
      this.pendingShift = undefined
      if (lagMicros < this.lagMicros) {
        this.lagMicros = lagMicros
      }
      this.latestLiveObjectCaptureMicros = Math.max(
        this.latestLiveObjectCaptureMicros ?? timestampMicros,
        timestampMicros
      )
      return { captureMicros: timestampMicros, accepted: true, resynced: false }
    }
    const direction = deviation > 0 ? 1 : -1
    const pending = this.pendingShift
    if (!pending || pending.direction !== direction) {
      this.pendingShift = { direction, firstArrivalMicros: now, samples: 1, minLagMicros: lagMicros }
    } else {
      pending.samples += 1
      pending.minLagMicros = Math.min(pending.minLagMicros, lagMicros)
      if (pending.samples >= 2 && now - pending.firstArrivalMicros >= STEP_CONFIRM_MICROS) {
        this.lagMicros = pending.minLagMicros
        this.pendingShift = undefined
        this.latestLiveObjectCaptureMicros = timestampMicros
        return { captureMicros: timestampMicros, accepted: true, resynced: true }
      }
    }
    return { captureMicros: timestampMicros, accepted: false, resynced: false }
  }

  liveCaptureMicros(): number | undefined {
    return this.lagMicros === undefined ? undefined : monotonicUnixMicros() - this.lagMicros
  }

  /// The capture timestamp of the newest accepted live object, so callers can
  /// tell a silent open newest group from one that is still receiving data.
  get latestLiveObjectMicros(): number | undefined {
    return this.latestLiveObjectCaptureMicros
  }

  reset(): void {
    this.lagMicros = undefined
    this.pendingShift = undefined
    this.latestLiveObjectCaptureMicros = undefined
  }
}

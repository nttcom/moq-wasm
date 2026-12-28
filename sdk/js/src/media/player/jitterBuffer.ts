import type { MediaKind } from './trackContext'

const WINDOW_MS = 10_000
const MICROS_PER_MILLI = 1_000

/// `arrivalQuantile` is the share of each kind's arrivals in the window that
/// the buffer is in time for: 1, the default, covers the slowest of them, and a lower one
/// leaves the rarest delays to the audio concealment for less latency.
/// While audio plays, a `maximumMs` below what the audio output needs is
/// raised to it. From a chunk's arrival the output needs its latency, the
/// 20 ms a chunk is scheduled ahead of that, and one more chunk. With less,
/// every chunk would miss its time.
export type BufferPolicy = { minimumMs: number; maximumMs: number; arrivalQuantile?: number }

type Arrival = { atMs: number; delayMs: number; kind: MediaKind; paces: boolean }

export class JitterBuffer {
  private readonly arrivals: Arrival[] = []
  private observingSinceMs: number | undefined

  constructor(public policy: BufferPolicy) {}

  get fixed(): boolean {
    return this.policy.minimumMs >= this.policy.maximumMs
  }

  /// `paces` false records the arrival for the delay stats without letting it
  /// shape the target spread.
  observe(kind: MediaKind, captureMicros: number, arrivedAtMs: number, paces = true): void {
    this.observingSinceMs ??= arrivedAtMs
    this.arrivals.push({ atMs: arrivedAtMs, delayMs: arrivedAtMs - captureMicros / MICROS_PER_MILLI, kind, paces })
    while (this.arrivals[0].atMs < arrivedAtMs - WINDOW_MS) {
      this.arrivals.shift()
    }
  }

  get settled(): boolean {
    const newest = this.arrivals.at(-1)
    if (newest === undefined || this.observingSinceMs === undefined) {
      return false
    }
    return this.fixed || newest.atMs - this.observingSinceMs >= WINDOW_MS
  }

  fastestDelayMs(kind?: MediaKind): number | undefined {
    let fastest: number | undefined
    for (const arrival of this.arrivals) {
      if (!arrival.paces || (kind !== undefined && arrival.kind !== kind)) {
        continue
      }
      if (fastest === undefined || arrival.delayMs < fastest) {
        fastest = arrival.delayMs
      }
    }
    return fastest
  }

  medianDelayMs(kind: MediaKind): number | undefined {
    const delaysMs = this.sortedDelaysMs(kind)
    return delaysMs.length === 0 ? undefined : delaysMs[Math.floor(delaysMs.length / 2)]
  }

  targetMs(outputLatencyMs: number, outputFloorMs: number, spreadMs = this.spreadMs() ?? 0): number {
    const maximumMs = Math.max(this.policy.maximumMs, outputFloorMs)
    return Math.max(this.policy.minimumMs, Math.min(maximumMs, spreadMs + outputLatencyMs))
  }

  spreadMs(): number | undefined {
    const fastest = this.fastestDelayMs()
    if (fastest === undefined) {
      return undefined
    }
    // A kind that arrives seldom, as the audio of a silence does, would be lost in the share of both.
    return Math.max(this.slowestDelayMs('audio'), this.slowestDelayMs('video')) - fastest
  }

  private slowestDelayMs(kind: MediaKind): number {
    const quantile = this.policy.arrivalQuantile ?? 1
    if (quantile === 1) {
      let slowest = Number.NEGATIVE_INFINITY
      for (const arrival of this.arrivals) {
        if (arrival.paces && arrival.kind === kind && arrival.delayMs > slowest) {
          slowest = arrival.delayMs
        }
      }
      return slowest
    }
    const delaysMs = this.sortedDelaysMs(kind, true)
    const index = Math.ceil(quantile * delaysMs.length) - 1
    return delaysMs[Math.max(0, index)] ?? Number.NEGATIVE_INFINITY
  }

  private sortedDelaysMs(kind: MediaKind, paced = false): Float64Array {
    const arrivals = this.arrivals.filter((arrival) => (!paced || arrival.paces) && arrival.kind === kind)
    return Float64Array.from(arrivals, (arrival) => arrival.delayMs).sort()
  }

  reset(): void {
    this.arrivals.length = 0
    this.observingSinceMs = undefined
  }
}

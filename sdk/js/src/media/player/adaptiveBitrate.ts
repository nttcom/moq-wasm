import type { MediaCatalogTrack } from '../catalog'
import type { DecodeLag } from '../internal/decoders/decoderMessages'

export type Rung = { name: string; bitrate: number; height?: number }

export type DeliverySample = {
  arrivedAtMs: number
  bytes: number
  lagMs: number | undefined
  decodeLag: DecodeLag
}

type Overload = 'congested' | 'decode'
type SwitchReason = 'height' | 'raise' | 'calm' | Overload

export type RenditionChoice = {
  name: string
  reason: SwitchReason
  recentLagMs: number | undefined
  baselineLagMs: number | undefined
  decodeLagMs: number | undefined
  throughputBps: number
}

const THROUGHPUT_WINDOW_MS = 2_000
const SETTLE_MS = 3_000
/// How far the least lag of the last `RECENT_LAG_WINDOW_MS` may exceed the
/// least lag since the rendition started before it counts as a queue building
/// up on the path: `'low'` 400 ms, `'high'` 2 s, or a number of milliseconds;
/// `Infinity` never steps down for lag. Taking the least lag of a window
/// ignores single large objects such as keyframes. A decoder backlog above the
/// same tolerance, its queue still growing, steps down too.
export type LatencyTolerance = 'low' | 'high' | number

const LATENCY_TOLERANCE_MS: Record<'low' | 'high', number> = { low: 400, high: 2_000 }

function latencyToleranceMs(tolerance: LatencyTolerance): number {
  if (typeof tolerance === 'number') {
    if (Number.isNaN(tolerance) || tolerance < 0) {
      throw new RangeError(`latencyTolerance must be 0 or more milliseconds: ${tolerance}`)
    }
    return tolerance
  }
  if (!Object.hasOwn(LATENCY_TOLERANCE_MS, tolerance)) {
    throw new RangeError(`latencyTolerance must be 'low', 'high' or milliseconds: ${String(tolerance)}`)
  }
  return LATENCY_TOLERANCE_MS[tolerance]
}
const RECENT_LAG_WINDOW_MS = 1_000
const THROUGHPUT_SAFETY = 0.8
const INITIAL_UP_HOLD_MS = 10_000
const MAX_UP_HOLD_MS = 120_000
const UP_HOLD_DECAY_MS = 60_000
const FAILED_UP_MS = 20_000
const RAISE_BLOCK_MS = 10_000

export function bitrateLadder(tracks: MediaCatalogTrack[], current: MediaCatalogTrack): Rung[] {
  if (current.altGroup === undefined) {
    return []
  }
  const set = tracks.filter((track) => track.altGroup === current.altGroup)
  const reference = set
    .filter((track) => track.bitrate !== undefined && pixels(track) !== undefined)
    .sort((a, b) => (pixels(b) ?? 0) - (pixels(a) ?? 0))[0]
  const rungs: Rung[] = []
  for (const track of set) {
    const bitrate = track.bitrate ?? estimateBitrate(track, reference)
    if (bitrate !== undefined) {
      rungs.push({ name: track.name, bitrate, height: track.height })
    }
  }
  return rungs.length > 1 ? rungs.sort((a, b) => a.bitrate - b.bitrate) : []
}

export function capLadderToHeight(ladder: Rung[], height: number | undefined): Rung[] {
  if (height === undefined) {
    return ladder
  }
  const fitting = ladder.findIndex((rung) => rung.height !== undefined && rung.height >= height)
  return fitting < 0 ? ladder : ladder.slice(0, fitting + 1)
}

export function renditionAboveHeight(ladder: Rung[], current: string, height: number | undefined): string | undefined {
  const capped = capLadderToHeight(ladder, height)
  if (!ladder.some((rung) => rung.name === current) || capped.some((rung) => rung.name === current)) {
    return undefined
  }
  return capped.at(-1)?.name
}

function pixels(track: MediaCatalogTrack): number | undefined {
  return track.width && track.height ? track.width * track.height : undefined
}

function estimateBitrate(track: MediaCatalogTrack, reference: MediaCatalogTrack | undefined): number | undefined {
  const trackPixels = pixels(track)
  const referencePixels = reference && pixels(reference)
  if (!reference?.bitrate || !trackPixels || !referencePixels) {
    return undefined
  }
  return (reference.bitrate * trackPixels) / referencePixels
}

export class AdaptiveBitrate {
  private samples: DeliverySample[] = []
  private settledAtMs = 0
  private baselineLagMs: number | undefined
  private calmSinceMs = 0
  private upHoldMs = INITIAL_UP_HOLD_MS
  private upHoldChangedAtMs = 0
  private lastUpAtMs: number | undefined
  private lastOverloadedAtMs: number | undefined
  private ceilingBitrate: number | undefined
  private raiseFromCurrent = false
  private excessLagMs = LATENCY_TOLERANCE_MS.low

  setLatencyTolerance(tolerance: LatencyTolerance): void {
    this.excessLagMs = latencyToleranceMs(tolerance)
  }

  restart(nowMs: number): void {
    this.samples = []
    this.settledAtMs = nowMs + SETTLE_MS
    this.baselineLagMs = undefined
    this.calmSinceMs = this.settledAtMs
  }

  forgetCeiling(): void {
    this.ceilingBitrate = undefined
    this.raiseFromCurrent = true
  }

  observe(sample: DeliverySample): void {
    if (sample.arrivedAtMs < this.settledAtMs) {
      return
    }
    this.samples.push(sample)
    const horizon = sample.arrivedAtMs - Math.max(THROUGHPUT_WINDOW_MS, RECENT_LAG_WINDOW_MS)
    while (this.samples.length > 0 && this.samples[0].arrivedAtMs < horizon) {
      this.samples.shift()
    }
    if (sample.lagMs !== undefined && (this.baselineLagMs === undefined || sample.lagMs < this.baselineLagMs)) {
      this.baselineLagMs = sample.lagMs
    }
  }

  decide(nowMs: number, ladder: Rung[], current: string): Pick<RenditionChoice, 'name' | 'reason'> | undefined {
    const index = ladder.findIndex((rung) => rung.name === current)
    if (index < 0 || nowMs < this.settledAtMs) {
      return undefined
    }
    const overload = this.congested(nowMs) ? 'congested' : this.decoderOverloaded(nowMs) ? 'decode' : undefined
    if (overload) {
      this.calmSinceMs = nowMs
      this.lastOverloadedAtMs = nowMs
      const name = this.stepDown(nowMs, ladder, index, overload)
      return name ? { name, reason: overload } : undefined
    }
    this.relaxUpHold(nowMs)
    if (index + 1 < ladder.length && nowMs - this.calmSinceMs >= this.upHoldMs) {
      this.lastUpAtMs = nowMs
      return { name: ladder[index + 1].name, reason: 'calm' }
    }
    return undefined
  }

  decideUnderHeight(
    nowMs: number,
    ladder: Rung[],
    current: string,
    height: number | undefined
  ): RenditionChoice | undefined {
    const capped = capLadderToHeight(ladder, height)
    const ceilingBitrate = capped.at(-1)?.bitrate
    const previousCeilingBitrate =
      this.ceilingBitrate ?? (this.raiseFromCurrent ? ladder.find((rung) => rung.name === current)?.bitrate : undefined)
    const raised =
      previousCeilingBitrate !== undefined && ceilingBitrate !== undefined && ceilingBitrate > previousCeilingBitrate
    this.ceilingBitrate = ceilingBitrate
    const choose = (name: string, reason: SwitchReason): RenditionChoice => ({
      name,
      reason,
      ...this.measure(nowMs)
    })
    const above = renditionAboveHeight(ladder, current, height)
    if (above) {
      return choose(above, 'height')
    }
    const raisedTo = raised ? this.raiseTo(nowMs, capped, current) : undefined
    if (raisedTo) {
      return choose(raisedTo, 'raise')
    }
    const decided = this.decide(nowMs, capped, current)
    return decided ? choose(decided.name, decided.reason) : undefined
  }

  private measure(nowMs: number): Omit<RenditionChoice, 'name' | 'reason'> {
    return {
      recentLagMs: this.recentLagMs(nowMs),
      baselineLagMs: this.baselineLagMs,
      decodeLagMs: this.recentDecodeLagMs(nowMs),
      throughputBps: this.throughputBps(nowMs)
    }
  }

  raiseTo(nowMs: number, ladder: Rung[], current: string): string | undefined {
    const index = ladder.findIndex((rung) => rung.name === current)
    const top = ladder.at(-1)
    const overloadedRecently = this.lastOverloadedAtMs !== undefined && nowMs - this.lastOverloadedAtMs < RAISE_BLOCK_MS
    if (!top || index < 0 || index === ladder.length - 1 || overloadedRecently) {
      return undefined
    }
    this.lastUpAtMs = nowMs
    return top.name
  }

  private relaxUpHold(nowMs: number): void {
    const calmFromMs = Math.max(this.lastOverloadedAtMs ?? 0, this.upHoldChangedAtMs)
    // Waiting out the hold too keeps a rung that failed from being retried every minute.
    if (this.upHoldMs > INITIAL_UP_HOLD_MS && nowMs - calmFromMs >= this.upHoldMs + UP_HOLD_DECAY_MS) {
      this.upHoldMs = Math.max(INITIAL_UP_HOLD_MS, this.upHoldMs / 2)
      this.upHoldChangedAtMs = nowMs
    }
  }

  private congested(nowMs: number): boolean {
    if (this.baselineLagMs === undefined) {
      return false
    }
    const recentLagMs = this.recentLagMs(nowMs)
    return recentLagMs !== undefined && recentLagMs - this.baselineLagMs > this.excessLagMs
  }

  /// A queue that is not growing is a burst draining, or a decoder that always
  /// holds a few frames. Comparing least sizes ignores one that only wavers.
  private decoderOverloaded(nowMs: number): boolean {
    const decodeLagMs = this.recentDecodeLagMs(nowMs)
    if (decodeLagMs === undefined || decodeLagMs <= this.excessLagMs) {
      return false
    }
    const queued = ({ decodeLag }: DeliverySample) => decodeLag.queued
    const before = this.samples.filter(({ arrivedAtMs }) => arrivedAtMs < nowMs - RECENT_LAG_WINDOW_MS).map(queued)
    return before.length > 0 && this.leastRecent(nowMs, queued)! > Math.min(...before)
  }

  private recentLagMs(nowMs: number): number | undefined {
    return this.leastRecent(nowMs, (sample) => sample.lagMs)
  }

  private recentDecodeLagMs(nowMs: number): number | undefined {
    return this.leastRecent(nowMs, (sample) => sample.decodeLag.lagMs)
  }

  private leastRecent(nowMs: number, value: (sample: DeliverySample) => number | undefined): number | undefined {
    const values = this.samples.flatMap((sample) =>
      sample.arrivedAtMs >= nowMs - RECENT_LAG_WINDOW_MS ? (value(sample) ?? []) : []
    )
    return values.length > 0 ? Math.min(...values) : undefined
  }

  private stepDown(nowMs: number, ladder: Rung[], index: number, overload: Overload): string | undefined {
    if (index === 0) {
      return undefined
    }
    // A decoder that fell behind failed on this rung however long ago the step up was.
    const failedUp = this.lastUpAtMs !== undefined && nowMs - this.lastUpAtMs < FAILED_UP_MS
    if (overload === 'decode' || failedUp) {
      this.upHoldMs = Math.min(this.upHoldMs * 2, MAX_UP_HOLD_MS)
      this.upHoldChangedAtMs = nowMs
    }
    this.lastUpAtMs = undefined
    if (overload === 'decode') {
      // The received throughput says nothing about what the device can decode.
      return ladder[index - 1].name
    }
    const fits = THROUGHPUT_SAFETY * this.throughputBps(nowMs)
    let target = 0
    for (let candidate = index - 1; candidate > 0; candidate -= 1) {
      if (ladder[candidate].bitrate <= fits) {
        target = candidate
        break
      }
    }
    return ladder[target].name
  }

  private throughputBps(nowMs: number): number {
    let bytes = 0
    for (const sample of this.samples) {
      if (sample.arrivedAtMs >= nowMs - THROUGHPUT_WINDOW_MS) {
        bytes += sample.bytes
      }
    }
    return (bytes * 8 * 1_000) / THROUGHPUT_WINDOW_MS
  }
}

import type { LocHeader } from '../internal/loc'
import { ArrivalLag } from './arrivalLag'
import { RELAY_CACHE_TTL_MICROS } from './streamConventions'

const ALIGNED_TOLERANCE_MICROS = 500_000

export type GroupRange = { start: bigint; end: bigint }

export class AudioGroups {
  private readonly starts = new Map<bigint, number>()
  private readonly ended = new Set<bigint>()
  private readonly arrivalLag = new ArrivalLag()
  newestGroupId: bigint | undefined

  record(groupId: bigint, locHeader: LocHeader | undefined, cached = false): void {
    this.noteNewest(groupId)
    const observation = this.arrivalLag.observe(locHeader, cached)
    if (!observation.accepted || observation.captureMicros === undefined) {
      return
    }
    const captureMicros = observation.captureMicros
    if (observation.resynced) {
      const liveEdgeMicros = this.arrivalLag.liveCaptureMicros()
      if (liveEdgeMicros !== undefined) {
        // Drop starts from an older capture clock that ran ahead of the recovered one.
        for (const [id, start] of this.starts) {
          if (start > liveEdgeMicros) {
            this.starts.delete(id)
          }
        }
      }
    }
    const start = this.starts.get(groupId)
    if (start === undefined || captureMicros < start) {
      this.starts.set(groupId, captureMicros)
    }
    this.forgetBefore(captureMicros - 2 * RELAY_CACHE_TTL_MICROS)
  }

  recordLiveGroup(groupId: bigint): void {
    if (this.newestGroupId !== undefined && groupId <= this.newestGroupId) {
      return
    }
    this.newestGroupId = groupId
    const captureMicros = this.arrivalLag.liveCaptureMicros()
    if (captureMicros !== undefined) {
      this.starts.set(groupId, captureMicros)
    }
  }

  get latestLiveObjectMicros(): number | undefined {
    return this.arrivalLag.latestLiveObjectMicros
  }

  endGroup(groupId: bigint): void {
    this.ended.add(groupId)
  }

  reset(): void {
    this.starts.clear()
    this.ended.clear()
    this.arrivalLag.reset()
    this.newestGroupId = undefined
  }

  sharesVideoIds(videoStartOf: (groupId: bigint) => number | undefined): boolean {
    for (const [groupId, audioStart] of this.starts) {
      const videoStart = videoStartOf(groupId)
      if (videoStart !== undefined && Math.abs(videoStart - audioStart) > ALIGNED_TOLERANCE_MICROS) {
        return false
      }
    }
    return true
  }

  closedUntil(untilMicros: number): boolean {
    const newest = this.newestGroupId
    if (newest !== undefined && this.ended.has(newest)) {
      return true
    }
    const newestStart = newest === undefined ? undefined : this.starts.get(newest)
    return newestStart !== undefined && newestStart >= untilMicros
  }

  covering(fromMicros: number, untilMicros: number): GroupRange | undefined {
    const newest = this.newestGroupId
    const closed = [...this.starts]
      .filter(([groupId]) => newest !== undefined && (groupId < newest || this.ended.has(newest)))
      .sort(([left], [right]) => Number(left - right))
    const first = closed.findLast(([, start]) => start <= fromMicros) ?? closed[0]
    const last = closed.findLast(([, start]) => start < untilMicros)
    if (!first || !last || last[0] < first[0]) {
      return undefined
    }
    return { start: first[0], end: last[0] }
  }

  private forgetBefore(captureMicros: number): void {
    for (const [groupId, start] of this.starts) {
      if (start < captureMicros) {
        this.starts.delete(groupId)
      }
    }
    for (const groupId of this.ended) {
      if (!this.starts.has(groupId)) {
        this.ended.delete(groupId)
      }
    }
  }

  private noteNewest(groupId: bigint): void {
    if (this.newestGroupId === undefined || groupId > this.newestGroupId) {
      this.newestGroupId = groupId
    }
  }
}

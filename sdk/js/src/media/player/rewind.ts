import { ArrivalLag } from './arrivalLag'
import { type AudioLevel, type LocHeader, readLocHeader } from '../internal/loc'

const MICROS_PER_SECOND = 1_000_000

export type GroupMark = {
  groupId: bigint
  captureMicros: number
}

export type GroupTimelineState = {
  oldest: GroupMark | undefined
  latest: GroupMark | undefined
  newestClosed: GroupMark | undefined
  liveEdgeMicros: number | undefined
}

type TimelineState = { marks: GroupMark[]; liveEdgeMicros: number | undefined }

export class GroupTimeline {
  private marks: GroupMark[] = []
  private listed: GroupMark[] = []
  private readonly forgotten = new Set<bigint>()
  private readonly ended = new Set<bigint>()
  private joinGroupId: bigint | undefined
  private liveEdgeFloorMicros: number | undefined
  private readonly arrivalLag = new ArrivalLag()
  live = true

  constructor(private readonly retentionMicros: number) {}

  record(groupId: bigint, locHeader: LocHeader | undefined, cached = false): void {
    const observation = this.arrivalLag.observe(locHeader, cached)
    if (observation.resynced) {
      this.rebaseLiveEdge()
    }
    if (observation.accepted && observation.captureMicros !== undefined) {
      this.recordCapture(groupId, observation.captureMicros)
    }
  }

  recordLiveGroup(groupId: bigint): void {
    const captureMicros = this.arrivalLag.liveCaptureMicros()
    if (captureMicros !== undefined) {
      this.recordCapture(groupId, captureMicros)
    }
  }

  private recordCapture(groupId: bigint, captureMicros: number): void {
    this.joinGroupId ??= groupId
    if (groupId === this.joinGroupId || this.marks.some((mark) => mark.groupId === groupId)) {
      return
    }

    this.marks.push({ groupId, captureMicros })
  }

  /// Marks the group the publisher ended with an End of Group status object.
  endGroup(groupId: bigint): void {
    this.ended.add(groupId)
  }

  replaceListed(marks: GroupMark[]): void {
    this.listed = marks
  }

  reset(): void {
    this.marks = []
    this.listed = []
    this.forgotten.clear()
    this.ended.clear()
    this.joinGroupId = undefined
    this.liveEdgeFloorMicros = undefined
    this.arrivalLag.reset()
  }

  get oldest(): GroupMark | undefined {
    return this.snapshot().oldest
  }

  get latest(): GroupMark | undefined {
    return this.snapshot().latest
  }

  get newestClosed(): GroupMark | undefined {
    return this.snapshot().newestClosed
  }

  /// The capture time the live edge has reached: the wall clock adjusted by
  /// the fastest observed capture-to-arrival lag, so it advances while a
  /// silent publisher sends no groups and does not move backwards as jitter
  /// varies; a sustained capture clock step re-baselines it. Falls back to the
  /// newest group before any lag has been observed.
  get liveEdgeMicros(): number | undefined {
    return this.current().liveEdgeMicros
  }

  get latestLiveObjectMicros(): number | undefined {
    return this.arrivalLag.latestLiveObjectMicros
  }

  /// The capture time at or past which a live seek goes live: the start of the
  /// newest open group, which cannot be fetched, or the live edge when no group
  /// is retained or the newest group ended and is reviewable.
  get liveSeekBoundaryMicros(): number | undefined {
    const { marks, liveEdgeMicros } = this.current()
    const latest = marks.at(-1)
    if (latest && !this.ended.has(latest.groupId)) {
      return latest.captureMicros
    }
    return liveEdgeMicros
  }

  snapshot(): GroupTimelineState {
    const { marks, liveEdgeMicros } = this.current()
    const latest = marks.at(-1)
    return {
      oldest: marks[0],
      latest,
      newestClosed: this.live && latest && !this.ended.has(latest.groupId) ? marks.at(-2) : latest,
      liveEdgeMicros
    }
  }

  forget(groupId: bigint): void {
    this.forgotten.add(groupId)
  }

  resolveSeekTarget(captureMicros: number): GroupMark | undefined {
    const marks = this.cached()
    const latest = marks.at(-1)
    const closed = this.live && latest && !this.ended.has(latest.groupId) ? marks.slice(0, -1) : marks
    if (closed.length === 0) {
      return undefined
    }
    const requestedMicros = Math.round(captureMicros)
    const target = closed.findLast((mark) => mark.captureMicros <= requestedMicros)
    if (target) {
      return target
    }
    // A live broadcast reports a seek before its oldest retained group as
    // unavailable; a broadcast that is not live plays from its first group.
    return this.live ? undefined : closed[0]
  }

  startOf(groupId: bigint): number | undefined {
    return this.cached().find((mark) => mark.groupId === groupId)?.captureMicros
  }

  startAfter(groupId: bigint): number | undefined {
    return this.cached().find((mark) => mark.groupId > groupId)?.captureMicros
  }

  secondsBehindLive(groupId: bigint): number {
    const { marks, liveEdgeMicros } = this.current()
    const startMicros = marks.find((mark) => mark.groupId === groupId)?.captureMicros
    if (liveEdgeMicros === undefined || startMicros === undefined) {
      return 0
    }
    return (liveEdgeMicros - startMicros) / MICROS_PER_SECOND
  }

  private cached(): GroupMark[] {
    return this.current().marks
  }

  private current(): TimelineState {
    const liveCaptureMicros = this.live ? this.arrivalLag.liveCaptureMicros() : undefined
    const baseLiveEdgeMicros = this.live ? maxDefined(this.liveEdgeFloorMicros, liveCaptureMicros) : undefined
    if (baseLiveEdgeMicros !== undefined) {
      this.evictBefore(baseLiveEdgeMicros - this.retentionMicros)
    }
    const newest = this.newestMark()
    const liveEdgeMicros = maxDefined(baseLiveEdgeMicros, newest?.captureMicros)
    if (this.live && liveEdgeMicros !== undefined) {
      this.liveEdgeFloorMicros = liveEdgeMicros
      this.evictBefore(liveEdgeMicros - this.retentionMicros)
    }
    return { marks: this.cachedMarks(), liveEdgeMicros }
  }

  /// A recovered capture clock may move backwards from old clock marks that
  /// would otherwise hold the live edge ahead of it, so lower the floor to the
  /// new clock and drop marks beyond it.
  private rebaseLiveEdge(): void {
    const liveEdgeMicros = this.arrivalLag.liveCaptureMicros()
    if (liveEdgeMicros === undefined) {
      return
    }
    this.liveEdgeFloorMicros = liveEdgeMicros
    this.marks = this.marks.filter((mark) => mark.captureMicros <= liveEdgeMicros)
    this.listed = this.listed.filter((mark) => mark.captureMicros <= liveEdgeMicros)
  }

  /// Both observed marks and listed groups age out at the same capture-time
  /// horizon behind the live edge, matching the relay cache lifetime.
  private evictBefore(horizonMicros: number): void {
    this.marks = this.marks.filter((mark) => mark.captureMicros >= horizonMicros)
    this.listed = this.listed.filter((mark) => mark.captureMicros >= horizonMicros)
    const retained = new Set([...this.marks, ...this.listed].map(({ groupId }) => groupId))
    for (const groupId of this.ended) {
      if (!retained.has(groupId)) {
        this.ended.delete(groupId)
      }
    }
  }

  private cachedMarks(): GroupMark[] {
    const observed = new Set(this.marks.map(({ groupId }) => groupId))
    return [...this.marks, ...this.listed.filter(({ groupId }) => !observed.has(groupId))]
      .filter(({ groupId }) => !this.forgotten.has(groupId))
      .sort((left, right) => left.captureMicros - right.captureMicros)
  }

  private newestMark(): GroupMark | undefined {
    let newest: GroupMark | undefined
    for (const mark of [...this.marks, ...this.listed]) {
      if (!this.forgotten.has(mark.groupId) && (newest === undefined || mark.captureMicros > newest.captureMicros)) {
        newest = mark
      }
    }
    return newest
  }
}

function maxDefined(left: number | undefined, right: number | undefined): number | undefined {
  if (left === undefined) {
    return right
  }
  return right === undefined ? left : Math.max(left, right)
}

export type ReviewFrame = {
  groupId: bigint
  objectId: bigint
  data: Uint8Array
  captureMicros?: number
  audioLevel?: AudioLevel
  deliveryId?: bigint
}

export function toReviewFrame(message: {
  groupId: bigint
  objectId: bigint
  objectPayload: Uint8Array
  locHeader?: LocHeader
}): ReviewFrame | undefined {
  const data = new Uint8Array(message.objectPayload)
  if (data.byteLength === 0) {
    return undefined
  }

  const { timestampMicros, audioLevel } = readLocHeader(message.locHeader)
  return {
    groupId: message.groupId,
    objectId: message.objectId,
    data,
    captureMicros: timestampMicros,
    ...(audioLevel && { audioLevel })
  }
}

export function sortReviewFrames(frames: ReviewFrame[]): ReviewFrame[] {
  return [...frames].sort((left, right) =>
    left.groupId === right.groupId ? Number(left.objectId - right.objectId) : Number(left.groupId - right.groupId)
  )
}

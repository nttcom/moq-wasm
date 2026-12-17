import { monotonicUnixMicros } from '../internal/clock'
import { ArrivalLag } from './arrivalLag'
import { type LocHeader, readLocHeader } from '../internal/loc'

const MICROS_PER_SECOND = 1_000_000

export type GroupMark = {
  groupId: bigint
  captureMicros: number
}

type ObservedMark = GroupMark & { observedAtMicros: number }

type TimelineState = { marks: GroupMark[]; liveEdgeMicros: number | undefined }

export class GroupTimeline {
  private marks: ObservedMark[] = []
  private listed: GroupMark[] = []
  private readonly forgotten = new Set<bigint>()
  private joinGroupId: bigint | undefined
  /// Earliest capture time the timeline has known, kept across eviction so a
  /// seek in the aged-out part stays distinct from one before the broadcast.
  private firstCaptureMicros: number | undefined
  private readonly arrivalLag = new ArrivalLag()
  live = true

  constructor(private readonly retentionMicros: number) {}

  record(groupId: bigint, locHeader: LocHeader | undefined): void {
    const captureMicros = this.arrivalLag.observe(locHeader)
    if (captureMicros !== undefined) {
      this.recordCapture(groupId, captureMicros)
    }
  }

  recordLiveGroup(groupId: bigint): void {
    const captureMicros = this.arrivalLag.liveCaptureMicros()
    if (captureMicros !== undefined) {
      this.recordCapture(groupId, captureMicros)
    }
  }

  private recordCapture(groupId: bigint, captureMicros: number): void {
    this.firstCaptureMicros = Math.min(this.firstCaptureMicros ?? captureMicros, captureMicros)
    this.joinGroupId ??= groupId
    if (groupId === this.joinGroupId || this.marks.some((mark) => mark.groupId === groupId)) {
      return
    }

    this.marks.push({ groupId, captureMicros, observedAtMicros: monotonicUnixMicros() })
  }

  replaceListed(marks: GroupMark[]): void {
    this.listed = marks
    for (const { captureMicros } of marks) {
      this.firstCaptureMicros = Math.min(this.firstCaptureMicros ?? captureMicros, captureMicros)
    }
  }

  reset(): void {
    this.marks = []
    this.listed = []
    this.forgotten.clear()
    this.joinGroupId = undefined
    this.firstCaptureMicros = undefined
    this.arrivalLag.reset()
  }

  get oldest(): GroupMark | undefined {
    return this.cached()[0]
  }

  get latest(): GroupMark | undefined {
    return this.cached().at(-1)
  }

  get newestClosed(): GroupMark | undefined {
    return this.cached().at(this.live ? -2 : -1)
  }

  /// The capture time the live edge has reached: the wall clock adjusted by
  /// the last observed capture-to-arrival lag, so it advances while a silent
  /// publisher sends no groups. Falls back to the newest group before any lag
  /// has been observed.
  get liveEdgeMicros(): number | undefined {
    return this.current().liveEdgeMicros
  }

  forget(groupId: bigint): void {
    this.forgotten.add(groupId)
  }

  resolveSeekTarget(captureMicros: number): GroupMark | undefined {
    const marks = this.cached()
    const latest = marks.at(-1)
    if (!latest) {
      return undefined
    }

    const closed = this.live ? marks.slice(0, -1) : marks
    if (closed.length === 0) {
      return undefined
    }
    const requestedMicros = Math.round(captureMicros)
    const target = closed.findLast((mark) => mark.captureMicros <= requestedMicros)
    if (target) {
      return target
    }
    // A live broadcast whose timeline has aged out reports a position inside
    // the aged-out part as unavailable instead of jumping to the oldest
    // remaining group. A position before every group the timeline has seen
    // still plays from the first group, as for VOD.
    if (this.live && this.firstCaptureMicros !== undefined && requestedMicros >= this.firstCaptureMicros) {
      return undefined
    }
    return closed[0]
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
    const now = monotonicUnixMicros()
    const newest = this.newestMark()
    const liveCaptureMicros = this.arrivalLag.liveCaptureMicros()
    const liveEdgeMicros =
      newest === undefined
        ? liveCaptureMicros
        : Math.max(newest.captureMicros, liveCaptureMicros ?? newest.captureMicros)
    const evictedBeforeMicros = now - this.retentionMicros
    this.marks = this.marks.filter((mark) => mark.observedAtMicros >= evictedBeforeMicros)
    const listed =
      this.live && liveEdgeMicros !== undefined
        ? this.listed.filter((mark) => mark.captureMicros >= liveEdgeMicros - this.retentionMicros)
        : this.listed
    const observed = new Set(this.marks.map(({ groupId }) => groupId))
    const marks = [...this.marks, ...listed.filter(({ groupId }) => !observed.has(groupId))]
      .filter(({ groupId }) => !this.forgotten.has(groupId))
      .sort((left, right) => left.captureMicros - right.captureMicros)
    return { marks, liveEdgeMicros }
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

export type ReviewFrame = {
  groupId: bigint
  objectId: bigint
  data: Uint8Array
  captureMicros?: number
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

  return {
    groupId: message.groupId,
    objectId: message.objectId,
    data,
    captureMicros: readLocHeader(message.locHeader).timestampMicros
  }
}

export function sortReviewFrames(frames: ReviewFrame[]): ReviewFrame[] {
  return [...frames].sort((left, right) =>
    left.groupId === right.groupId ? Number(left.objectId - right.objectId) : Number(left.groupId - right.groupId)
  )
}

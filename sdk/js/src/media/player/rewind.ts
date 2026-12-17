import { monotonicUnixMicros } from '../internal/clock'
import { ArrivalLag } from './arrivalLag'
import { type LocHeader, readLocHeader } from '../internal/loc'

const MICROS_PER_SECOND = 1_000_000

export type GroupMark = {
  groupId: bigint
  captureMicros: number
}

type ObservedMark = GroupMark & { observedAtMicros: number }

export class GroupTimeline {
  private marks: ObservedMark[] = []
  private listed: GroupMark[] = []
  private readonly forgotten = new Set<bigint>()
  private joinGroupId: bigint | undefined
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
    this.joinGroupId ??= groupId
    if (groupId === this.joinGroupId || this.marks.some((mark) => mark.groupId === groupId)) {
      return
    }

    this.marks.push({ groupId, captureMicros, observedAtMicros: monotonicUnixMicros() })
  }

  replaceListed(marks: GroupMark[]): void {
    this.listed = marks
  }

  reset(): void {
    this.marks = []
    this.listed = []
    this.forgotten.clear()
    this.joinGroupId = undefined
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

  forget(groupId: bigint): void {
    this.forgotten.add(groupId)
  }

  get span(): number {
    const oldest = this.oldest
    const latest = this.latest
    if (!oldest || !latest) {
      return 0
    }
    return (latest.captureMicros - oldest.captureMicros) / MICROS_PER_SECOND
  }

  resolveSeekTarget(captureMicros: number): GroupMark | undefined {
    const latest = this.latest
    if (!latest) {
      return undefined
    }

    const closed = this.cached().filter((mark) => !this.live || mark.groupId !== latest.groupId)
    return closed.findLast((mark) => mark.captureMicros <= captureMicros) ?? closed[0]
  }

  startOf(groupId: bigint): number | undefined {
    return this.cached().find((mark) => mark.groupId === groupId)?.captureMicros
  }

  startAfter(groupId: bigint): number | undefined {
    return this.cached().find((mark) => mark.groupId > groupId)?.captureMicros
  }

  secondsBehindLive(groupId: bigint): number {
    const latest = this.latest
    const startMicros = this.startOf(groupId)
    if (!latest || startMicros === undefined) {
      return 0
    }
    return (latest.captureMicros - startMicros) / MICROS_PER_SECOND
  }

  private cached(): GroupMark[] {
    const evictedBeforeMicros = monotonicUnixMicros() - this.retentionMicros
    this.marks = this.marks.filter((mark) => mark.observedAtMicros >= evictedBeforeMicros)
    const observed = new Set(this.marks.map(({ groupId }) => groupId))
    return [...this.marks, ...this.listed.filter(({ groupId }) => !observed.has(groupId))]
      .filter(({ groupId }) => !this.forgotten.has(groupId))
      .sort((left, right) => left.captureMicros - right.captureMicros)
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

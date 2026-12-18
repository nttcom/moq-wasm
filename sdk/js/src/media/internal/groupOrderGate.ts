import type { SubgroupObjectWithLoc } from './jitterBufferTypes'
import { readLocHeader } from './loc'

const HOLD_MS = 100
const MICROS_PER_MILLI = 1_000
export const OBJECT_STATUS_END_OF_GROUP = 3
const OBJECT_STATUS_END_OF_TRACK = 4

export type ReleaseTimeline = { captureMicros: number; releaseAtMs: number }

type HeldGroup = { heldAtMs: number; objects: SubgroupObjectWithLoc[] }

export class GroupOrderGate {
  private open: bigint | undefined
  private readonly held = new Map<bigint, HeldGroup>()
  private timer: ReturnType<typeof setTimeout> | undefined
  private timeline: ReleaseTimeline | undefined

  constructor(private readonly release: (groupId: bigint, object: SubgroupObjectWithLoc) => void) {}

  push(groupId: bigint, object: SubgroupObjectWithLoc): void {
    if (this.open !== undefined && groupId > this.open) {
      const group = this.held.get(groupId)
      if (group) {
        group.objects.push(object)
      } else {
        this.held.set(groupId, { heldAtMs: performance.now(), objects: [object] })
        this.armTimer()
      }
      return
    }
    this.open ??= groupId
    this.release(groupId, object)
    if (groupId === this.open && isTerminalStatus(object.objectStatus)) {
      this.advance()
    }
  }

  setTimeline(timeline: ReleaseTimeline | undefined): void {
    this.timeline = timeline
    if (this.held.size > 0) {
      this.armTimer()
    }
  }

  private advance(): void {
    clearTimeout(this.timer)
    this.timer = undefined
    const next = this.earliestHeldGroupId()
    if (next === undefined) {
      this.open = undefined
      return
    }
    this.open = next
    const { objects } = this.held.get(next)!
    this.held.delete(next)
    for (const object of objects) {
      this.release(next, object)
    }
    if (objects.some((object) => isTerminalStatus(object.objectStatus))) {
      this.advance()
    } else if (this.held.size > 0) {
      this.armTimer()
    }
  }

  private armTimer(): void {
    clearTimeout(this.timer)
    const next = this.earliestHeldGroupId()!
    const releaseAtMs = this.releaseAtMs(this.held.get(next)!)
    this.timer = setTimeout(
      () => {
        this.timer = undefined
        this.advance()
      },
      Math.max(0, releaseAtMs - performance.now())
    )
  }

  private releaseAtMs({ heldAtMs, objects }: HeldGroup): number {
    const captureMicros = readLocHeader(objects[0].locHeader).timestampMicros
    if (this.timeline === undefined || captureMicros === undefined) {
      return heldAtMs + HOLD_MS
    }
    return this.timeline.releaseAtMs + (captureMicros - this.timeline.captureMicros) / MICROS_PER_MILLI
  }

  private earliestHeldGroupId(): bigint | undefined {
    const [earliest] = [...this.held.keys()].sort((left, right) => Number(left - right))
    return earliest
  }
}

function isTerminalStatus(status: number | undefined): boolean {
  return status === OBJECT_STATUS_END_OF_GROUP || status === OBJECT_STATUS_END_OF_TRACK
}

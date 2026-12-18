import type { SubgroupObjectWithLoc } from './jitterBufferTypes'

/// How long an object waits for a missing predecessor. The network reorders
/// datagrams by a few milliseconds, and a lost one delays the next by no more.
/// A hold that tracked each object's playout time instead would count as
/// arrival jitter and grow the buffer it is measured against.
export const REORDER_HOLD_MS = 20

type Location = { groupId: bigint; objectId: bigint }

type Held = Location & { object: SubgroupObjectWithLoc; heldAtMs: number }

/// Releases the objects of a track sent in datagrams (draft-14 §10.3) in
/// location order. Datagrams carry no End of Group, so the first object of a
/// later group is released at once. An object whose predecessor in its group
/// has not arrived waits up to `REORDER_HOLD_MS` for it, and one at or before
/// a location already released is dropped.
export class ObjectOrderGate {
  private last: Location | undefined
  private readonly held: Held[] = []
  private timer: ReturnType<typeof setTimeout> | undefined

  constructor(private readonly release: (groupId: bigint, object: SubgroupObjectWithLoc) => void) {}

  push(groupId: bigint, object: SubgroupObjectWithLoc): void {
    const location = { groupId, objectId: object.objectId }
    if (
      (this.last !== undefined && compare(location, this.last) <= 0) ||
      this.held.some((held) => compare(held, location) === 0)
    ) {
      return
    }
    if (this.last === undefined || follows(location, this.last)) {
      this.emit(location, object)
      this.drain()
      return
    }
    const index = this.held.findIndex((held) => compare(held, location) > 0)
    this.held.splice(index < 0 ? this.held.length : index, 0, { ...location, object, heldAtMs: performance.now() })
    this.arm()
  }

  /// Releases what it holds, in order, and takes the next object as the
  /// first, as for another track.
  reset(): void {
    clearTimeout(this.timer)
    this.timer = undefined
    for (const held of this.held.splice(0)) {
      this.emit(held, held.object)
    }
    this.last = undefined
  }

  private emit(location: Location, object: SubgroupObjectWithLoc): void {
    this.last = location
    this.release(location.groupId, object)
  }

  private drain(): void {
    while (this.held.length > 0 && follows(this.held[0], this.last!)) {
      const next = this.held.shift()!
      this.emit(next, next.object)
    }
    this.arm()
  }

  /// Fires when the object held longest has waited `REORDER_HOLD_MS`, and
  /// releases the objects up to it in order.
  private arm(): void {
    clearTimeout(this.timer)
    this.timer = undefined
    if (this.held.length === 0) {
      return
    }
    const heldSinceMs = Math.min(...this.held.map((held) => held.heldAtMs))
    this.timer = setTimeout(
      () => {
        this.timer = undefined
        const next = this.held.shift()!
        this.emit(next, next.object)
        this.drain()
      },
      Math.max(0, heldSinceMs + REORDER_HOLD_MS - performance.now())
    )
  }
}

function compare(left: Location, right: Location): number {
  if (left.groupId !== right.groupId) {
    return left.groupId < right.groupId ? -1 : 1
  }
  return left.objectId === right.objectId ? 0 : left.objectId < right.objectId ? -1 : 1
}

function follows(location: Location, last: Location): boolean {
  return location.groupId === last.groupId
    ? location.objectId === last.objectId + 1n
    : location.groupId > last.groupId && location.objectId === 0n
}

import type { MoqLocation, ReceivedObject } from '../../core/session'

const MAX_U64 = 0xffff_ffff_ffff_ffffn

export function isAtOrBefore(object: ReceivedObject, location: MoqLocation | undefined): boolean {
  return (
    location !== undefined &&
    (object.groupId < location.groupId || (object.groupId === location.groupId && object.objectId <= location.objectId))
  )
}

/// Point after `largest`, with an object ID of `u64::MAX` wrapping to Object 0,
/// the whole group (draft-18 §10.12.1), as `Location::end_after`.
export function endAfter(largest: MoqLocation): bigint {
  return largest.objectId === MAX_U64 ? 0n : largest.objectId + 1n
}

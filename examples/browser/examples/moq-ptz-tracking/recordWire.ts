import { type BoxEdges, isBoxEdges } from '../../utils/boxOverlay'
import { isRecord } from '../../utils/json'

/// [index into the prompt's targets, edges]
export type TargetBox = [number, BoxEdges]

export type TrackerRecord = {
  boxes: TargetBox[] | 'not visible'
  panSeconds: number
  tiltSeconds: number
}

function isTargetBox(value: unknown): value is TargetBox {
  return (
    Array.isArray(value) && value.length === 2 && Number.isInteger(value[0]) && value[0] >= 0 && isBoxEdges(value[1])
  )
}

function isBoxes(value: unknown): value is TrackerRecord['boxes'] {
  return value === 'not visible' || (Array.isArray(value) && value.every(isTargetBox))
}

/// A record of a ptz-tracking bot's event timeline: the boxes found for each target and the pan
/// and tilt seconds the camera turns next.
export function parseTrackerRecord(body: unknown): TrackerRecord | undefined {
  if (!isRecord(body)) {
    return undefined
  }
  const { boxes, pan_seconds: panSeconds, tilt_seconds: tiltSeconds } = body
  return isBoxes(boxes) && typeof panSeconds === 'number' && typeof tiltSeconds === 'number'
    ? { boxes, panSeconds, tiltSeconds }
    : undefined
}

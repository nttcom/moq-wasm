import { type BoxEdges, isBoxEdges } from '../../utils/boxOverlay'

/// The choice picked (null when outside the choices), or every box found.
export type Answer = string | null | BoxEdges[]

function isAnswer(value: unknown): value is Answer {
  return typeof value === 'string' || value === null || (Array.isArray(value) && value.every(isBoxEdges))
}

/// One prompt group's answers, one per question.
export function parseCameraAnswers(value: unknown): Answer[] | undefined {
  return Array.isArray(value) && value.every(isAnswer) ? value : undefined
}

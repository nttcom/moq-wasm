import { parseEventTimelineObject } from 'moq-wasm/media'
import { isRecord } from './json'

export type SystemOneState = 'ready' | 'slow' | 'starting'

export type SystemOneStatus = { state: SystemOneState; since: number }

const STATES: readonly SystemOneState[] = ['ready', 'slow', 'starting']

function isSystemOneState(value: unknown): value is SystemOneState {
  return STATES.some((state) => state === value)
}

/// draft-ietf-moq-msf-02 §8.2: each event timeline object is a JSON array of
/// records, newest last. The bots name the prompt group a record answers.
export function latestRecordForPrompt(
  payload: Uint8Array,
  promptGroupId: bigint | undefined
): Record<string, unknown> | undefined {
  const data = parseEventTimelineObject(payload).at(-1)?.data
  if (!isRecord(data)) {
    return undefined
  }
  const groupId: unknown = Array.isArray(data.prompt) ? data.prompt[0] : undefined
  return typeof groupId === 'number' && Number.isInteger(groupId) && BigInt(groupId) === promptGroupId
    ? data
    : undefined
}

/// A status object on a bot's `status` track.
export function parseSystemOneStatus(payload: Uint8Array): SystemOneStatus | undefined {
  let body: unknown
  try {
    body = JSON.parse(new TextDecoder().decode(payload))
  } catch {
    return undefined
  }
  if (!isRecord(body)) {
    return undefined
  }
  const { system_one: state, since } = body
  return isSystemOneState(state) && typeof since === 'number' ? { state, since } : undefined
}

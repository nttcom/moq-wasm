import { parseEventTimelineObject } from 'moq-wasm/media'

/// `turn` names an answer of the bot: its records carry the answer so far, each replacing the last.
export type TranscriptTurn = { role: 'user' | 'assistant'; text: string; turn?: number }

/// The turns of one object of the bot's transcript: draft-ietf-moq-msf-02 §8.2 makes each object a
/// JSON array of records, each `{"T": milliseconds, "data": {"role", "text", "turn"?}}`.
export function transcriptTurns(payload: Uint8Array): TranscriptTurn[] {
  return parseEventTimelineObject(payload).flatMap(({ data }) => {
    const { role, text, turn } = (data ?? {}) as { role?: unknown; text?: unknown; turn?: unknown }
    if ((role !== 'user' && role !== 'assistant') || typeof text !== 'string' || text.length === 0) {
      return []
    }
    return [{ role, text, ...(Number.isInteger(turn) && { turn: turn as number }) }]
  })
}

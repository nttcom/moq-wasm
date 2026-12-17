import { parseEventTimelineObject } from 'moq-wasm/media'

/// `turn` names an answer of the bot, or a speech turn of the user: its records carry the text so
/// far, each replacing the last. A user fragment keeps `turn` and carries `interim` until the final
/// record of the turn, without `interim`, replaces it. A final user record with empty `text`
/// retracts the fragments of its `turn` when the speech turn stopped with no finalized text.
export type TranscriptTurn = { role: 'user' | 'assistant'; text: string; turn?: number; interim?: boolean }

/// One bubble of the page's transcript, after `applyTranscriptTurn` replaced, retracted or added
/// the turn a record names.
export type TranscriptItem = { role: 'user' | 'assistant'; text: string; turn?: number; interim: boolean }

/// The turns of one object of the bot's transcript: draft-ietf-moq-msf-02 §8.2 makes each object a
/// JSON array of records, each `{"T": milliseconds, "data": {"role", "text", "turn"?, "interim"?}}`.
export function transcriptTurns(payload: Uint8Array): TranscriptTurn[] {
  return parseEventTimelineObject(payload).flatMap(({ data }) => {
    const { role, text, turn, interim } = (data ?? {}) as {
      role?: unknown
      text?: unknown
      turn?: unknown
      interim?: unknown
    }
    if ((role !== 'user' && role !== 'assistant') || typeof text !== 'string') {
      return []
    }
    const id = Number.isInteger(turn) ? (turn as number) : undefined
    if (text.length === 0) {
      if (role !== 'user' || interim === true || id === undefined) {
        return []
      }
      return [{ role, text, turn: id }]
    }
    return [
      {
        role,
        text,
        ...(id !== undefined && { turn: id }),
        ...(interim === true && { interim: true })
      }
    ]
  })
}

export function isTranscriptRetraction(turn: TranscriptTurn): boolean {
  return turn.role === 'user' && turn.text.length === 0 && turn.turn !== undefined && turn.interim !== true
}

/// Applies a record to the shown transcript: a record with `turn` replaces the turn of the same
/// role and id, a retraction removes it, and anything else appends a turn. The input is not
/// modified.
export function applyTranscriptTurn(turns: readonly TranscriptItem[], turn: TranscriptTurn): TranscriptItem[] {
  if (isTranscriptRetraction(turn)) {
    return turns.filter((item) => item.role !== turn.role || item.turn !== turn.turn)
  }
  const item: TranscriptItem = {
    role: turn.role,
    text: turn.text,
    ...(turn.turn !== undefined && { turn: turn.turn }),
    interim: turn.interim === true
  }
  if (turn.turn === undefined) {
    return [...turns, item]
  }
  const index = turns.findIndex((existing) => existing.role === turn.role && existing.turn === turn.turn)
  if (index === -1) {
    return [...turns, item]
  }
  return turns.map((existing, at) => (at === index ? item : existing))
}

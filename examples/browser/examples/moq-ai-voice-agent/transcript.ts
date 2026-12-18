import { parseEventTimelineObject } from 'moq-wasm/media'

/// `turn` names an answer of the bot, or a speech turn of the user: its records carry the text so
/// far, each replacing the last. A user fragment keeps `turn` and carries `interim` until the final
/// record of the turn, without `interim`, replaces it. A final user record with empty `text`
/// retracts the fragments of its `turn` when the speech turn stopped with no finalized text.
export type TranscriptTurn = { role: 'user' | 'assistant'; text: string; turn?: number; interim?: boolean }

/// One bubble of the page's transcript, after `applyTranscriptTurn` replaced, retracted or added
/// the turn a record names.
export type TranscriptItem = { role: 'user' | 'assistant'; text: string; turn?: number; interim: boolean }

/// The shown transcript and the turns closed to late interim records: a finalized turn keeps its
/// final record, and a retracted turn does not come back.
export type TranscriptState = {
  readonly items: readonly TranscriptItem[]
  readonly finalized: ReadonlySet<string>
  readonly retracted: ReadonlySet<string>
}

export function emptyTranscriptState(): TranscriptState {
  return { items: [], finalized: new Set(), retracted: new Set() }
}

function turnKey(role: TranscriptTurn['role'], turn: number): string {
  return `${role}:${turn}`
}

/// Retracts the open interim turns, so a late fragment of one does not bring it back.
export function retractInterimTurns(state: TranscriptState): TranscriptState {
  const interims = state.items.filter((item) => item.interim)
  if (interims.length === 0) {
    return state
  }
  const keys = interims.flatMap((item) => (item.turn === undefined ? [] : [turnKey(item.role, item.turn)]))
  return {
    items: state.items.filter((item) => !item.interim),
    finalized: state.finalized,
    retracted: new Set([...state.retracted, ...keys])
  }
}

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
/// role and id, a retraction removes it, and anything else appends a turn. A late interim record
/// never reopens a finalized or retracted turn. The input is not modified.
export function applyTranscriptTurn(state: TranscriptState, turn: TranscriptTurn): TranscriptState {
  if (isTranscriptRetraction(turn) && turn.turn !== undefined) {
    const key = turnKey(turn.role, turn.turn)
    return {
      items: state.items.filter((item) => item.role !== turn.role || item.turn !== turn.turn),
      finalized: state.finalized,
      retracted: state.retracted.has(key) ? state.retracted : new Set([...state.retracted, key])
    }
  }
  const key = turn.turn === undefined ? undefined : turnKey(turn.role, turn.turn)
  if (key !== undefined && (state.retracted.has(key) || (turn.interim === true && state.finalized.has(key)))) {
    return state
  }
  const item: TranscriptItem = {
    role: turn.role,
    text: turn.text,
    ...(turn.turn !== undefined && { turn: turn.turn }),
    interim: turn.interim === true
  }
  const items =
    key === undefined
      ? [...state.items, item]
      : state.items.some((existing) => existing.role === turn.role && existing.turn === turn.turn)
        ? state.items.map((existing) => (existing.role === turn.role && existing.turn === turn.turn ? item : existing))
        : [...state.items, item]
  const finalized =
    key !== undefined && turn.interim !== true && !state.finalized.has(key)
      ? new Set([...state.finalized, key])
      : state.finalized
  return { items, finalized, retracted: state.retracted }
}

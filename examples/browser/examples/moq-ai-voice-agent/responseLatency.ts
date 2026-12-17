const MS_PER_SECOND = 1000

export type LatencyTurn = { role: 'user' | 'assistant'; turn?: number; interim?: boolean }

/// Measures the time from the user's finalized transcript record to the first record of the
/// bot's answer, as the page observes them. Records of an answer share its `turn`, so later
/// sentences of the same answer and late sentences of the answer before a barge-in are not
/// taken for a new answer.
export class ResponseLatency {
  private pendingAtMs: number | undefined
  private lastAssistantTurn: number | undefined

  /// Returns the elapsed milliseconds when `turn` is the first record of a new answer to a
  /// pending user final; otherwise `undefined`.
  observe(turn: LatencyTurn, nowMs: number): number | undefined {
    if (turn.role === 'user') {
      if (turn.interim !== true) {
        this.pendingAtMs = nowMs
      }
      return undefined
    }
    if (turn.turn !== undefined) {
      if (turn.turn === this.lastAssistantTurn) {
        return undefined
      }
      this.lastAssistantTurn = turn.turn
    }
    if (this.pendingAtMs === undefined) {
      return undefined
    }
    const elapsed = Math.max(0, nowMs - this.pendingAtMs)
    this.pendingAtMs = undefined
    return elapsed
  }

  reset(): void {
    this.pendingAtMs = undefined
    this.lastAssistantTurn = undefined
  }
}

export function formatLatency(elapsedMs: number): string {
  const ms = Math.max(0, elapsedMs)
  return ms < MS_PER_SECOND ? `${Math.round(ms)} ms` : `${(ms / MS_PER_SECOND).toFixed(2)} s`
}

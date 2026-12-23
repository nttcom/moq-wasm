const WINDOW_MS = 10_000

/// The waits between the arrivals of one track within the last `WINDOW_MS`.
export class ArrivalGaps {
  private readonly gaps: { fromMs: number; gapMs: number }[] = []
  private newest: { atMs: number; silent: boolean } | undefined

  /// After a `silent` object the source sends nothing for a while, so the wait
  /// that follows it is no gap.
  add(atMs: number, silent = false): void {
    if (this.newest && !this.newest.silent) {
      this.gaps.push({ fromMs: this.newest.atMs, gapMs: atMs - this.newest.atMs })
    }
    this.newest = { atMs, silent }
    while (this.gaps.length > 0 && this.gaps[0].fromMs < atMs - WINDOW_MS) {
      this.gaps.shift()
    }
  }

  longestMs(): number | undefined {
    return this.gaps.length === 0 ? undefined : Math.max(...this.gaps.map(({ gapMs }) => gapMs))
  }

  reset(): void {
    this.gaps.length = 0
    this.newest = undefined
  }
}

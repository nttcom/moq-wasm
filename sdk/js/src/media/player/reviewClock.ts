import { PlayoutClock } from './playoutClock'

const MICROS_PER_MILLI = 1_000
const REVIEW_LEAD_MS = 150

export interface ClockFollower {
  followPause(paused: boolean, pausedForMs: number): void
  followStart(shiftedMs: number): void
}

export class ReviewClock {
  private readonly clock = new PlayoutClock()
  private readonly followers = new Set<ClockFollower>()
  private readonly holders = new Set<ClockFollower>()
  private driftSource: ClockFollower | undefined
  private context: AudioContext | undefined
  private pageContext: AudioContext | undefined
  private anchorMicros: number | undefined
  /// The holders of the anchor let it start with followers left to play it, so
  /// nobody holds it again.
  private started = false
  private pausedAtMs: number | undefined

  /// `performance.now()`, frozen at the moment of the pause while paused.
  get nowMs(): number {
    return this.pausedAtMs ?? performance.now()
  }

  get paused(): boolean {
    return this.pausedAtMs !== undefined
  }

  get held(): boolean {
    return this.holders.size > 0
  }

  anchor(captureMicros: number, paused: boolean): void {
    this.clock.anchor(captureMicros, performance.now() + REVIEW_LEAD_MS)
    this.anchorMicros = captureMicros
    this.started = false
    this.driftSource = undefined
    this.holders.clear()
    this.pausedAtMs = paused ? performance.now() : undefined
  }

  usePageContext(context: AudioContext | undefined): void {
    if (context && context !== this.pageContext) {
      this.close()
    }
    this.pageContext = context
  }

  close(): void {
    void this.context?.close()
    this.context = undefined
  }

  reset(): void {
    this.clock.reset()
    this.anchorMicros = undefined
    this.started = false
    this.driftSource = undefined
    this.holders.clear()
    this.pausedAtMs = undefined
  }

  dueAt(captureMicros: number): number {
    return this.clock.dueAt(captureMicros) ?? performance.now()
  }

  positionMicros(): number | undefined {
    const offsetMs = this.clock.offsetMs
    if (offsetMs === undefined || this.anchorMicros === undefined) {
      return undefined
    }
    if (this.held) {
      return this.anchorMicros
    }
    return Math.max(this.anchorMicros, (this.nowMs - offsetMs) * MICROS_PER_MILLI)
  }

  setPaused(paused: boolean): void {
    if (paused === this.paused) {
      return
    }
    if (paused) {
      this.pausedAtMs = performance.now()
      for (const follower of this.followers) {
        follower.followPause(true, 0)
      }
      return
    }
    const pausedForMs = performance.now() - (this.pausedAtMs ?? 0)
    this.pausedAtMs = undefined
    this.clock.shift(pausedForMs)
    for (const follower of this.followers) {
      follower.followPause(false, pausedForMs)
    }
  }

  hold(follower: ClockFollower): boolean {
    if (this.paused || this.anchorMicros === undefined) {
      return false
    }
    if (this.holders.size === 0 && (this.started || this.pastAnchor())) {
      return false
    }
    this.holders.add(follower)
    return true
  }

  release(follower: ClockFollower): void {
    if (!this.holders.delete(follower) || this.holders.size > 0 || this.anchorMicros === undefined) {
      return
    }
    // The only holder that stops following leaves nobody playing.
    this.started = this.followers.size > 0
    const shiftedMs = Math.max(0, this.nowMs + REVIEW_LEAD_MS - this.dueAt(this.anchorMicros))
    this.clock.shift(shiftedMs)
    for (const each of this.followers) {
      each.followStart(shiftedMs)
    }
  }

  follow(follower: ClockFollower): void {
    this.followers.add(follower)
  }

  unfollow(follower: ClockFollower): void {
    this.followers.delete(follower)
    this.release(follower)
    if (this.driftSource === follower) {
      this.driftSource = undefined
    }
  }

  drift(follower: ClockFollower, driftMs: number): void {
    this.driftSource ??= follower
    if (this.driftSource === follower) {
      this.clock.shift(driftMs)
    }
  }

  /// Late audio moves the clock only for its drift source. While there is none,
  /// it does so for a lone follower, or before the anchor falls due: later, it
  /// would move the clock under what the others have already scheduled.
  movedBy(follower: ClockFollower): boolean {
    if (this.driftSource !== undefined) {
      return this.driftSource === follower
    }
    return this.followers.size <= 1 || !this.pastAnchor()
  }

  private pastAnchor(): boolean {
    return this.anchorMicros !== undefined && this.nowMs >= this.dueAt(this.anchorMicros)
  }

  audioContext(sampleRate: number): AudioContext {
    if (this.pageContext) {
      return this.pageContext
    }
    if (this.context && this.context.sampleRate !== sampleRate && this.followers.size <= 1) {
      void this.context.close()
      this.context = undefined
    }
    if (!this.context) {
      this.context = new AudioContext({ sampleRate })
      if (this.context.state === 'suspended') {
        void this.context.resume()
      }
    }
    return this.context
  }
}

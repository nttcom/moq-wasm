import { PlayoutClock } from './playoutClock'

const MICROS_PER_MILLI = 1_000
/// The first frame of a review is due this long after the clock is anchored,
/// so it has been fetched and decoded by then.
const REVIEW_LEAD_MS = 150

/// A review playing on the clock: it holds its frames and its sound while the
/// clock is paused and moves them by the pause when it resumes.
export interface ClockFollower {
  followPause(paused: boolean, pausedForMs: number): void
}

/// The clock a review is presented on. It maps capture timestamps onto local
/// time from the position it is anchored at, and gives the AudioContext the
/// review's sound plays through: the page's when it is given one, its own
/// otherwise. Pausing freezes the position; resuming moves every time the
/// clock gives, and the frames and sound its followers hold, by the pause. The
/// context runs on throughout, so the page's can go on playing other sound.
/// Every review on it starts again after `anchor`.
///
/// A player owns one; a `PlaybackGroup` shares one between its players, so
/// they present the same capture time at the same moment. The sound's drift
/// moves the clock so the pictures keep step with the sound, but only the
/// drift of the first follower to report it since the anchor, until that
/// follower stops following. Every review plays through the one context, on
/// the same audio device, so the others' sound keeps step with it too.
export class ReviewClock {
  private readonly clock = new PlayoutClock()
  private readonly followers = new Set<ClockFollower>()
  private driftSource: ClockFollower | undefined
  private context: AudioContext | undefined
  private pageContext: AudioContext | undefined
  private anchorMicros: number | undefined
  private pausedAtMs: number | undefined

  get paused(): boolean {
    return this.pausedAtMs !== undefined
  }

  anchor(captureMicros: number, paused: boolean): void {
    this.clock.anchor(captureMicros, performance.now() + REVIEW_LEAD_MS)
    this.anchorMicros = captureMicros
    this.driftSource = undefined
    this.pausedAtMs = paused ? performance.now() : undefined
  }

  /// The page's context, which the page resumes and the clock never suspends
  /// or closes; undefined goes back to one of the clock's own. A review
  /// playing moves to it with its next chunk.
  usePageContext(context: AudioContext | undefined): void {
    if (context && context !== this.pageContext) {
      this.close()
    }
    this.pageContext = context
  }

  /// Releases the clock's own audio context; a later review creates another.
  close(): void {
    void this.context?.close()
    this.context = undefined
  }

  reset(): void {
    this.clock.reset()
    this.anchorMicros = undefined
    this.driftSource = undefined
    this.pausedAtMs = undefined
  }

  /// When the sample captured at `captureMicros` is due; now while the clock
  /// is not anchored.
  dueAt(captureMicros: number): number {
    return this.clock.dueAt(captureMicros) ?? performance.now()
  }

  /// The capture time presented now, never before the anchor and frozen while
  /// paused; undefined while the clock is not anchored.
  positionMicros(): number | undefined {
    const offsetMs = this.clock.offsetMs
    if (offsetMs === undefined || this.anchorMicros === undefined) {
      return undefined
    }
    const atMs = this.pausedAtMs ?? performance.now()
    return Math.max(this.anchorMicros, (atMs - offsetMs) * MICROS_PER_MILLI)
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

  follow(follower: ClockFollower): void {
    this.followers.add(follower)
  }

  unfollow(follower: ClockFollower): void {
    this.followers.delete(follower)
    if (this.driftSource === follower) {
      this.driftSource = undefined
    }
  }

  /// `driftMs` is how far the sound of `follower` has run from the clock.
  drift(follower: ClockFollower, driftMs: number): void {
    this.driftSource ??= follower
    if (this.driftSource === follower) {
      this.clock.shift(driftMs)
    }
  }

  /// Whether the drift `follower` reports would move the clock.
  movedBy(follower: ClockFollower): boolean {
    return this.driftSource === undefined || this.driftSource === follower
  }

  /// The page's context when the clock is given one, which resamples every
  /// stream. Its own is created on first use, after the page's gesture, so the
  /// autoplay policy lets it run. It runs at the stream's sample rate and is
  /// replaced when that rate changes, so no chunk is resampled on its own.
  /// While another review plays on it, it is kept instead, and a stream at
  /// another rate is resampled to the context's.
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

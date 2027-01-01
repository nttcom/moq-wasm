import type { AudioLevel } from '../internal/loc'
import { RELAY_CACHE_TTL_MICROS } from './streamConventions'

/// Longer than one audio object (20 ms for Opus). A level is not held past
/// this, so a position in a gap or after the last object reports none.
export const AUDIO_LEVEL_HOLD_MICROS = 100_000

type LevelEntry = {
  captureMicros: number
  audioLevel: AudioLevel | undefined
}

/// The LOC Audio Level (draft-ietf-moq-loc-04 §2.3.3.2) of the audio objects a
/// playout path has received, by capture time.
export class PlayingAudioLevel {
  private readonly entries: LevelEntry[] = []

  constructor(private readonly retentionMicros = RELAY_CACHE_TTL_MICROS) {}

  /// `undefined` records an object that carries no level, so an earlier
  /// object's level does not carry into its span.
  record(captureMicros: number, audioLevel: AudioLevel | undefined): void {
    const index = this.upperBound(captureMicros) - 1
    if (index >= 0 && this.entries[index]!.captureMicros === captureMicros) {
      this.entries[index] = { captureMicros, audioLevel }
    } else {
      this.entries.splice(index + 1, 0, { captureMicros, audioLevel })
    }
    const horizon = this.entries.at(-1)!.captureMicros - this.retentionMicros
    let drop = 0
    while (drop < this.entries.length && this.entries[drop]!.captureMicros < horizon) {
      drop += 1
    }
    if (drop > 0) {
      this.entries.splice(0, drop)
    }
  }

  levelAt(positionMicros: number | undefined): AudioLevel | undefined {
    if (positionMicros === undefined || !Number.isFinite(positionMicros)) {
      return undefined
    }
    const index = this.upperBound(positionMicros) - 1
    if (index < 0) {
      return undefined
    }
    const entry = this.entries[index]!
    if (positionMicros - entry.captureMicros > AUDIO_LEVEL_HOLD_MICROS) {
      return undefined
    }
    return entry.audioLevel
  }

  clear(): void {
    this.entries.length = 0
  }

  private upperBound(captureMicros: number): number {
    let low = 0
    let high = this.entries.length
    while (low < high) {
      const middle = (low + high) >>> 1
      if (this.entries[middle]!.captureMicros <= captureMicros) {
        low = middle + 1
      } else {
        high = middle
      }
    }
    return low
  }
}

import type { AudioLevel } from '../internal/loc'
import { RELAY_CACHE_TTL_MICROS } from './streamConventions'

/// Audio objects are single encoded frames, a few tens of milliseconds long
/// (20 ms for Opus). A recorded level describes the sound from its object's
/// capture time for at most this long, so a position past the last recorded
/// object (the stream stopped or has a gap) reports no level instead of holding
/// the last one.
export const AUDIO_LEVEL_HOLD_MICROS = 100_000

type LevelEntry = {
  captureMicros: number
  audioLevel: AudioLevel | undefined
}

/// The LOC Audio Level (draft-ietf-moq-loc-04 §2.3.3.2) of the audio objects a
/// playout path has received, by capture time. `levelAt` finds the object at a
/// capture position; the history keeps one relay cache retention window behind
/// its newest object.
export class PlayingAudioLevel {
  private readonly entries: LevelEntry[] = []

  constructor(private readonly retentionMicros = RELAY_CACHE_TTL_MICROS) {}

  /// Records the level of the audio object captured at `captureMicros`.
  /// `undefined` records an object that carries no level, so an earlier
  /// object's level does not carry into its span. A later record with the same
  /// capture time replaces it.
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

  /// The level of the audio object at `positionMicros`, or `undefined` before
  /// the first recorded object, when that object carries no level, or more than
  /// `AUDIO_LEVEL_HOLD_MICROS` past its capture time.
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

  /// The first index whose capture time is greater than `captureMicros`.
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

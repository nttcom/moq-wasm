const MICROS_PER_SECOND = 1_000_000
/// Input timestamps jitter by less than this; a larger step forward is lost audio.
const GAP_THRESHOLD_MICROS = 20_000
/// Chrome stamps the first few microphone inputs on the page's clock and then
/// restarts near zero. A step back this large is such a restart, not jitter.
const CLOCK_RESTART_MICROS = 100_000

/// Where Chrome's audio encoder places an input on its output timeline. An
/// output is stamped with the timestamp of the first input since `configure`
/// plus the duration of the samples encoded since, ignoring the timestamps of
/// later inputs. A gap in the input timestamps leaves every later output that
/// far from its input's timestamp; keyed by this position, a capture time
/// still finds its output. `gapMicros` is the capture time lost since the last
/// reset, so a restamped output after a gap keeps its true time.
export class EncoderSamplePosition {
  private nextMicros: number | undefined
  private gapMicros = 0
  private inputClockOffsetMicros = 0

  reset(): void {
    this.nextMicros = undefined
    this.gapMicros = 0
    this.inputClockOffsetMicros = 0
  }

  take(input: Pick<AudioData, 'timestamp' | 'numberOfFrames' | 'sampleRate'>): {
    positionMicros: number
    gapMicros: number
  } {
    const position = this.nextMicros ?? input.timestamp
    this.nextMicros = position + (input.numberOfFrames * MICROS_PER_SECOND) / input.sampleRate
    const gapMicros = input.timestamp - position - this.inputClockOffsetMicros
    const newGapMicros = gapMicros - this.gapMicros
    if (newGapMicros > GAP_THRESHOLD_MICROS) {
      this.gapMicros = gapMicros
    } else if (newGapMicros < -CLOCK_RESTART_MICROS) {
      this.inputClockOffsetMicros += newGapMicros
    }
    return { positionMicros: Math.round(position), gapMicros: Math.round(this.gapMicros) }
  }
}

import { LOWEST_ANALYZED_RATE, OpusActivity } from './opusActivity'

const MICROS_PER_SECOND = 1_000_000
const FRAMES_PER_SECOND = 50
/// Chrome stamps an output a microsecond or two off the input it was encoded
/// from; an overlap this small is that, not shared audio.
const OVERLAP_TOLERANCE_MICROS = 1_000

type Span = { startMicros: number; endMicros: number; active: boolean }

/// Which stretches of an encoder's input carry sound, to look up for each of
/// its outputs. The input is scored in frames of 20 ms from the encoder's
/// first sample, as the encoder cuts it.
export class InputActivity {
  private detector: { sampleRate: number; activity: OpusActivity } | undefined
  private frame: { startMicros: number; channels: Float32Array<ArrayBuffer>[]; filled: number } | undefined
  private readonly spans: Span[] = []

  /// The encoder was configured anew, and cuts its frames from the next input on.
  reset(): void {
    this.detector = undefined
    this.frame = undefined
    this.spans.length = 0
  }

  /// `positionMicros` is where the encoder places the input on its timeline.
  push(audio: AudioData, positionMicros: number): void {
    const { sampleRate, numberOfFrames, numberOfChannels } = audio
    if (sampleRate < LOWEST_ANALYZED_RATE || sampleRate % FRAMES_PER_SECOND !== 0) {
      return
    }
    if (this.detector?.sampleRate !== sampleRate) {
      this.detector = { sampleRate, activity: new OpusActivity(sampleRate) }
      this.frame = undefined
    }
    const planes = Array.from({ length: numberOfChannels }, (_, planeIndex) => {
      const plane = new Float32Array(numberOfFrames)
      audio.copyTo(plane, { planeIndex, format: 'f32-planar' })
      return plane
    })
    const frameSamples = sampleRate / FRAMES_PER_SECOND
    for (let read = 0; read < numberOfFrames;) {
      this.frame ??= {
        startMicros: positionMicros + (read * MICROS_PER_SECOND) / sampleRate,
        channels: planes.map(() => new Float32Array(frameSamples)),
        filled: 0
      }
      const { startMicros, channels, filled } = this.frame
      const taken = Math.min(frameSamples - filled, numberOfFrames - read)
      channels.forEach((channel, index) => channel.set(planes[index].subarray(read, read + taken), filled))
      this.frame.filled += taken
      read += taken
      if (this.frame.filled === frameSamples) {
        const active = this.detector.activity.isActive(channels)
        this.spans.push({ startMicros, endMicros: startMicros + MICROS_PER_SECOND / FRAMES_PER_SECOND, active })
        this.frame = undefined
      }
    }
  }

  /// Whether any input of the output at `startMicros` carries sound; an output
  /// with no scored input counts as sound. Forgets the input before it.
  takeActive(startMicros: number, durationMicros: number): boolean {
    while (this.spans.length > 0 && this.spans[0].endMicros <= startMicros + OVERLAP_TOLERANCE_MICROS) {
      this.spans.shift()
    }
    const covered = this.spans.filter(
      (span) => span.startMicros < startMicros + durationMicros - OVERLAP_TOLERANCE_MICROS
    )
    return covered.length === 0 || covered.some(({ active }) => active)
  }
}

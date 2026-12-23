import { monotonicUnixMicros } from '../clock'

const MAX_PENDING_FRAMES = 1024
/// Chrome's Opus encoder stamps outputs from a rounded sample count, so an
/// output can sit a microsecond or two off the input it was encoded from.
/// Half the 10 ms spacing of the capture inputs keeps a match unambiguous.
const MATCH_TOLERANCE_MICROS = 5_000

interface RecordedCapture {
  captureMicros: number
  gapMicros: number
}

export class CaptureTimestamps {
  private readonly captureByTimestamp = new Map<number, RecordedCapture>()
  private firstTimestamp: number | undefined
  private lastGapMicros = 0

  constructor(private readonly now: () => number = monotonicUnixMicros) {}

  reset(): void {
    this.captureByTimestamp.clear()
    this.firstTimestamp = undefined
    this.lastGapMicros = 0
  }

  recordCapture(inputTimestamp: number, gapMicros = 0): void {
    this.captureByTimestamp.set(inputTimestamp, { captureMicros: this.now(), gapMicros })
    if (this.captureByTimestamp.size > MAX_PENDING_FRAMES) {
      this.captureByTimestamp.delete(this.captureByTimestamp.keys().next().value!)
    }
  }

  restamp(chunk: EncodedAudioChunk | EncodedVideoChunk): {
    init: EncodedVideoChunkInit & { data: ArrayBuffer }
    captureTimestampMicros: number | undefined
  } {
    this.firstTimestamp ??= chunk.timestamp
    const data = new ArrayBuffer(chunk.byteLength)
    chunk.copyTo(data)
    const { captureMicros, gapMicros } = this.takeCapture(chunk.timestamp)
    return {
      init: {
        type: chunk.type,
        timestamp: chunk.timestamp - this.firstTimestamp + gapMicros,
        duration: chunk.duration ?? undefined,
        data
      },
      captureTimestampMicros: captureMicros
    }
  }

  private takeCapture(timestamp: number): {
    captureMicros: number | undefined
    gapMicros: number
  } {
    let matched: number | undefined
    let matchedDistance = MATCH_TOLERANCE_MICROS
    for (const inputTimestamp of this.captureByTimestamp.keys()) {
      const distance = Math.abs(inputTimestamp - timestamp)
      if (distance <= matchedDistance) {
        matched = inputTimestamp
        matchedDistance = distance
      }
    }
    if (matched === undefined) {
      return { captureMicros: undefined, gapMicros: this.lastGapMicros }
    }
    const capture = this.captureByTimestamp.get(matched)!
    this.captureByTimestamp.delete(matched)
    this.lastGapMicros = capture.gapMicros
    return { captureMicros: capture.captureMicros, gapMicros: capture.gapMicros }
  }
}

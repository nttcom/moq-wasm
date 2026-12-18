import { type DredFrame, DredJitterBuffer } from '../dredJitterBuffer'
import { DRED_DURATION_MS, type DredDecoder, OPUS_SAMPLE_RATE } from '../opusDred'
import { workerLog } from '../../../core/log'

const TARGET = 'moq-wasm::media::dred_playout'
const MICROS_PER_SECOND = 1_000_000

/// How a frame with no packet of its own was made: rebuilt from the DRED of
/// a later packet, or concealed.
export type DredRecovery = 'dred' | 'concealed'

/// Plays an Opus track whose packets carry DRED: holds the packets in a
/// `DredJitterBuffer` and decodes each frame with libopus when it is due,
/// from its packet, from the DRED of a later one, or by concealment.
export class DredPlayout {
  private readonly buffer = new DredJitterBuffer(DRED_DURATION_MS)
  private timer: ReturnType<typeof setTimeout> | undefined
  /// The packet whose DRED the decoder read last, and how far back it reaches.
  private parsed: { packet: Uint8Array; reach: number } | undefined

  constructor(
    private readonly decoder: DredDecoder,
    private readonly output: (audioData: AudioData, recovery: DredRecovery | undefined) => void
  ) {}

  push(packet: Uint8Array, captureMicros: number): void {
    let samples: number
    try {
      samples = this.decoder.packetSamples(packet)
    } catch (error) {
      workerLog('warn', TARGET, 'dropped an object that is not an Opus packet', { error })
      return
    }
    this.buffer.push({ captureMicros, durationMicros: toMicros(samples), packet }, performance.now())
    this.pump()
  }

  close(): void {
    clearTimeout(this.timer)
    this.decoder.close()
  }

  private pump(): void {
    clearTimeout(this.timer)
    for (const frame of this.buffer.take(performance.now())) {
      this.play(frame)
    }
    const dueMs = this.buffer.nextDueMs()
    this.timer = dueMs === undefined ? undefined : setTimeout(() => this.pump(), dueMs - performance.now())
  }

  private play(frame: DredFrame): void {
    const frameSize = toSamples(frame.durationMicros)
    let recovery: DredRecovery | undefined
    let pcm: Float32Array<ArrayBuffer>
    try {
      if (frame.kind === 'packet') {
        pcm = this.decoder.decode(frame.packet)
      } else if (frame.kind === 'recover' && this.reach(frame.from) >= toSamples(frame.offsetMicros)) {
        pcm = this.decoder.recover(toSamples(frame.offsetMicros), frameSize)
        recovery = 'dred'
      } else {
        pcm = this.decoder.conceal(frameSize)
        recovery = 'concealed'
      }
    } catch (error) {
      workerLog('warn', TARGET, 'Opus decode failed, so the frame is concealed', { error })
      pcm = this.decoder.conceal(frameSize)
      recovery = 'concealed'
    }
    const channels = this.decoder.channels
    const audioData = new AudioData({
      format: 'f32',
      sampleRate: OPUS_SAMPLE_RATE,
      numberOfFrames: pcm.length / channels,
      numberOfChannels: channels,
      timestamp: frame.captureMicros,
      data: pcm
    })
    this.output(audioData, recovery)
  }

  private reach(packet: Uint8Array): number {
    if (this.parsed?.packet !== packet) {
      this.parsed = { packet, reach: this.decoder.parse(packet) }
    }
    return this.parsed.reach
  }
}

const toMicros = (samples: number) => (samples * MICROS_PER_SECOND) / OPUS_SAMPLE_RATE
const toSamples = (micros: number) => Math.round((micros * OPUS_SAMPLE_RATE) / MICROS_PER_SECOND)

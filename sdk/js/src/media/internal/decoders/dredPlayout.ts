import { type DredFrame, DredGapFiller } from '../dredGapFiller'
import { DRED_DURATION_MS, type DredDecoder, OPUS_SAMPLE_RATE } from '../opusDred'
import { workerLog } from '../../../core/log'

const TARGET = 'moq-wasm::media::dred_playout'
const MICROS_PER_SECOND = 1_000_000

/// How a frame with no packet of its own was made: rebuilt from the in-band
/// FEC (LBRR) of a later packet, from its DRED, or concealed.
export type DredRecovery = 'lbrr' | 'dred' | 'concealed'

/// Plays an Opus track whose packets carry DRED and LBRR: decodes each frame
/// with libopus as its packet arrives, from its packet, from the LBRR of the
/// packet that follows an immediately lost frame, from the DRED of the packet
/// that follows a lost one, or by concealment.
export class DredPlayout {
  private readonly gapFiller = new DredGapFiller(DRED_DURATION_MS)
  /// The packet whose DRED and LBRR the decoder read last.
  private parsed: { packet: Uint8Array; reach: number; hasLbrr: boolean } | undefined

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
    for (const frame of this.gapFiller.push({ captureMicros, durationMicros: toMicros(samples), packet })) {
      this.play(frame)
    }
  }

  close(): void {
    this.decoder.close()
  }

  private play(frame: DredFrame): void {
    const frameSize = toSamples(frame.durationMicros)
    let recovery: DredRecovery | undefined
    let pcm: Float32Array<ArrayBuffer>
    try {
      if (frame.kind === 'packet') {
        pcm = this.decoder.decode(frame.packet)
      } else {
        const packet = this.inspect(frame.from)
        const adjacent = Math.abs(frame.offsetMicros - frame.durationMicros) <= frame.durationMicros / 2
        if (adjacent && packet.hasLbrr) {
          pcm = this.decoder.decodeFec(frame.from, frameSize)
          recovery = 'lbrr'
        } else if (packet.reach >= toSamples(frame.offsetMicros)) {
          pcm = this.decoder.recover(toSamples(frame.offsetMicros), frameSize)
          recovery = 'dred'
        } else {
          pcm = this.decoder.conceal(frameSize)
          recovery = 'concealed'
        }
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

  private inspect(packet: Uint8Array): { reach: number; hasLbrr: boolean } {
    if (this.parsed?.packet !== packet) {
      this.parsed = { packet, reach: this.decoder.parse(packet), hasLbrr: this.decoder.hasLbrr(packet) }
    }
    return this.parsed
  }
}

const toMicros = (samples: number) => (samples * MICROS_PER_SECOND) / OPUS_SAMPLE_RATE
const toSamples = (micros: number) => Math.round((micros * OPUS_SAMPLE_RATE) / MICROS_PER_SECOND)

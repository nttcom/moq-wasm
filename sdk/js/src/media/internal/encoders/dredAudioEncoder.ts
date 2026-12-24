import { audioLevelOfSamples, louderAudioLevel } from '../audioLevel'
import { monotonicUnixMicros } from '../clock'
import type { AudioLevel } from '../loc'
import { DRED_DURATION_MS, DredEncoder, OPUS_SAMPLE_RATE, loadDredEncoderModule } from '../opusDred'
import { MonoFrames } from './monoFrames'
import type { PcmBatch } from './pcmCapture'
import type { AudioInput } from './publishStats'
import { workerLog } from '../../../core/log'
import type { AudioEncoderOutput, AudioPortInput } from './encoderMessages'

const TARGET = 'moq-wasm::media::dred_audio_encoder'

const FRAME_SAMPLES = 960
const FRAME_MICROS = 20_000
/// Mono at 64 kbps, as the WebCodecs stream encoder uses, with in-band FEC
/// and a 20% expected loss: libopus sizes DRED from the loss and the FEC,
/// and at 20% the DRED still reaches 95 ms with LBRR.
const ENCODER_OPTIONS = { bitrate: 64_000, dredDurationMs: DRED_DURATION_MS, packetLossPercent: 20 }
const DECODER_CONFIG: AudioDecoderConfig = { codec: 'opus', sampleRate: OPUS_SAMPLE_RATE, numberOfChannels: 1 }

type DredEncoderModule = Awaited<ReturnType<typeof loadDredEncoderModule>>

/// Encodes the 48 kHz PCM `capturePcm` sends on `audioPort` with libopus,
/// adding DRED, and posts the same messages as `audioEncoder.ts`. Batches that
/// arrive while the module loads are dropped, so the first frame starts and is
/// stamped with a live batch.
export async function encodeDredAudioPort(
  audioPort: MessagePort,
  load: () => Promise<DredEncoderModule> = loadDredEncoderModule,
  now: () => number = monotonicUnixMicros
): Promise<void> {
  let encoder: DredEncoder | undefined
  const frames = new MonoFrames(FRAME_SAMPLES, OPUS_SAMPLE_RATE)
  let configured = false
  let frameCaptureMicros: number | undefined
  let frameLevel: AudioLevel | undefined
  const fail = (message: string, fields: Record<string, unknown>): void => {
    workerLog('error', TARGET, message, fields)
    self.postMessage({ type: 'configError' } satisfies AudioEncoderOutput)
    audioPort.onmessage = null
    audioPort.close()
    encoder?.close()
  }
  audioPort.onmessage = ({ data: batch }: MessageEvent<PcmBatch>) => {
    if (encoder === undefined) {
      return
    }
    if (batch.sampleRate !== OPUS_SAMPLE_RATE) {
      fail('capture is not at 48 kHz', { sampleRate: batch.sampleRate })
      return
    }
    const channels = Array.from({ length: batch.numberOfChannels }, (_, channel) =>
      batch.data.subarray(channel * batch.numberOfFrames, (channel + 1) * batch.numberOfFrames)
    )
    const level = audioLevelOfSamples(channels[0])
    const input: AudioInput = {
      sampleRate: batch.sampleRate,
      numberOfChannels: batch.numberOfChannels,
      level: level.level
    }
    self.postMessage({ type: 'input', input } satisfies AudioEncoderOutput)
    const arrivedMicros = now()
    if (frames.atFrameStart) {
      frameCaptureMicros = arrivedMicros
    }
    frameLevel = louderAudioLevel(frameLevel, level)
    for (const frame of frames.push(channels, batch.timestampMicros)) {
      const chunk = new EncodedAudioChunk({
        type: 'key',
        timestamp: frame.timestampMicros,
        duration: FRAME_MICROS,
        data: encoder.encode(frame.pcm)
      })
      self.postMessage({
        type: 'chunk',
        chunk,
        metadata: configured ? undefined : { decoderConfig: DECODER_CONFIG },
        captureTimestampMicros: frameCaptureMicros,
        audioLevel: frameLevel
      } satisfies AudioEncoderOutput)
      configured = true
      frameCaptureMicros = frames.atFrameStart ? undefined : arrivedMicros
      frameLevel = frames.atFrameStart ? undefined : level
    }
  }
  try {
    encoder = new DredEncoder(await load(), 1, ENCODER_OPTIONS)
  } catch (error) {
    fail('libopus failed to load', { error })
    return
  }
  workerLog('info', TARGET, 'encoder initialized', { config: ENCODER_OPTIONS })
}

self.onmessage = ({ data }: MessageEvent<AudioPortInput>) => {
  void encodeDredAudioPort(data.audioPort)
}

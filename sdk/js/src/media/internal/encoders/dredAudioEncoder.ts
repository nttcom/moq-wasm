import { audioLevelOfSamples, louderAudioLevel } from '../audioLevel'
import { monotonicUnixMicros } from '../clock'
import type { AudioLevel } from '../loc'
import { DRED_DURATION_MS, DredEncoder, OPUS_SAMPLE_RATE, loadDredEncoderModule } from '../opusDred'
import { MonoFrames } from './monoFrames'
import type { PcmBatch } from './pcmCapture'
import type { AudioInput } from './publishStats'
import { workerLog } from '../../../core/log'

const TARGET = 'moq-wasm::media::dred_audio_encoder'

const FRAME_SAMPLES = 960
const FRAME_MICROS = 20_000
/// Mono at 32 kbps with DRED in place of in-band FEC, which would need
/// about 48 kbps next to it.
const ENCODER_OPTIONS = { bitrate: 32_000, dredDurationMs: DRED_DURATION_MS, packetLossPercent: 10 }
const DECODER_CONFIG: AudioDecoderConfig = { codec: 'opus', sampleRate: OPUS_SAMPLE_RATE, numberOfChannels: 1 }

/// Encodes the 48 kHz PCM `capturePcm` sends with libopus, adding DRED, and
/// posts the same messages as `audioEncoder.ts`.
self.onmessage = async ({ data }: MessageEvent<{ audioPort: MessagePort }>) => {
  let encoder: DredEncoder
  try {
    encoder = new DredEncoder(await loadDredEncoderModule(), 1, ENCODER_OPTIONS)
  } catch (error) {
    workerLog('error', TARGET, 'libopus failed to load', { error })
    self.postMessage({ type: 'configError' })
    return
  }
  workerLog('info', TARGET, 'encoder initialized', { config: ENCODER_OPTIONS })
  const frames = new MonoFrames(FRAME_SAMPLES, OPUS_SAMPLE_RATE)
  let configured = false
  let frameCaptureMicros: number | undefined
  let frameLevel: AudioLevel | undefined
  data.audioPort.onmessage = ({ data: batch }: MessageEvent<PcmBatch>) => {
    if (batch.sampleRate !== OPUS_SAMPLE_RATE) {
      workerLog('error', TARGET, 'capture is not at 48 kHz', { sampleRate: batch.sampleRate })
      self.postMessage({ type: 'configError' })
      data.audioPort.onmessage = null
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
    self.postMessage({ type: 'input', input })
    const arrivedMicros = monotonicUnixMicros()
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
      })
      configured = true
      frameCaptureMicros = frames.atFrameStart ? undefined : arrivedMicros
      frameLevel = frames.atFrameStart ? undefined : level
    }
  }
}

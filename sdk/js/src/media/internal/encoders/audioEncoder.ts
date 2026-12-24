import { SILENT_AUDIO_LEVEL, louderAudioLevel, measureAudioLevel } from '../audioLevel'
import type { AudioLevel } from '../loc'
import { CaptureTimestamps } from './captureTimestamps'
import { encoderConfigForInput } from './audioInputFormat'
import { pcmFrames } from './pcmCapture'
import { EncoderSamplePosition } from './encoderSamplePosition'
import { InputActivity } from './inputActivity'
import { SilenceGate } from './silenceGate'
import { opusSilenceLike } from '../opusSilence'
import { workerLog } from '../../../core/log'
import type { AudioInput } from './publishStats'
import type { AudioEncoderInput, AudioEncoderOutput } from './encoderMessages'

const TARGET = 'moq-wasm::media::audio_encoder'
const OPUS_FRAME_MICROS = 20_000

type EncodedFrame = {
  init: EncodedAudioChunkInit & { data: ArrayBuffer }
  metadata: EncodedAudioChunkMetadata | undefined
  captureTimestampMicros: number | undefined
  audioLevel: AudioLevel | undefined
}

let audioEncoder: AudioEncoder | undefined
let encoderConfig: AudioEncoderConfig = {
  codec: 'opus',
  sampleRate: 48000,
  numberOfChannels: 1,
  bitrate: 64_000
}
const captureTimestamps = new CaptureTimestamps()
const samplePosition = new EncoderSamplePosition()
let pendingAudioLevel: AudioLevel | undefined
/// Set for a source with `skipSilence`.
let silenceSkipping: { activity: InputActivity; gate: SilenceGate<EncodedFrame> } | undefined

function takeAudioChunk(chunk: EncodedAudioChunk, metadata: EncodedAudioChunkMetadata | undefined) {
  const { init, captureTimestampMicros } = captureTimestamps.restamp(chunk)
  const frame = { init, metadata, captureTimestampMicros, audioLevel: pendingAudioLevel }
  pendingAudioLevel = undefined
  if (!silenceSkipping) {
    sendAudioFrame(frame)
    return
  }
  const durationMicros = chunk.duration ?? OPUS_FRAME_MICROS
  const carriesSound = silenceSkipping.activity.takeActive(chunk.timestamp, durationMicros)
  // The decoder configuration comes with one output only, which must be sent.
  const active = carriesSound || metadata?.decoderConfig !== undefined
  for (const { kind, frame: gated } of silenceSkipping.gate.push(frame, durationMicros, active)) {
    sendAudioFrame(kind === 'audio' ? gated : silentFrame(gated))
  }
}

function silentFrame(frame: EncodedFrame): EncodedFrame {
  const data = opusSilenceLike(new Uint8Array(frame.init.data)).buffer
  return { ...frame, init: { ...frame.init, data }, audioLevel: SILENT_AUDIO_LEVEL }
}

function sendAudioFrame({ init, ...frame }: EncodedFrame) {
  self.postMessage({ type: 'chunk', chunk: new EncodedAudioChunk(init), ...frame } satisfies AudioEncoderOutput)
}

async function initializeAudioEncoder() {
  const init: AudioEncoderInit = {
    output: takeAudioChunk,
    error: (e) => {
      workerLog('error', TARGET, 'encoder error', { error: e })
      self.postMessage({ type: 'encoderError' } satisfies AudioEncoderOutput)
    }
  }

  const encoder = new AudioEncoder(init)
  const support = await AudioEncoder.isConfigSupported(encoderConfig).catch(() => undefined)
  if (!support?.supported) {
    self.postMessage({ type: 'configError' } satisfies AudioEncoderOutput)
    return undefined
  }
  configure(encoder)
  workerLog('info', TARGET, 'encoder initialized', { config: encoderConfig })
  return encoder
}

async function startAudioEncode(audioReadableStream: ReadableStream<AudioData>) {
  captureTimestamps.reset()
  const audioReader = audioReadableStream.getReader()
  while (true) {
    const audioResult = await audioReader.read()
    if (audioResult.done) break
    const audio = audioResult.value
    const encoder = await encoderFor(audio)
    if (!encoder) {
      audio.close()
      return
    }
    const { positionMicros, gapMicros } = samplePosition.take(audio)
    captureTimestamps.recordCapture(positionMicros, gapMicros)
    silenceSkipping?.activity.push(audio, positionMicros)
    const audioLevel = measureAudioLevel(audio)
    pendingAudioLevel = louderAudioLevel(pendingAudioLevel, audioLevel)
    const input: AudioInput = {
      sampleRate: audio.sampleRate,
      numberOfChannels: audio.numberOfChannels,
      level: audioLevel.level
    }
    self.postMessage({ type: 'input', input } satisfies AudioEncoderOutput)
    encoder.encode(audio)
    audio.close()
  }
}

function configure(encoder: AudioEncoder): void {
  encoder.configure(encoderConfig)
  samplePosition.reset()
  silenceSkipping?.activity.reset()
}

async function encoderFor(audio: AudioData): Promise<AudioEncoder | undefined> {
  const inputConfig = encoderConfigForInput(encoderConfig, audio)
  if (inputConfig !== encoderConfig) {
    workerLog('info', TARGET, 'input format changed', {
      sampleRate: audio.sampleRate,
      numberOfChannels: audio.numberOfChannels
    })
    encoderConfig = inputConfig
    if (audioEncoder?.state === 'configured') {
      configure(audioEncoder)
    }
  }
  if (!audioEncoder || audioEncoder.state === 'closed') {
    if (audioEncoder) {
      workerLog('info', TARGET, 'encoder closed, re-initializing')
    }
    audioEncoder = await initializeAudioEncoder()
  }
  return audioEncoder
}

self.onmessage = async (event: MessageEvent<AudioEncoderInput>) => {
  const data = event.data
  if (data.skipSilence) {
    silenceSkipping = { activity: new InputActivity(), gate: new SilenceGate() }
  }
  // A page without MediaStreamTrackProcessor (Safari) sends the port of `capturePcm` instead.
  await startAudioEncode('audioStream' in data ? data.audioStream : pcmFrames(data.audioPort))
}

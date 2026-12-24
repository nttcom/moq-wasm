import { alawToAudioData, isPcmAlawCodec } from '../alaw'
import { GroupOrderGate } from '../groupOrderGate'
import { ObjectOrderGate } from '../objectOrderGate'
import type { AudioCatalogMessage, SubgroupObjectWithLoc, SubgroupWorkerMessage } from '../jitterBufferTypes'
import { readLocHeader } from '../loc'
import { isOpusSilence } from '../opusSilence'
import { DredDecoder, loadDredDecoderModule } from '../opusDred'
import { DredPlayout, type DredRecovery } from './dredPlayout'
import { workerLog } from '../../../core/log'

const TARGET = 'moq-wasm::media::audio_decoder'

type AudioConfig = {
  codec: string
  sampleRate: number
  channels: number
  descriptionBase64?: string
}

const RELEASE_MARGIN_MS = 50

const audioConfig: AudioConfig = { codec: 'opus', sampleRate: 48000, channels: 1 }
let audioDecoder: AudioDecoder | undefined
/// The decoder stamps its outputs from the sample count it has produced, not
/// from the chunk timestamps, so a hole in the source would shift every later
/// output; each output is labelled with the capture timestamp of the chunk it
/// was decoded from instead.
const pendingOutputs: { captureTimestampMicros: number | undefined; silent: boolean }[] = []
let decoderSignature: string | null = null
let directDecodeQueue: Promise<void> = Promise.resolve()
const groupOrder = new GroupOrderGate((_groupId, object) => enqueueDirectDecode(object))
const objectOrder = new ObjectOrderGate((_groupId, object) => enqueueDirectDecode(object))
let datagram = false
/// The libopus playout of a track marked as DRED, once its decoder loads;
/// until then, or when it fails to load, the track decodes with WebCodecs.
let dred: { channels: number; playout?: DredPlayout } | undefined

/// `silent` marks the output of a packet the publisher sent to say that it is
/// silent from there on, not to be played.
function postAudioData(
  audioData: AudioData,
  captureTimestampMicros: number | undefined,
  silent = false,
  recovery?: DredRecovery
): void {
  self.postMessage({ type: 'audioData', audioData, captureTimestampMicros, silent, recovery }, [audioData])
}

async function createAudioDecoder(config: AudioDecoderConfig, signature: string) {
  const init: AudioDecoderInit = {
    output: (audioData) => {
      const pending = pendingOutputs.shift()
      postAudioData(audioData, pending?.captureTimestampMicros, pending?.silent)
    },
    error: (e: any) => {
      workerLog('warn', TARGET, 'decoder error', { error: e })
    }
  }
  const decoder = new AudioDecoder(init)
  decoder.configure(config)
  decoderSignature = signature
  pendingOutputs.length = 0
  return decoder
}

type AudioWorkerMessage =
  SubgroupWorkerMessage | AudioCatalogMessage | { type: 'timeline'; captureMicros?: number; handOverAtUnixMs?: number }

self.onmessage = (event: MessageEvent<AudioWorkerMessage>) => {
  const data = event.data
  switch (data.type) {
    case 'catalog':
      audioConfig.codec = data.codec || audioConfig.codec
      audioConfig.sampleRate = data.sampleRate ?? audioConfig.sampleRate
      audioConfig.channels = data.channels ?? audioConfig.channels
      audioConfig.descriptionBase64 = data.descriptionBase64 || audioConfig.descriptionBase64
      datagram = data.datagram === true
      objectOrder.reset()
      configureDred(data.dred === true ? audioConfig.channels : undefined)
      return
    case 'timeline':
      groupOrder.setTimeline(
        data.captureMicros !== undefined && data.handOverAtUnixMs !== undefined
          ? {
              captureMicros: data.captureMicros,
              releaseAtMs: performance.now() + (data.handOverAtUnixMs - RELEASE_MARGIN_MS - Date.now())
            }
          : undefined
      )
      return
    case 'object':
      if (dred?.playout) {
        pushDred(dred.playout, data.subgroupStreamObject)
      } else if (datagram) {
        objectOrder.push(data.groupId, data.subgroupStreamObject)
      } else {
        groupOrder.push(data.groupId, data.subgroupStreamObject)
      }
  }
}

/// Resets the DRED playout on every catalog message: the track may start its
/// clock again, and a decoder load that failed is retried.
function configureDred(channels: number | undefined): void {
  dred?.playout?.close()
  dred = channels === undefined ? undefined : { channels }
  if (dred) {
    void startDred(dred)
  }
}

async function startDred(loading: NonNullable<typeof dred>): Promise<void> {
  try {
    const opus = await loadDredDecoderModule()
    if (dred === loading) {
      loading.playout = new DredPlayout(new DredDecoder(opus, loading.channels), (audioData, recovery) =>
        postAudioData(audioData, audioData.timestamp, false, recovery)
      )
    }
  } catch (error) {
    workerLog('warn', TARGET, 'DRED decoder failed to load, so the track decodes without DRED', { error })
  }
}

function pushDred(playout: DredPlayout, object: SubgroupObjectWithLoc): void {
  const captureMicros = readLocHeader(object.locHeader).timestampMicros
  if (object.objectPayloadLength && captureMicros !== undefined) {
    playout.push(object.objectPayload, captureMicros)
  }
}

function enqueueDirectDecode(object: SubgroupObjectWithLoc): void {
  if (!object.objectPayloadLength) {
    return
  }
  directDecodeQueue = directDecodeQueue
    .then(() => decode(object.objectPayload, readLocHeader(object.locHeader).timestampMicros))
    .catch((error) => {
      workerLog('error', TARGET, 'decode failed', { error })
    })
}

async function decode(payload: Uint8Array, captureTimestampMicros: number | undefined) {
  const timestamp = captureTimestampMicros ?? 0
  if (isPcmAlawCodec(audioConfig.codec)) {
    try {
      const audioData = alawToAudioData(payload, audioConfig.sampleRate, audioConfig.channels, timestamp)
      if (audioData) {
        postAudioData(audioData, captureTimestampMicros)
      }
      if (audioDecoder && audioDecoder.state !== 'closed') {
        audioDecoder.close()
      }
      audioDecoder = undefined
    } catch (error) {
      workerLog('error', TARGET, 'PCM A-law decode failed', { error })
    }
    return
  }

  const desiredSignature = buildSignature(audioConfig)
  if (!audioDecoder || audioDecoder.state === 'closed' || decoderSignature !== desiredSignature) {
    try {
      if (audioDecoder && audioDecoder.state !== 'closed') {
        audioDecoder.close()
      }
      audioDecoder = await createAudioDecoder(buildDecoderConfig(audioConfig), desiredSignature)
    } catch (e) {
      workerLog('error', TARGET, 'decoder configure failed', { error: e })
      return
    }
  }

  audioDecoder.decode(new EncodedAudioChunk({ type: 'key', timestamp, data: payload }))
  pendingOutputs.push({ captureTimestampMicros, silent: isOpusSilence(audioConfig.codec, payload.byteLength) })
}

function buildDecoderConfig(config: AudioConfig): AudioDecoderConfig {
  const description =
    config.codec.startsWith('mp4a') && config.descriptionBase64
      ? Uint8Array.fromBase64(config.descriptionBase64)
      : undefined
  return {
    codec: config.codec,
    sampleRate: config.sampleRate,
    numberOfChannels: config.channels,
    description
  }
}

function buildSignature(config: AudioConfig): string {
  return `${config.codec}:${config.sampleRate}:${config.channels}:${config.descriptionBase64 ?? ''}`
}

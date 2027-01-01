import { VideoJitterBuffer, type VideoJitterBufferEntry } from '../videoJitterBuffer'
import { readLocHeader } from '../loc'
import { differsOnlyInLevel } from './codecLevel'
import { videoDecoderConfig } from './videoDecoderConfig'
import { withLengthPrefixes } from './lengthPrefixes'
import { workerLog } from '../../../core/log'
import { KeyFrameWait } from './keyFrameWait'
import { DecodeBacklog } from './decodeBacklog'
import type { FrameIds, VideoDecoderInput, VideoDecoderOutput } from './decoderMessages'

const TARGET = 'moq-wasm::media::video_decoder'

const MISSING_META_WARN_SUPPRESS_AFTER_RESET_MS = 3000
const MAX_HOLD_MS = 30_000
const HOLD_TIMELINE_SLACK_MS = 1_000
/// A decode backlog above this is dropped at the next key frame.
const MAX_DECODE_LAG_MS = 5_000
/// The first key frame after one was asked for, or after the track was configured, cuts any backlog above this.
const RESUME_LAG_MS = 1_000

let videoDecoder: VideoDecoder | undefined
const keyFrames = new KeyFrameWait()
const backlog = new DecodeBacklog()
let cutAboveMs = MAX_DECODE_LAG_MS
let keyFrameAsked = false
let postedLagMs = 0
let newestKeyframeGroupId: bigint | undefined

function isSupersededGroup(groupId: bigint): boolean {
  return newestKeyframeGroupId !== undefined && groupId < newestKeyframeGroupId
}

async function initializeVideoDecoder(config: VideoDecoderConfig) {
  const init: VideoDecoderInit = {
    output: postDecodedFrame,
    error: (e) => {
      workerLog('warn', TARGET, 'decoder error', { error: e })
      videoDecoder = undefined
      cachedVideoConfig = null
      keyFrames.cut()
      clearOutputQueue()
    }
  }
  try {
    const supported = await VideoDecoder.isConfigSupported(config)
    if (!supported.supported) {
      workerLog('error', TARGET, 'decoder config unsupported', { config })
      return undefined
    }
  } catch (error) {
    workerLog('error', TARGET, 'decoder config support check failed', { error, config })
    return undefined
  }
  const decoder = new VideoDecoder(init)
  try {
    decoder.configure(config)
  } catch (error) {
    workerLog('error', TARGET, 'decoder configure failed', { error, config })
    try {
      decoder.close()
    } catch {}
    return undefined
  }
  return decoder
}

let holdMs = 0
let releaseMarginMs = 0

let playoutTimeline: { captureMicros: number; dueAtUnixMs: number } | undefined

let holdTimeline: { captureMicros: number; releaseAtMs: number } | undefined

function holdReleaseAtMs(entry: VideoJitterBufferEntry): number {
  const byArrival = entry.receivedAtMs + holdMs
  if (entry.captureTimestampMicros === undefined) {
    return byArrival
  }
  if (playoutTimeline !== undefined) {
    const dueAtUnixMs =
      playoutTimeline.dueAtUnixMs + (entry.captureTimestampMicros - playoutTimeline.captureMicros) / 1000
    const releaseAtMs = performance.now() + (dueAtUnixMs - releaseMarginMs - Date.now())
    if (releaseAtMs <= byArrival + HOLD_TIMELINE_SLACK_MS) {
      return releaseAtMs
    }
  }
  if (
    holdTimeline === undefined ||
    holdTimeline.releaseAtMs + (entry.captureTimestampMicros - holdTimeline.captureMicros) / 1000 >
      byArrival + HOLD_TIMELINE_SLACK_MS
  ) {
    holdTimeline = { captureMicros: entry.captureTimestampMicros, releaseAtMs: byArrival }
  }
  return holdTimeline.releaseAtMs + (entry.captureTimestampMicros - holdTimeline.captureMicros) / 1000
}

const jitterBuffer = new VideoJitterBuffer()
let popTimer: ReturnType<typeof setTimeout> | undefined
const outputPendingIds = new Map<number, FrameIds[]>()
let lastOutputMetaResetAtMs = Number.NEGATIVE_INFINITY

let cachedVideoConfig: VideoDecoderConfig | null = null
let catalogCodec: string | undefined
let catalogDescription: Uint8Array | undefined
let missingCatalogCodecWarned = false
let decodeQueue: Promise<void> = Promise.resolve()

function clearOutputQueue(): void {
  outputPendingIds.clear()
  lastOutputMetaResetAtMs = performance.now()
}

function schedulePop(delayMs: number): void {
  clearTimeout(popTimer)
  popTimer = setTimeout(pumpJitterBuffer, delayMs)
}

function drainJitterBufferInOrder(): void {
  for (let entry = jitterBuffer.pop(); entry; entry = jitterBuffer.pop()) {
    decodeBufferedEntry(entry)
  }
}

function pumpJitterBuffer(): void {
  const head = jitterBuffer.peek()
  if (!head) {
    return
  }
  const holdRemainingMs = holdReleaseAtMs(head) - performance.now()
  if (holdRemainingMs > 0) {
    schedulePop(holdRemainingMs)
    return
  }
  jitterBuffer.pop()
  decodeBufferedEntry(head)
}

/// Runs the decodes, and the resets they have to see, one at a time in the order
/// they were asked for: a decode can wait for the decoder to start.
function enqueue(task: () => void | Promise<void>): void {
  decodeQueue = decodeQueue.then(task).catch(logDecodeFailure)
}

function decodeBufferedEntry(entry: VideoJitterBufferEntry): void {
  enqueue(() => decode(entry))
  schedulePop(0)
}

function takeOutputIds(timestampUs: number): FrameIds | undefined {
  const pending = outputPendingIds.get(timestampUs)
  const ids = pending?.shift()
  if (pending?.length === 0) {
    outputPendingIds.delete(timestampUs)
  }
  return ids
}

function postDecodedFrame(frame: VideoFrame): void {
  const ids = takeOutputIds(frame.timestamp)
  if (!ids) {
    if (performance.now() - lastOutputMetaResetAtMs > MISSING_META_WARN_SUPPRESS_AFTER_RESET_MS) {
      workerLog('warn', TARGET, 'decoded frame has no metadata', { timestamp_us: frame.timestamp })
    }
    frame.close()
    return
  }
  self.postMessage({ type: 'frame', frame, ...ids } satisfies VideoDecoderOutput, [frame])
}

self.onmessage = (event: MessageEvent<VideoDecoderInput>) => {
  const data = event.data
  switch (data.type) {
    case 'config':
      if (data.holdMs === 0 && holdMs > 0) {
        drainJitterBufferInOrder()
      }
      holdMs = Math.min(data.holdMs, MAX_HOLD_MS)
      releaseMarginMs = data.releaseMarginMs
      holdTimeline = undefined
      playoutTimeline = undefined
      enqueue(() => {
        newestKeyframeGroupId = undefined
        clearOutputQueue()
      })
      return
    case 'catalog':
      enqueue(() => {
        cutAboveMs = RESUME_LAG_MS
        applyCatalogInfo(data.codec, data.descriptionBase64)
      })
      return
    case 'timeline':
      playoutTimeline =
        data.captureMicros !== undefined && data.dueAtUnixMs !== undefined
          ? { captureMicros: data.captureMicros, dueAtUnixMs: data.dueAtUnixMs }
          : undefined
      schedulePop(0)
      return
    case 'object': {
      const { groupId, subgroupStreamObject: object } = data
      if (!object.objectPayloadLength) {
        return
      }
      const loc = readLocHeader(object.locHeader)
      const entry: VideoJitterBufferEntry = {
        groupId,
        objectId: object.objectId,
        captureTimestampMicros: loc.timestampMicros,
        receivedAtMs: performance.now(),
        videoConfig: loc.videoConfig,
        codec: data.codec,
        chunk: new EncodedVideoChunk({
          type: object.objectId === 0n ? 'key' : 'delta',
          timestamp: loc.timestampMicros ?? 0,
          data: object.objectPayload
        })
      }
      if (holdMs === 0) {
        enqueue(() => decode(entry))
        return
      }
      jitterBuffer.push(entry)
      schedulePop(0)
    }
  }
}

function logDecodeFailure(error: unknown): void {
  workerLog('error', TARGET, 'decode failed', { error })
}

async function decode({ groupId, objectId, receivedAtMs, videoConfig, codec, chunk }: VideoJitterBufferEntry) {
  if (keyFrames.waiting && chunk.type !== 'key') {
    dropDelta(groupId)
    return
  }
  if (isSupersededGroup(groupId)) {
    return
  }

  const trackCodec = codec ?? catalogCodec
  if (chunk.type === 'key') {
    reconfigureForCodec(trackCodec, videoConfig)
  }
  const resolvedConfig = resolveVideoConfig(trackCodec, videoConfig)
  if (!resolvedConfig) {
    return
  }

  if (!videoDecoder || videoDecoder.state === 'closed') {
    videoDecoder = await initializeVideoDecoder(resolvedConfig)
    if (!videoDecoder) {
      return
    }
    cachedVideoConfig = resolvedConfig
    lastOutputMetaResetAtMs = performance.now()
  }

  // The closed decoder's error callback can run during the await above.
  if (keyFrames.waiting && chunk.type !== 'key') {
    dropDelta(groupId)
    return
  }

  const queued = videoDecoder.decodeQueueSize
  const lagMs = backlog.lagMs(queued)
  if (chunk.type === 'key') {
    if (lagMs > cutAboveMs) {
      videoDecoder.reset()
      videoDecoder.configure(resolvedConfig)
      clearOutputQueue()
      self.postMessage({ type: 'backlogDropped', frames: queued } satisfies VideoDecoderOutput)
      workerLog('warn', TARGET, 'decode backlog dropped', { group_id: groupId, lag_ms: Math.round(lagMs) })
    }
    cutAboveMs = MAX_DECODE_LAG_MS
    keyFrameAsked = false
  } else if (!keyFrameAsked && lagMs > MAX_DECODE_LAG_MS) {
    self.postMessage({ type: 'keyFrameNeeded', groupId } satisfies VideoDecoderOutput)
    cutAboveMs = RESUME_LAG_MS
    keyFrameAsked = true
  }

  try {
    const pending = outputPendingIds.get(chunk.timestamp) ?? []
    pending.push({ groupId, objectId, receivedAtUnixMs: performance.timeOrigin + receivedAtMs })
    outputPendingIds.set(chunk.timestamp, pending)
    videoDecoder.decode(lengthPrefixedChunk(chunk, resolvedConfig))
    backlog.submitted(performance.now())
    postDecodeLag(videoDecoder.decodeQueueSize)
    if (chunk.type === 'key') {
      keyFrames.keyFrameDecoded()
      newestKeyframeGroupId = groupId
    }
  } catch (error) {
    if (isKeyFrameRequiredError(error)) {
      keyFrames.cut()
      clearOutputQueue()
      workerLog('warn', TARGET, 'decode needs a key frame, waiting for the next one', {
        group_id: groupId,
        object_id: objectId,
        chunk_type: chunk.type
      })
      return
    }
    throw error
  }
}

/// Posted on submission, not on output, so a decoder that outputs nothing is seen.
function postDecodeLag(queued: number): void {
  const lagMs = backlog.lagMs(queued)
  if (lagMs > 0 || postedLagMs > 0) {
    self.postMessage({ type: 'decodeLag', lagMs, queued } satisfies VideoDecoderOutput)
    postedLagMs = lagMs
  }
}

function dropDelta(groupId: bigint): void {
  if (keyFrames.deltaDropped()) {
    self.postMessage({ type: 'keyFrameNeeded', groupId } satisfies VideoDecoderOutput)
  }
}

function lengthPrefixedChunk(chunk: EncodedVideoChunk, config: VideoDecoderConfig): EncodedVideoChunk {
  if (!config.codec.startsWith('avc') || !(config.description instanceof Uint8Array)) {
    return chunk
  }
  const payload = new Uint8Array(chunk.byteLength)
  chunk.copyTo(payload)
  const data = withLengthPrefixes(payload, config.description)
  if (data === payload) {
    return chunk
  }
  return new EncodedVideoChunk({ type: chunk.type, timestamp: chunk.timestamp, data })
}

function isKeyFrameRequiredError(error: unknown): boolean {
  if (!(error instanceof DOMException)) {
    return false
  }
  return error.name === 'DataError' && error.message.includes('A key frame is required')
}

function applyCatalogInfo(codec?: string, descriptionBase64?: string): void {
  newestKeyframeGroupId = undefined
  if (descriptionBase64) {
    catalogDescription = Uint8Array.fromBase64(descriptionBase64)
  }
  if (codec) {
    catalogCodec = codec
  }
}

function reconfigureForCodec(codec: string | undefined, videoConfig: Uint8Array | undefined): void {
  if (
    !codec ||
    !cachedVideoConfig ||
    videoDecoder?.state !== 'configured' ||
    cachedVideoConfig.codec === codec ||
    differsOnlyInLevel(cachedVideoConfig.codec, codec)
  ) {
    return
  }
  const config = videoDecoderConfig(codec, videoConfig ?? catalogDescription)
  workerLog('info', TARGET, 'decoder reconfigured for another codec', {
    initialized_codec: cachedVideoConfig.codec,
    codec
  })
  videoDecoder.configure(config)
  cachedVideoConfig = config
}

function resolveVideoConfig(codec: string | undefined, videoConfig: Uint8Array | undefined): VideoDecoderConfig | null {
  if (cachedVideoConfig) {
    return cachedVideoConfig
  }
  if (!codec) {
    if (!missingCatalogCodecWarned) {
      missingCatalogCodecWarned = true
      workerLog('warn', TARGET, 'decode skipped until the catalog gives a codec')
    }
    return null
  }
  missingCatalogCodecWarned = false
  return videoDecoderConfig(codec, videoConfig ?? catalogDescription)
}

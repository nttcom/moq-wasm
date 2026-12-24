import { avcCodecForSize } from './avcLevel'
import { CaptureTimestamps } from './captureTimestamps'
import { EncoderWarmUp } from './encoderWarmUp'
import { fallbackBounds, fitEncodeSize, fitWithinBounds, type Size } from './encodeSize'
import { FrameRateLimit } from './frameRateLimit'
import { KeyframeSchedule } from './keyframeSchedule'
import { StillFrameResend } from './stillFrameResend'
import {
  DEFAULT_KEYFRAME_INTERVAL_SECONDS,
  type RenditionEncoderConfig,
  videoEncoderConfig,
  type VideoEncoderSettings
} from './videoEncoderConfig'
import { workerLog } from '../../../core/log'
import type { VideoEncoderInput, VideoEncoderOutput } from './encoderMessages'

const TARGET = 'moq-wasm::media::video_encoder'

let capturedTrack: MediaStreamTrack | undefined
const keyframeSchedule = new KeyframeSchedule(DEFAULT_KEYFRAME_INTERVAL_SECONDS * 1_000_000)
let forceNextKeyframe = false

class Rendition {
  encoder: VideoEncoder | undefined
  wanted = true
  configuredFrameSize: string | null = null
  private encodedAny = false
  private warmingUp: VideoEncoder | undefined
  // Chrome gives the decoder config only with the first output after a
  // configure, which is a warm-up output.
  private warmUpDecoderConfig: VideoDecoderConfig | undefined
  readonly captureTimestamps = new CaptureTimestamps()
  config = videoEncoderConfig()
  private scaleResolutionDownBy: number | undefined
  private bounds: Size | undefined
  frameRateLimit: FrameRateLimit | undefined

  constructor(
    readonly index: number,
    config: RenditionEncoderConfig
  ) {
    this.setConfig(config)
  }

  setConfig({ scaleResolutionDownBy, ...config }: RenditionEncoderConfig): void {
    this.config = videoEncoderConfig(config)
    this.scaleResolutionDownBy = scaleResolutionDownBy
    this.bounds = undefined
    this.frameRateLimit = frameRateLimit(this.config, config)
    this.configuredFrameSize = null
  }

  async initialize(frame: VideoFrame): Promise<boolean> {
    const init: VideoEncoderInit = {
      output: (chunk, metadata) => this.send(chunk, metadata),
      error: (e: DOMException) => {
        workerLog('error', TARGET, 'encoder error', { error: e, rendition: this.index })
        self.postMessage({
          type: 'encoderError',
          message: e.message,
          rendition: this.index
        } satisfies VideoEncoderOutput)
      }
    }
    const config = await this.supportedConfig(frame)
    if (!config) {
      return false
    }
    const encoder = new VideoEncoder(init)
    try {
      encoder.configure(config)
    } catch (e) {
      workerLog('error', TARGET, 'encoder configure failed', { error: e, config, rendition: this.index })
      this.postConfigError('unsupported', config, e)
      return false
    }
    this.encoder = encoder
    this.configuredFrameSize = frameSize(frame)
    this.encodedAny = false
    this.warmingUp = undefined
    this.warmUpDecoderConfig = undefined
    workerLog('info', TARGET, 'encoder initialized', { config, rendition: this.index })
    return true
  }

  configureForFrame(frame: VideoFrame): boolean {
    const size = frameSize(frame)
    if (!this.encoder || size === this.configuredFrameSize) {
      return false
    }
    this.configuredFrameSize = size
    const config = this.configFor(frame, this.bounds)
    try {
      this.encoder.configure(config)
    } catch (e) {
      workerLog('error', TARGET, 'encoder reconfigure failed', { error: e, config, rendition: this.index })
      this.postConfigError('reconfigure_failed', config, e)
      return false
    }
    return true
  }

  private async supportedConfig(frame: VideoFrame): Promise<VideoEncoderConfig | undefined> {
    const requested = this.configFor(frame, undefined)
    try {
      for (const bounds of fallbackBounds(requested)) {
        const config = this.configFor(frame, bounds)
        if ((await VideoEncoder.isConfigSupported(config)).supported) {
          this.bounds = bounds
          if (bounds) {
            workerLog('warn', TARGET, 'encoder size reduced', {
              requested_width: requested.width,
              requested_height: requested.height,
              config,
              rendition: this.index
            })
          }
          return config
        }
      }
    } catch (e) {
      workerLog('error', TARGET, 'encoder config support check failed', {
        error: e,
        config: requested,
        rendition: this.index
      })
      this.postConfigError('unsupported', requested, e)
      return undefined
    }
    workerLog('error', TARGET, 'encoder config unsupported', { config: requested, rendition: this.index })
    this.postConfigError('unsupported', requested)
    return undefined
  }

  private postConfigError(reason: 'unsupported' | 'reconfigure_failed', config: VideoEncoderConfig, error?: unknown) {
    const cause = error === undefined ? '' : `: ${error instanceof Error ? error.message : String(error)}`
    const message = `${reason} ${config.codec} ${config.width}x${config.height} at ${config.framerate} fps${cause}`
    self.postMessage({
      type: 'configError',
      reason,
      message,
      config,
      rendition: this.index
    } satisfies VideoEncoderOutput)
  }

  private configFor(frame: VideoFrame, bounds: Size | undefined): VideoEncoderConfig {
    const fitted = fitEncodeSize(
      { width: this.config.width, height: this.config.height, scaleResolutionDownBy: this.scaleResolutionDownBy },
      { width: frame.displayWidth, height: frame.displayHeight }
    )
    const size = bounds ? fitWithinBounds(fitted, bounds) : fitted
    const codec = avcCodecForSize(this.config.codec, size, this.config.framerate ?? 30)
    return { ...this.config, ...size, codec }
  }

  async warmUp(frame: VideoFrame): Promise<void> {
    const encoder = this.encoder
    if (!encoder) {
      return
    }
    this.configureForFrame(frame)
    this.warmingUp = encoder
    try {
      encoder.encode(frame, { keyFrame: true })
      await encoder.flush()
    } finally {
      if (this.warmingUp === encoder) {
        this.warmingUp = undefined
      }
    }
  }

  private send(chunk: EncodedVideoChunk, metadata: EncodedVideoChunkMetadata | undefined) {
    if (this.warmingUp) {
      this.warmUpDecoderConfig = metadata?.decoderConfig ?? this.warmUpDecoderConfig
      return
    }
    if (this.warmUpDecoderConfig) {
      metadata = { ...metadata, decoderConfig: metadata?.decoderConfig ?? this.warmUpDecoderConfig }
      this.warmUpDecoderConfig = undefined
    }
    if (!this.encodedAny) {
      this.encodedAny = true
      workerLog('info', TARGET, 'first chunk encoded', {
        rendition: this.index,
        codec: metadata?.decoderConfig?.codec ?? 'none'
      })
    }
    const { init, captureTimestampMicros } = this.captureTimestamps.restamp(chunk)
    self.postMessage({
      type: 'chunk',
      chunk: new EncodedVideoChunk(init),
      metadata,
      captureTimestampMicros,
      rendition: this.index
    } satisfies VideoEncoderOutput)
  }
}

let renditions: Rendition[] = [new Rendition(0, {})]

function frameRateLimit(
  settings: VideoEncoderSettings,
  config: Partial<VideoEncoderConfig>
): FrameRateLimit | undefined {
  return config.framerate === undefined || settings.framerate === undefined
    ? undefined
    : new FrameRateLimit(settings.framerate)
}

function frameSize(frame: VideoFrame): string {
  return `${frame.displayWidth}x${frame.displayHeight}`
}

function needsEncoder(rendition: Rendition): boolean {
  return !rendition.encoder || rendition.encoder.state === 'closed'
}

async function initializeEncoders(frame: VideoFrame): Promise<boolean> {
  const pending = renditions.filter(needsEncoder)
  const initialized = await Promise.all(pending.map((rendition) => rendition.initialize(frame)))
  const failed = new Set(pending.filter((_, index) => !initialized[index]))
  renditions = renditions.filter((rendition) => rendition.index === 0 || !failed.has(rendition))
  return !needsEncoder(renditions[0])
}

const warmUp = new EncoderWarmUp((error) => workerLog('warn', TARGET, 'encoder warm-up failed', { error }))
let started = false
let lastFrameTimestamp: number | undefined
let encoding: Promise<unknown> = Promise.resolve()
let stillFrames: StillFrameResend | undefined

function encodeInTurn(videoFrame: VideoFrame): Promise<boolean> {
  const encoded = encoding.then(() => encodeFrame(videoFrame))
  encoding = encoded.catch(() => {})
  return encoded
}

async function encodeFrame(videoFrame: VideoFrame): Promise<boolean> {
  if (lastFrameTimestamp !== undefined && videoFrame.timestamp <= lastFrameTimestamp) {
    const restamped = new VideoFrame(videoFrame, { timestamp: lastFrameTimestamp + 1 })
    videoFrame.close()
    videoFrame = restamped
  }
  lastFrameTimestamp = videoFrame.timestamp
  stillFrames?.arrived(videoFrame)

  if (renditions.some(needsEncoder)) {
    if (started) {
      workerLog('info', TARGET, 'encoders re-initializing')
    }
    keyframeSchedule.reset()
    const initialized = await initializeEncoders(videoFrame)
    if (!initialized && !started) {
      videoFrame.close()
      return false
    }
    started = true
    if (!initialized) {
      workerLog('error', TARGET, 'encoders failed to initialize, frame dropped')
      self.postMessage({ type: 'frameDropped' } satisfies VideoEncoderOutput)
      videoFrame.close()
      return true
    }
    warmUp.reset()
  }

  if (!warmUp.admit(videoFrame, renditions)) {
    self.postMessage({ type: 'frameDropped' } satisfies VideoEncoderOutput)
    videoFrame.close()
    return true
  }

  const busiest = Math.max(...renditions.map((rendition) => rendition.encoder?.encodeQueueSize ?? 0))
  if (busiest > 5) {
    workerLog('debug', TARGET, 'encode queue full, frame dropped', { encode_queue_size: busiest })
    self.postMessage({ type: 'frameDropped' } satisfies VideoEncoderOutput)
    videoFrame.close()
    return true
  }

  let reconfigured = false
  for (const rendition of renditions) {
    reconfigured = rendition.configureForFrame(videoFrame) || reconfigured
  }
  const keyFrame = keyframeSchedule.isKeyframe(videoFrame.timestamp, forceNextKeyframe || reconfigured)
  forceNextKeyframe = false
  for (const rendition of renditions) {
    if (!rendition.wanted || rendition.frameRateLimit?.admit(videoFrame.timestamp, keyFrame) === false) {
      continue
    }
    rendition.captureTimestamps.recordCapture(videoFrame.timestamp)
    rendition.encoder?.encode(videoFrame, { keyFrame })
  }
  videoFrame.close()
  return true
}

async function startVideoEncode(videoReadableStream: ReadableStream<VideoFrame>) {
  keyframeSchedule.reset()
  for (const rendition of renditions) {
    if (rendition.encoder && rendition.encoder.state !== 'closed') {
      rendition.encoder.close()
    }
    rendition.encoder = undefined
    rendition.captureTimestamps.reset()
  }
  const videoReader = videoReadableStream.getReader()
  try {
    await encodeStream(videoReader)
  } finally {
    stillFrames?.stop()
  }
}

async function encodeStream(videoReader: ReadableStreamDefaultReader<VideoFrame>): Promise<void> {
  while (true) {
    let videoResult: ReadableStreamReadResult<VideoFrame>
    try {
      videoResult = await videoReader.read()
    } catch (e) {
      workerLog('warn', TARGET, 'video frame read failed', { error: e })
      return
    }
    if (videoResult.done) {
      workerLog('info', TARGET, 'video stream ended')
      return
    }
    if (!(await encodeInTurn(videoResult.value))) {
      return
    }
  }
}

self.onmessage = async (event: MessageEvent<VideoEncoderInput>) => {
  const data = event.data
  switch (data.type) {
    case 'keyframeInterval':
      keyframeSchedule.intervalMicros = data.keyframeIntervalMicros
      break
    case 'forceKeyframe':
      forceNextKeyframe = true
      break
    case 'wanted': {
      const rendition = renditions.find(({ index }) => index === data.rendition)
      if (rendition && rendition.wanted !== data.wanted) {
        rendition.wanted = data.wanted
        forceNextKeyframe ||= rendition.wanted
      }
      break
    }
    case 'resendStillFrames':
      stillFrames = new StillFrameResend((frame, timestamp) => {
        void encodeInTurn(new VideoFrame(frame, { timestamp }))
      })
      break
    case 'encoderConfig':
      renditions[0].setConfig(data.config)
      break
    case 'renditionConfigs':
      renditions = [renditions[0], ...data.configs.map((config, index) => new Rendition(index + 1, config))]
      break
    case 'videoStream':
      await startVideoEncode(data.videoStream)
      break
    case 'videoTrack':
      // A page without MediaStreamTrackProcessor (Safari) transfers the track to read it here.
      capturedTrack = data.track
      await startVideoEncode(new MediaStreamTrackProcessor({ track: data.track }).readable)
      break
    case 'stop':
      capturedTrack?.stop()
      self.close()
      break
  }
}

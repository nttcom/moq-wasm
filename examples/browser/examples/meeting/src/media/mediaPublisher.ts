import type { MoqSession } from 'moq-wasm'
import {
  type KeyRing,
  type LocalBroadcast,
  type LocalSource,
  type MediaKind,
  type SourceInput,
  type VideoEncodingOptions,
  createBroadcast,
  rnnoise
} from 'moq-wasm/media'
import type { AudioCaptureConstraints, CameraCaptureConstraints } from '../types/captureConstraints'
import { DEFAULT_SCREEN_SHARE_ENCODING_SETTINGS, type VideoEncodingSettings } from '../types/videoEncoding'
import { CAMERA_RENDITIONS, INITIAL_CAMERA_ENCODING_SETTINGS, SCREEN_SHARE_RENDITIONS } from './meetingCatalog'
import { SCREEN_SHARE_SOURCE } from '../utils/catalogTrackName'
import { captureWithRetry } from './captureRetry'
import { getErrorMessage } from '../../../../utils/page'

/// How the microphone's audio is sent, fixed when the member joins.
export type MicrophoneSending = Pick<SourceInput, 'audioDelivery' | 'skipSilence' | 'dred'>

type LocalStreamHandler = (stream: MediaStream | null) => void

export type MediaPublisherHandlers = {
  onLocalCameraStream?: LocalStreamHandler
  onLocalScreenShareStream?: LocalStreamHandler
  onLocalAudioStream?: LocalStreamHandler
  onPublishError?: (message: string) => void
  /// A new capture of the default device replaced a microphone whose track ended.
  onMicrophoneSwitched?: (track: MediaStreamTrack) => void
  /// No microphone could replace the one whose track ended; the audio is off.
  onMicrophoneLost?: () => void
}

const AUDIO_PUBLISHER_LOG_PREFIX = '[meeting][publisher][audio]'
const MAX_MICROPHONE_RECAPTURE_ATTEMPTS = 3
const MICROPHONE_RECAPTURE_RETRY_DELAY_MS = 1000

/// The member's media in one broadcast: the camera and microphone as the
/// source `camera`, the shared screen as the source `screenshare`.
export class MediaPublisher {
  private handlers: MediaPublisherHandlers = {}
  private broadcast: LocalBroadcast | null = null

  private audioStream: MediaStream | null = null
  private audioGeneration = 0

  private videoEncodingSettings: VideoEncodingSettings = INITIAL_CAMERA_ENCODING_SETTINGS
  private screenShareEncodingSettings: VideoEncodingSettings = DEFAULT_SCREEN_SHARE_ENCODING_SETTINGS

  private noiseSuppression = false

  private videoCaptureConstraints: CameraCaptureConstraints = { frameRate: 30 }
  private audioCaptureConstraints: AudioCaptureConstraints = {
    echoCancellation: true,
    noiseSuppression: true,
    autoGainControl: true
  }

  constructor(
    private readonly trackNamespace: string[],
    private readonly microphoneSending: MicrophoneSending
  ) {}

  /// Announces the member's namespace on `session`; call before starting a device.
  async start(session: MoqSession, keys?: KeyRing): Promise<void> {
    this.broadcast = await createBroadcast(session, this.trackNamespace, {
      ...(keys ? { keys } : {}),
      offerChat: true,
      onError: (error) => this.handlers.onPublishError?.(getErrorMessage(error))
    })
    // Opens the chat track at join so a recorder can subscribe to it before the first message.
    this.broadcast.eventTimeline('chat')
    await this.cameraSource()
  }

  async sendChat(text: string): Promise<void> {
    const broadcast = this.broadcast
    if (!broadcast) {
      throw new Error('the media publisher has not started')
    }
    await broadcast.eventTimeline('chat').send(text)
  }

  setHandlers(handlers: MediaPublisherHandlers): void {
    this.handlers = handlers
  }

  setVideoCaptureConstraints(constraints: CameraCaptureConstraints): void {
    this.videoCaptureConstraints = { ...this.videoCaptureConstraints, ...constraints }
  }

  setAudioCaptureConstraints(constraints: AudioCaptureConstraints): void {
    this.audioCaptureConstraints = { ...this.audioCaptureConstraints, ...constraints }
  }

  /// Runs the microphone through `rnnoise`, or publishes it as captured,
  /// from now on without capturing it again.
  async setNoiseSuppression(enabled: boolean): Promise<void> {
    this.noiseSuppression = enabled
    await this.broadcast?.source('camera')?.setAudioProcessor(this.audioProcessor())
  }

  /// Applies new capture constraints to the running camera, or replaces it in
  /// the same published track when another device is picked.
  async startCamera(deviceId?: string): Promise<void> {
    const camera = await this.cameraSource()
    const current = camera.stream.getVideoTracks()[0]
    if (current && (!deviceId || current.getSettings().deviceId === deviceId)) {
      await current.applyConstraints(this.videoConstraints())
      return
    }
    await camera.setVideo({
      ...this.videoConstraints(),
      ...(deviceId ? { deviceId: { exact: deviceId } } : {})
    })
    const stream = previewStream(camera, 'video')
    if (stream) {
      this.handlers.onLocalCameraStream?.(stream)
    }
  }

  async stopCamera(): Promise<void> {
    this.handlers.onLocalCameraStream?.(null)
    await this.broadcast?.source('camera')?.setVideo(false)
  }

  async startScreenShare(): Promise<void> {
    if (this.broadcast?.source(SCREEN_SHARE_SOURCE)) {
      return
    }
    const broadcast = this.broadcast
    if (!broadcast) {
      throw new Error('the media publisher has not started')
    }
    const source = await broadcast.addSource(SCREEN_SHARE_SOURCE, {
      label: 'Screen',
      display: { video: { frameRate: 30 }, audio: false },
      ...sourceVideoEncoding(this.screenShareEncodingSettings),
      renditions: SCREEN_SHARE_RENDITIONS
    })
    const stream = previewStream(source, 'video')
    if (!stream) {
      await broadcast.removeSource(SCREEN_SHARE_SOURCE)
      return
    }
    source.listen({
      onEnded: () => {
        if (!this.broadcast?.source(SCREEN_SHARE_SOURCE)) {
          this.handlers.onLocalScreenShareStream?.(null)
        }
      }
    })
    this.handlers.onLocalScreenShareStream?.(stream)
  }

  async stopScreenShare(): Promise<void> {
    this.handlers.onLocalScreenShareStream?.(null)
    await this.broadcast?.removeSource(SCREEN_SHARE_SOURCE)
  }

  /// Replaces a running microphone in the same published track.
  async startAudio(deviceId?: string): Promise<void> {
    this.audioGeneration += 1
    const camera = await this.cameraSource()
    await camera.setAudio(this.audioConstraints(deviceId))
    const stream = previewStream(camera, 'audio')
    if (stream) {
      this.audioStream = stream
      this.handlers.onLocalAudioStream?.(stream)
    }
  }

  async stopAudio(): Promise<void> {
    this.audioGeneration += 1
    this.audioStream = null
    this.handlers.onLocalAudioStream?.(null)
    await this.broadcast?.source('camera')?.setAudio(false)
  }

  setVideoEncodingSettings(settings: VideoEncodingSettings): void {
    this.videoEncodingSettings = settings
    this.broadcast?.source('camera')?.setVideoEncoding(sourceVideoEncoding(settings))
  }

  setScreenShareEncodingSettings(settings: VideoEncodingSettings): void {
    this.screenShareEncodingSettings = settings
    this.broadcast?.source(SCREEN_SHARE_SOURCE)?.setVideoEncoding(sourceVideoEncoding(settings))
  }

  async dispose(): Promise<void> {
    this.audioGeneration += 1
    this.audioStream = null
    const broadcast = this.broadcast
    this.broadcast = null
    await broadcast?.close()
  }

  private audioProcessor() {
    return this.noiseSuppression ? rnnoise : undefined
  }

  private async cameraSource(): Promise<LocalSource> {
    const broadcast = this.broadcast
    if (!broadcast) {
      throw new Error('the media publisher has not started')
    }
    const existing = broadcast.source('camera')
    if (existing) {
      return existing
    }
    const camera = await broadcast.addSource('camera', {
      label: 'Camera',
      ...sourceVideoEncoding(this.videoEncodingSettings),
      renditions: CAMERA_RENDITIONS,
      audioProcessor: this.audioProcessor(),
      ...this.microphoneSending
    })
    camera.listen({
      onTrackEnded: (kind) => {
        if (kind === 'video') {
          this.stopCamera().catch((error) => console.warn('Failed to stop camera on track end', error))
        } else {
          void this.recaptureEndedAudio()
        }
      }
    })
    return camera
  }

  private videoConstraints(): MediaTrackConstraints {
    return {
      width: this.videoCaptureConstraints.width ?? this.videoEncodingSettings.width,
      height: this.videoCaptureConstraints.height ?? this.videoEncodingSettings.height,
      frameRate: this.videoCaptureConstraints.frameRate
    }
  }

  private audioConstraints(deviceId?: string): MediaTrackConstraints {
    return {
      ...this.audioCaptureConstraints,
      channelCount: { ideal: 1 },
      ...(deviceId ? { deviceId: { exact: deviceId } } : {})
    }
  }

  private async recaptureEndedAudio(): Promise<void> {
    const endedStream = this.audioStream
    if (!endedStream) {
      return
    }
    const generation = this.audioGeneration
    const isCancelled = () => this.audioGeneration !== generation || this.audioStream !== endedStream
    console.warn(`${AUDIO_PUBLISHER_LOG_PREFIX} microphone track ended; capturing the default device`)
    let stream: MediaStream | null
    try {
      stream = await captureWithRetry(
        async () => {
          const camera = await this.cameraSource()
          if (isCancelled()) {
            return new MediaStream()
          }
          await camera.setAudio(this.audioConstraints())
          if (isCancelled()) {
            return new MediaStream()
          }
          return new MediaStream(camera.stream.getAudioTracks())
        },
        {
          maxAttempts: MAX_MICROPHONE_RECAPTURE_ATTEMPTS,
          retryDelayMs: MICROPHONE_RECAPTURE_RETRY_DELAY_MS,
          isCancelled
        }
      )
    } catch (error) {
      console.warn(`${AUDIO_PUBLISHER_LOG_PREFIX} no microphone to replace the ended one`, error)
      await this.stopAudio()
      this.handlers.onMicrophoneLost?.()
      return
    }
    if (!stream || isCancelled()) {
      return
    }
    this.audioStream = stream
    this.handlers.onLocalAudioStream?.(stream)
    this.handlers.onMicrophoneSwitched?.(stream.getAudioTracks()[0])
  }
}

function previewStream(source: LocalSource, kind: MediaKind): MediaStream | null {
  const tracks = kind === 'video' ? source.stream.getVideoTracks() : source.stream.getAudioTracks()
  return tracks.length > 0 ? new MediaStream(tracks) : null
}

function sourceVideoEncoding({
  codec,
  framerate,
  hardwareAcceleration,
  width,
  height,
  bitrate
}: VideoEncodingSettings): VideoEncodingOptions {
  return { encoding: { codec, hardwareAcceleration }, main: { width, height, bitrate, framerate } }
}

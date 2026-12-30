import type { MediaSource } from '../../../../pkg/moqt'
import { capturePcm } from './pcmCapture'
import { OPUS_SAMPLE_RATE } from '../opusDred'
import { EncoderTimeline } from './encoderTimeline'
import {
  DEFAULT_KEYFRAME_INTERVAL_SECONDS,
  framerateCap,
  type VideoCodecName,
  videoEncoderConfig
} from './videoEncoderConfig'
import { AudioEncodeStats, type SourcePublicationStats, VideoEncodeStats } from './publishStats'
import { type LogSession, receiveWorkerLog } from '../../../core/log'
import { type Rendition, renditionEncoderConfigs } from './rendition'
import type {
  AudioEncoderInput,
  AudioEncoderOutput,
  AudioPortInput,
  VideoEncoderInput,
  VideoEncoderOutput
} from './encoderMessages'

export { type Rendition, type RenditionSize, checkRenditions } from './rendition'

export type SourceOptions = {
  /// The video's label in the catalog.
  videoLabel?: string
  /// Set for a source that captures only on change: its worker repeats a
  /// still picture after this many milliseconds, as the catalog lists.
  stillFrameRepeat?: number
  encoding?: VideoEncoding
  /// The video in the track `<source>`.
  main?: MainVideo
  /// Renditions of the video, each in the track `<source>_<name>` and
  /// encoded from the video's frames.
  renditions?: Rendition[]
  /// Also sends the video and each rendition as CMAF in `<track>_cmaf`, while
  /// a subscriber takes it, for a `LivePlayer` set to `setPackaging('cmaf')`.
  /// The Opus audio has no CMAF track.
  cmaf?: boolean
  /// `'datagram'` sends each audio object in a datagram of its own
  /// (draft-ietf-moq-transport-14 §10.3), so a lost packet stays lost instead
  /// of holding up the audio behind it as on `'stream'`, the default. The
  /// catalog marks the track for this SDK's players, which read it object by
  /// object; a player that reads groups gets no audio. On a session that
  /// cannot send datagrams the source stops at the first audio a subscriber
  /// takes and `onError` reports why.
  audioDelivery?: 'stream' | 'datagram'
  /// Sends almost nothing while the source's audio is silent, for the
  /// microphone of a call; false by default. After 200 ms with neither speech
  /// nor music in it, a 1-byte Opus DTX packet goes out every 400 ms in place
  /// of the audio, and the players of this SDK play the gaps as silence. Not
  /// for music or the sound of a shared screen, whose quiet passages it cuts.
  /// The relay and anyone who sees the traffic can tell when somebody speaks,
  /// from its amount, encrypted or not.
  skipSilence?: boolean
  /// Encodes the audio with libopus instead of WebCodecs, adding DRED (Deep
  /// REDundancy, Opus 1.5): each packet carries a summary of the 100 ms
  /// before it, from which this SDK's players rebuild packets lost in a burst.
  /// Mono at 64 kbps with in-band FEC and a 20% expected loss. Takes
  /// `audioDelivery: 'datagram'`, as streams lose nothing. The encoder, about
  /// 1.1 MB compressed, is fetched before the first audio is encoded; players
  /// fetch the decoder, about 2 MB, only for tracks the catalog marks as DRED.
  /// Not with `skipSilence`.
  dred?: boolean
}

/// Encoder settings shared by the video and its renditions.
export type VideoEncoding = {
  /// `'h264'` (the default), `'h265'`, `'vp8'`, `'vp9'` or `'av1'`, for which
  /// the SDK picks the profile, or a WebCodecs codec string such as
  /// `'avc1.4d4028'` to pick it yourself. The H.264 level is raised to the
  /// lowest one that holds each track's encoded size and frame rate. H.265
  /// takes a browser with a hardware encoder for it, and a viewer needs a
  /// hardware decoder.
  codec?: VideoCodecName | (string & {})
  /// Each keyframe starts a group. 30 by default, since a viewer that joins
  /// or switches rendition asks for a keyframe instead of waiting for the
  /// next. The video and its renditions take their keyframes on the same
  /// frames.
  keyframeIntervalSeconds?: number
  /// `no-preference` by default, which falls back to a software encoder.
  hardwareAcceleration?: HardwareAcceleration
  /// `'realtime'` by default. `'quality'` lets the encoder spend more time on
  /// each frame for a sharper picture, such as text on a shared screen.
  latencyMode?: LatencyMode
}

/// `width` and `height` bound the encoded size: a frame keeps its aspect ratio
/// and is never scaled up. Without them a frame is encoded at its own size.
export type MainVideo = {
  width?: number
  height?: number
  /// Bits per second; 1 Mbps by default.
  bitrate?: number
  /// Frames per second, clamped to 1–120: frames that come faster are skipped,
  /// except keyframes. Without it, every frame is encoded and the encoder is
  /// configured for 30. The renditions take it unless they set their own.
  framerate?: number
}

/// The `SourceOptions` fields that `setVideoEncoding` replaces.
export type VideoEncodingOptions = Pick<SourceOptions, 'encoding' | 'main'>

export type MediaKind = 'video' | 'audio'

type Encoder = {
  stop: () => void
  forceKeyframe?: () => void
  setWanted?: (rendition: number, wanted: boolean) => void
}

type Encoding = { track?: MediaStreamTrack; muted: boolean; encoder?: Encoder; paused?: boolean }

export type SourceEncoding = {
  setMuted(kind: MediaKind, muted: boolean): Promise<void>
  replaceTrack(kind: MediaKind, track: MediaStreamTrack): Promise<void>
  setVideoEncoding(options: VideoEncodingOptions): void
  stats(): SourcePublicationStats
  close(): Promise<void>
  removeTrack(kind: MediaKind, track?: MediaStreamTrack): Promise<void>
  isMuted(kind: MediaKind): boolean
}

export function videoBitrate(options: SourceOptions): number | undefined {
  return videoEncoderConfig(mainEncoderConfig(options)).bitrate
}

export function videoFramerate(options: SourceOptions): number | undefined {
  return framerateCap(options.main?.framerate)
}

function mainEncoderConfig({ encoding = {}, main = {} }: SourceOptions): Partial<VideoEncoderConfig> {
  const { codec, hardwareAcceleration, latencyMode } = encoding
  const { width, height, bitrate, framerate } = main
  return { codec, framerate, hardwareAcceleration, latencyMode, width, height, bitrate }
}

export function publishSource(
  addSource: (
    onKeyframeRequest: () => void,
    onDemandChange: (trackName: string, wanted: boolean) => void
  ) => MediaSource,
  trackNames: Record<MediaKind, string>,
  stream: MediaStream,
  initialOptions: SourceOptions,
  startedAtMs: number,
  report: (error: unknown) => void,
  session: LogSession
): SourceEncoding {
  let options = initialOptions
  const kinds = new Map<MediaKind, Encoding>()
  let closed = false
  const videoTrackNames = [
    trackNames.video,
    ...(options.renditions ?? []).map(({ name }) => `${trackNames.video}_${name}`)
  ]
  const wantedTracks = new Map<string, boolean>()
  const renditionWanted = (name: string) => {
    const reported = [name, `${name}_cmaf`]
      .map((trackName) => wantedTracks.get(trackName))
      .filter((wanted): wanted is boolean => wanted !== undefined)
    return reported.length === 0 || reported.some((wanted) => wanted)
  }
  // The audio encoder stamps its chunks from the samples it was given, so it
  // cannot skip input like the video's: it is stopped, and a new one started
  // on a new timeline.
  const setAudioWanted = (wanted: boolean) => {
    const audio = kinds.get('audio')
    if (!audio?.track || audio.muted) {
      return
    }
    if (!wanted && audio.encoder) {
      audio.encoder.stop()
      audio.encoder = undefined
      audio.paused = true
    } else if (wanted && audio.paused) {
      audio.paused = false
      audio.encoder = encode('audio', audio.track)
    }
  }
  const source = addSource(
    () => kinds.get('video')?.encoder?.forceKeyframe?.(),
    (trackName, wanted) => {
      if (closed) {
        return
      }
      if (trackName === trackNames.audio) {
        setAudioWanted(wanted)
        return
      }
      const rendition = videoTrackNames.findIndex((name) => trackName === name || trackName === `${name}_cmaf`)
      if (rendition < 0) {
        return
      }
      wantedTracks.set(trackName, wanted)
      const name = videoTrackNames[rendition]
      kinds.get('video')?.encoder?.setWanted?.(rendition, renditionWanted(name))
    }
  )
  const renditionIndices = (options.renditions ?? []).map(({ name, label, bitrate, framerate }) =>
    source.addRendition(name, label, bitrate, framerateCap(framerate ?? options.main?.framerate))
  )
  const videoStats = new VideoEncodeStats((options.renditions ?? []).map(({ name }) => name))
  const audioStats = new AudioEncodeStats()
  const encode = (kind: MediaKind, track: MediaStreamTrack) => {
    const timeline = new EncoderTimeline(
      Math.round((performance.timeOrigin + startedAtMs) * 1000),
      Math.round((performance.now() - startedAtMs) * 1000)
    )
    return kind === 'video'
      ? encodeVideo(
          source,
          track,
          options,
          renditionIndices,
          (rendition) => renditionWanted(videoTrackNames[rendition]),
          timeline,
          videoStats,
          report,
          session
        )
      : encodeAudio(
          source,
          track,
          options.skipSilence ?? false,
          options.dred === true,
          timeline,
          audioStats,
          report,
          session
        )
  }
  for (const [kind, track] of [
    ['video', stream.getVideoTracks()[0]],
    ['audio', stream.getAudioTracks()[0]]
  ] as const) {
    if (track) {
      kinds.set(kind, { track, muted: false, encoder: encode(kind, track) })
    }
  }
  let queue: Promise<void> = Promise.resolve()
  const serialized = (operation: () => Promise<void>) => (queue = queue.then(operation, operation))
  const stop = async (kind: MediaKind) => {
    const encoding = kinds.get(kind)
    if (!encoding?.encoder && !encoding?.paused) {
      return
    }
    encoding.encoder?.stop()
    encoding.encoder = undefined
    encoding.paused = false
    await source.removeTrack(kind)
    if (kind === 'video') {
      // An ended track has no demand until it is published again.
      wantedTracks.clear()
    }
  }
  return {
    setMuted: (kind, muted) =>
      serialized(async () => {
        if (closed) {
          return
        }
        const encoding = kinds.get(kind) ?? { muted: false }
        kinds.set(kind, encoding)
        if (encoding.muted === muted) {
          return
        }
        encoding.muted = muted
        if (muted) {
          await stop(kind)
        } else if (encoding.track) {
          encoding.encoder = encode(kind, encoding.track)
        }
      }),
    replaceTrack: (kind, track) =>
      serialized(async () => {
        if (closed) {
          return
        }
        const encoding = kinds.get(kind) ?? { muted: false }
        encoding.track = track
        kinds.set(kind, encoding)
        if (!encoding.muted) {
          if (kind === 'audio' && encoding.paused) {
            return
          }
          encoding.encoder?.stop()
          encoding.paused = false
          encoding.encoder = encode(kind, track)
        }
      }),
    setVideoEncoding: ({ encoding, main }) => {
      serialized(async () => {
        if (closed) {
          return
        }
        options = { ...options, encoding, main }
        const video = kinds.get('video')
        if (video?.track && !video.muted) {
          video.encoder?.stop()
          video.encoder = encode('video', video.track)
        }
      }).catch(report)
    },
    removeTrack: (kind, track) =>
      serialized(async () => {
        const encoding = kinds.get(kind)
        if (closed || !encoding || (track && encoding.track !== track)) {
          return
        }
        await stop(kind)
        encoding.track = undefined
      }),
    isMuted: (kind) => kinds.get(kind)?.muted ?? false,
    stats: () => ({
      video: kinds.get('video')?.track ? videoStats.stats() : undefined,
      audio: kinds.get('audio')?.track ? audioStats.stats() : undefined
    }),
    close: () => {
      closed = true
      return serialized(async () => {
        await Promise.all([...kinds.keys()].map(stop))
        kinds.clear()
      })
    }
  }
}

function encodeVideo(
  source: MediaSource,
  track: MediaStreamTrack,
  options: SourceOptions,
  renditionIndices: number[],
  isWanted: (rendition: number) => boolean,
  timeline: EncoderTimeline,
  stats: VideoEncodeStats,
  report: (error: unknown) => void,
  session: LogSession
): Encoder {
  const worker = new Worker(new URL('./videoEncoder.ts', import.meta.url), {
    type: 'module'
  })
  worker.onerror = (event) => {
    stats.encoderErrors++
    report(workerError('video', event))
  }
  const configuredCodecs: (string | undefined)[] = []
  worker.onmessage = (event: MessageEvent<VideoEncoderOutput>) => {
    if (receiveWorkerLog(event.data, session)) {
      return
    }
    if (event.data.type === 'frameDropped') {
      stats.droppedFrames++
      return
    }
    if (event.data.type === 'configError' || event.data.type === 'encoderError') {
      stats.encoderErrors++
      report(new Error(`video encoder ${event.data.rendition}: ${event.data.type}: ${event.data.message}`))
      return
    }
    const { chunk, metadata, rendition, captureTimestampMicros } = event.data
    stats.add(rendition, chunk, metadata)
    const timestampMicros = timeline.place(chunk.timestamp, captureTimestampMicros)
    const renditionIndex = rendition === 0 ? undefined : renditionIndices[rendition - 1]
    try {
      const codec = metadata?.decoderConfig?.codec
      const reconfigured = codec !== undefined && codec !== configuredCodecs[rendition]
      if (reconfigured) {
        if (renditionIndex === undefined) {
          source.configureVideo(codec)
        } else {
          source.configureRendition(renditionIndex, codec)
        }
        configuredCodecs[rendition] = codec
      }
      if (renditionIndex === undefined) {
        source.pushVideo(copied(chunk), timestampMicros)
      } else {
        source.pushRenditionVideo(renditionIndex, copied(chunk), timestampMicros)
      }
      if (reconfigured && !isWanted(rendition)) {
        setWanted(rendition, false)
      }
    } catch (error) {
      report(error)
    }
  }
  const config = mainEncoderConfig(options)
  worker.postMessage({
    type: 'keyframeInterval',
    keyframeIntervalMicros: (options.encoding?.keyframeIntervalSeconds ?? DEFAULT_KEYFRAME_INTERVAL_SECONDS) * 1_000_000
  } satisfies VideoEncoderInput)
  const forceKeyframe = () => worker.postMessage({ type: 'forceKeyframe' } satisfies VideoEncoderInput)
  // The catalog takes the codec and size of a rendition from its first key
  // frame, so a rendition nobody watches stops only after that.
  const setWanted = (rendition: number, wanted: boolean) => {
    if (wanted || configuredCodecs[rendition] !== undefined) {
      worker.postMessage({ type: 'wanted', rendition, wanted } satisfies VideoEncoderInput)
    }
  }
  worker.postMessage({ type: 'encoderConfig', config } satisfies VideoEncoderInput)
  if (options.stillFrameRepeat !== undefined) {
    worker.postMessage({ type: 'resendStillFrames' } satisfies VideoEncoderInput)
  }
  if (options.renditions?.length) {
    worker.postMessage({
      type: 'renditionConfigs',
      configs: renditionEncoderConfigs(options.renditions, config)
    } satisfies VideoEncoderInput)
  }
  if (typeof MediaStreamTrackProcessor === 'function') {
    const videoStream = new MediaStreamTrackProcessor({ track }).readable
    worker.postMessage({ type: 'videoStream', videoStream } satisfies VideoEncoderInput, [videoStream])
    return {
      stop: () => worker.terminate(),
      forceKeyframe,
      setWanted
    }
  }
  // Safari reads a track only in a worker. The worker stops the clone it was
  // given, which `terminate` would leave running.
  const clone = track.clone()
  worker.postMessage({ type: 'videoTrack', track: clone } satisfies VideoEncoderInput, [
    clone as unknown as Transferable
  ])
  return {
    stop: () => {
      worker.onmessage = null
      worker.postMessage({ type: 'stop' } satisfies VideoEncoderInput)
    },
    forceKeyframe,
    setWanted
  }
}

function encodeAudio(
  source: MediaSource,
  track: MediaStreamTrack,
  skipSilence: boolean,
  dred: boolean,
  timeline: EncoderTimeline,
  stats: AudioEncodeStats,
  report: (error: unknown) => void,
  session: LogSession
): Encoder {
  const worker = dred
    ? new Worker(new URL('./dredAudioEncoder.ts', import.meta.url), { type: 'module' })
    : new Worker(new URL('./audioEncoder.ts', import.meta.url), { type: 'module' })
  worker.onerror = (event) => {
    stats.encoderErrors++
    report(workerError('audio', event))
  }
  let configured = false
  worker.onmessage = (event: MessageEvent<AudioEncoderOutput>) => {
    if (receiveWorkerLog(event.data, session)) {
      return
    }
    if (event.data.type === 'input') {
      stats.addInput(event.data.input)
      return
    }
    if (event.data.type === 'configError' || event.data.type === 'encoderError') {
      stats.encoderErrors++
      report(new Error(`audio encoder: ${event.data.type}`))
      return
    }
    const { chunk, metadata, audioLevel, captureTimestampMicros } = event.data
    stats.add(chunk)
    const timestampMicros = timeline.place(chunk.timestamp, captureTimestampMicros)
    try {
      const config = metadata?.decoderConfig
      if (config) {
        source.configureAudio(
          config.codec,
          config.sampleRate,
          config.numberOfChannels,
          config.description && bytes(config.description)
        )
        configured = true
      }
      if (configured) {
        source.pushAudio(copied(chunk), timestampMicros, audioLevel?.level, audioLevel?.voiceActivity)
      }
    } catch (error) {
      report(error)
    }
  }
  if (!dred && typeof MediaStreamTrackProcessor === 'function') {
    const audioStream = new MediaStreamTrackProcessor({ track }).readable
    worker.postMessage({ audioStream, skipSilence } satisfies AudioEncoderInput, [audioStream])
    return { stop: () => worker.terminate() }
  }
  // libopus takes 48 kHz, to which a 48 kHz context resamples any microphone.
  const capture = capturePcm(track, dred ? OPUS_SAMPLE_RATE : undefined)
  capture.then(
    ({ port }) => worker.postMessage({ audioPort: port, skipSilence } satisfies AudioPortInput, [port]),
    report
  )
  return {
    stop: () => {
      worker.terminate()
      void capture.then(
        ({ close }) => close(),
        () => {}
      )
    }
  }
}

function workerError(kind: MediaKind, event: ErrorEvent): Error {
  return new Error(`${kind} encoder worker failed: ${event.message || 'the script did not load'}`)
}

function bytes(source: AllowSharedBufferSource): Uint8Array {
  return ArrayBuffer.isView(source)
    ? new Uint8Array(source.buffer, source.byteOffset, source.byteLength)
    : new Uint8Array(source)
}

function copied(chunk: EncodedVideoChunk | EncodedAudioChunk): Uint8Array {
  const data = new Uint8Array(chunk.byteLength)
  chunk.copyTo(data)
  return data
}

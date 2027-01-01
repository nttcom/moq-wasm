import { request } from '../core/requestError'
import { checkInteger, type MoqSession, type PublishTrackOptions } from '../core/session'
import type { MediaBroadcast, TrackWriter } from '../../pkg/moqt'
import { forwardSdkLog, sdkLog } from '../core/log'
import { registerPublisherStats } from '../core/telemetry'
import { CHAT_TRACK_NAME, audioTrackName, rejectedName, sourceTrackNames } from './sourceNames'
import { noteOwnBroadcast } from './ownBroadcasts'
import { callPage } from './internal/callPage'
import { type KeyRing, validateKeyRing } from './keyRing'
import { RESEND_AFTER_MS, capturesOnlyOnChange } from './internal/encoders/stillFrameResend'
import {
  type MediaKind,
  type SourceEncoding,
  type SourceOptions,
  type VideoEncodingOptions,
  checkRenditions,
  publishSource,
  videoBitrate,
  videoFramerate
} from './internal/encoders/sourceEncoding'
import type { SourcePublicationStats } from './internal/encoders/publishStats'
import type { AudioProcessor, ProcessedAudio } from './audioProcessor'
import {
  type ChatTimeline,
  type EventTimeline,
  EventTimelineWriter,
  type EventTimelineSettings
} from './eventTimelineWriter'

const TARGET = 'moq-wasm::media::local_broadcast'

const AUDIO_TRACK_EVENT_MESSAGES = {
  mute: 'audio track muted',
  unmute: 'audio track unmuted',
  ended: 'audio track ended'
} as const

/// A JSON event timeline (draft-ietf-moq-msf-02 §8) the catalog lists.
export type EventTimelineOffer = {
  name: string
  /// Defines the structure of the records' `data` (§5.2.6), such as `io.example.events.v1`.
  eventType: string
  /// The track's Publisher Priority (draft-14 §7.1), 0 to 255, 128 by default.
  priority?: number
  /// How long the track keeps each object for `FETCH` (60000 by default; `0`
  /// keeps only the newest object).
  retentionMs?: number
}

export type LocalBroadcastOptions = {
  /// Encrypts every object of the broadcast (catalog, media, event timelines,
  /// and tracks published with `publishTrack`); requires MoQT draft-18.
  keys?: KeyRing
  /// Lists the `chat` track in the catalog; write it with
  /// `broadcast.eventTimeline('chat')`.
  offerChat?: boolean
  /// Lists these event timelines in the catalog; write each with
  /// `broadcast.eventTimeline(name)`.
  eventTimelines?: EventTimelineOffer[]
  /// Receives the encoders' failures. Skips a failure whose `String()` equals
  /// the previous one, such as the "media publishing stopped" every chunk
  /// fails with after publishing stops. What it throws is reported with
  /// `reportError`.
  onError?: (error: unknown) => void
}

/// A device the SDK captures with `getUserMedia` (`true` takes the default
/// one), or a track the page captured.
export type TrackInput = true | MediaTrackConstraints | MediaStreamTrack

export type SourceInput = Omit<SourceOptions, 'videoLabel' | 'stillFrameRepeat'> & {
  /// The source's label in the catalog: the video's, and the audio's followed
  /// by ` audio`. The source name when omitted.
  label?: string
  video?: TrackInput
  audio?: TrackInput
  /// Publishes its first video and audio tracks; the SDK does not stop them.
  stream?: MediaStream
  /// The SDK captures the screen with `getDisplayMedia`: call `addSource` from
  /// a user gesture. Takes the place of `video`, `audio` and `stream`.
  display?: true | DisplayMediaStreamOptions
  /// Processes the audio before it is encoded, such as `rnnoise`; the audio
  /// `setAudio` gives later too. `setAudioProcessor` switches it.
  audioProcessor?: AudioProcessor
}

/// What a listener throws is reported with `reportError`, as an exception of an
/// event listener is, and the source goes on as if it had returned: the
/// other listeners are still told and a source whose tracks all ended is still
/// removed from the broadcast.
export type LocalSourceListener = {
  /// The device of `kind` the SDK captured was unplugged or its capture
  /// stopped; the source no longer publishes it. A track the page gave is the
  /// page's to watch and replace.
  onTrackEnded?(kind: MediaKind): void
  /// Every track of the source ended, the last one a device the SDK captured,
  /// such as a screen after the browser's "Stop sharing"; the source was
  /// removed from the broadcast before this call.
  onEnded?(): void
}

export interface LocalSource {
  readonly name: string
  /// The tracks the source publishes, for the page's own preview, with the
  /// audio as captured, before the `audioProcessor`. A track replaced by
  /// `setVideo` or `setAudio` is replaced in this same stream.
  readonly stream: MediaStream
  /// Replaces the video: a new device (the SDK stops the track it captured
  /// before) or a track of the page. `false` stops publishing the video and
  /// releases a device the SDK captured. Rejects with the `getUserMedia`
  /// error, such as a `NotAllowedError`.
  setVideo(input: TrackInput | false): Promise<void>
  /// `setVideo` for the audio.
  setAudio(input: TrackInput | false): Promise<void>
  /// Publishes the audio through `processor` from now on, or as captured with
  /// `undefined`, without capturing it again; the audio `setAudio` gives
  /// later too. Encodes the previous audio until `processor` resolves, and
  /// rejects with what it rejects with.
  setAudioProcessor(processor: AudioProcessor | undefined): Promise<void>
  /// Stops publishing `kind` and keeps its device. Subscribers see the same as
  /// after `setVideo(false)`: the track leaves the catalog.
  setMuted(kind: MediaKind, muted: boolean): Promise<void>
  isMuted(kind: MediaKind): boolean
  /// Restarts the video's and the renditions' encoders with `options`, which
  /// replace the source's `encoding` and `main`. A muted video takes them when
  /// unmuted. The catalog keeps the bitrate and frame rate the source was
  /// published with.
  /// Does nothing once the source is closed.
  setVideoEncoding(options: VideoEncodingOptions): void
  /// What the source's encoders output over the last second, and the frames
  /// they dropped and their failures since it was published.
  stats(): SourcePublicationStats
  /// Returns the function that removes the listener.
  listen(listener: LocalSourceListener): () => void
}

export interface LocalBroadcast {
  readonly namespace: string[]
  /// Publishes the source `name` in the tracks `name`, `name_audio` and
  /// `name_<rendition>`. Rejects for a name the broadcast cannot take (empty,
  /// `catalog`, `chat`, ending in `_audio`, `_cmaf` or `_timeline`, or with a
  /// track equal to one of another source, an offered event timeline or a
  /// `publishTrack` name), once the broadcast is closed, and with the
  /// capture's error.
  addSource(name: string, input?: SourceInput): Promise<LocalSource>
  source(name: string): LocalSource | undefined
  /// Ends the source's tracks with PUBLISH_DONE and stops the devices the SDK captured.
  removeSource(name: string): Promise<void>
  /// Publishes a raw data track `name` in the broadcast's namespace. The
  /// catalog does not list it; subscribers take it by name with
  /// `session.subscribe(namespace, name, { keys })`. With the broadcast's
  /// `keys`, the payload and the LOC properties Audio Level and Video Config
  /// are encrypted; every other property given to `write` stays readable by
  /// the relay, so put secrets in the payload. Rejects for a name the
  /// broadcast writes itself (empty, `catalog`, `chat`, ending in `_audio`,
  /// `_cmaf` or `_timeline`, an offered event timeline, or a track of a source
  /// until its removal ends), once the broadcast is closed, and with a
  /// `RequestError` when the relay refuses the PUBLISH. Calling it again with the same name returns a new writer
  /// on the same track. The name stays unavailable to `addSource` until the
  /// broadcast closes, also after a failure or the writer's `end()`.
  publishTrack(name: string, options?: PublishTrackOptions): Promise<TrackWriter>
  /// `removeSource` for every source, then ends the catalog with PUBLISH_DONE
  /// and withdraws the namespace with PUBLISH_NAMESPACE_DONE (MSF §11.4). The
  /// session stays open. Rejects with a source's failure once every source
  /// closed and the namespace is withdrawn. A later call returns the first's
  /// promise.
  close(): Promise<void>
  /// Writes the offered event timeline `name`, registering its track with the
  /// offered `priority` and `retentionMs`. Throws for a name the broadcast does
  /// not offer and once the broadcast is closed. Successive calls return the
  /// same writer.
  eventTimeline(name: 'chat'): ChatTimeline
  eventTimeline(name: string): EventTimeline
}

/// Announces `namespace` on `session` at once and returns the broadcast its
/// sources are added to. Every track of every source is listed in one MSF
/// catalog (draft-ietf-moq-msf-02 §5). Rejects with a `RequestError` when the
/// relay refuses the namespace.
export async function createBroadcast(
  session: MoqSession,
  namespace: string[],
  options: LocalBroadcastOptions = {}
): Promise<LocalBroadcast> {
  validateKeyRing(session, options.keys)
  for (const timeline of options.eventTimelines ?? []) {
    checkInteger('publisher priority', timeline.priority, 0, 0xff)
  }
  const broadcast = session.broadcast(namespace, options.keys)
  await request('PUBLISH_NAMESPACE', () => broadcast.announce())
  noteOwnBroadcast(session, namespace)
  const offers = new Map<string, EventTimelineSettings>()
  if (options.offerChat) {
    await broadcast.offerChat()
    offers.set(CHAT_TRACK_NAME, {})
  }
  for (const timeline of options.eventTimelines ?? []) {
    await broadcast.offerEventTimeline(timeline.name, timeline.eventType, timeline.priority, timeline.retentionMs)
    offers.set(timeline.name, { priority: timeline.priority, retentionMs: timeline.retentionMs })
  }
  return new Broadcast(session, namespace, broadcast, offers, reporter(session, options.onError))
}

function reporter(session: MoqSession, onError: ((error: unknown) => void) | undefined): (error: unknown) => void {
  let lastReported: string | undefined
  return (error) => {
    const message = String(error)
    if (message === lastReported) {
      return
    }
    lastReported = message
    if (onError) {
      forwardSdkLog(session, 'error', TARGET, 'publish failed', { error })
      callPage(() => onError(error))
    } else {
      sdkLog(session, 'error', TARGET, 'publish failed', { error })
    }
  }
}

class Broadcast implements LocalBroadcast {
  private readonly sources = new Map<string, Source>()
  private readonly pending = new Set<string>()
  private readonly closing = new Set<Source>()
  private readonly rawTracks = new Set<string>()
  private readonly timelines = new Map<string, EventTimelineWriter>()
  private readonly startedAtMs = performance.now()
  private closed = false
  private closeResult: Promise<void> | undefined

  constructor(
    private readonly session: MoqSession,
    readonly namespace: string[],
    private readonly broadcast: MediaBroadcast,
    private readonly offers: Map<string, EventTimelineSettings>,
    private readonly report: (error: unknown) => void
  ) {}

  eventTimeline(name: 'chat'): ChatTimeline
  eventTimeline(name: string): EventTimeline
  eventTimeline(name: string): EventTimeline {
    if (this.closed) {
      throw new Error('the broadcast is closed')
    }
    const settings = this.offers.get(name)
    if (!settings) {
      throw new Error(`the broadcast does not offer the event timeline ${JSON.stringify(name)}`)
    }
    let timeline = this.timelines.get(name)
    if (!timeline) {
      timeline = new EventTimelineWriter(
        (track, options) => this.broadcast.publishTrack(track, options.retentionMs, false, false, options.priority),
        name,
        settings
      )
      this.timelines.set(name, timeline)
    }
    return timeline
  }

  async addSource(name: string, input: SourceInput = {}): Promise<LocalSource> {
    if (this.closed) {
      throw new Error('the broadcast is closed')
    }
    checkRenditions(input.renditions)
    if (input.dred && input.audioDelivery !== 'datagram') {
      throw new Error("dred takes audioDelivery: 'datagram'")
    }
    if (input.dred && input.skipSilence) {
      throw new Error('dred does not take skipSilence')
    }
    const trackNames = sourceTrackNames(
      name,
      (input.renditions ?? []).map((rendition) => rendition.name)
    )
    this.checkName('source', name, trackNames, new Set([...this.ownTrackNames(), ...this.rawTracks]))
    for (const track of trackNames) {
      this.pending.add(track)
    }
    try {
      const tracks = await capture(input)
      try {
        await processAudio(tracks, input.audioProcessor)
        return await this.publish(name, trackNames, input, tracks)
      } catch (error) {
        release(tracks)
        throw error
      }
    } finally {
      for (const track of trackNames) {
        this.pending.delete(track)
      }
    }
  }

  async publishTrack(name: string, options: PublishTrackOptions = {}): Promise<TrackWriter> {
    if (this.closed) {
      throw new Error('the broadcast is closed')
    }
    checkInteger('publisher priority', options.priority, 0, 0xff)
    this.checkName('track', name, [name], this.ownTrackNames([...this.closing]))
    // Kept after a failure: the native broadcast keeps the track it registered.
    this.rawTracks.add(name)
    const writer = await request('PUBLISH', () =>
      this.broadcast.publishTrack(name, options.retentionMs, options.publish, options.datagram, options.priority)
    )
    if (this.closed) {
      await writer.end()
      throw new Error('the broadcast is closed')
    }
    return writer
  }

  private async publish(
    name: string,
    trackNames: string[],
    input: SourceInput,
    tracks: CapturedTrack[]
  ): Promise<Source> {
    if (this.closed) {
      throw new Error('the broadcast is closed')
    }
    const audioName = audioTrackName(name)
    const {
      label = name,
      video: _video,
      audio: _audio,
      stream: _stream,
      display: _display,
      audioProcessor,
      ...encoderOptions
    } = input
    const video = tracks.find(({ kind }) => kind === 'video')?.track
    const stillFrameRepeat = video && capturesOnlyOnChange(video) ? RESEND_AFTER_MS : undefined
    const options: SourceOptions = { ...encoderOptions, videoLabel: label, stillFrameRepeat }
    await this.broadcast.declareTracks([name, audioName])
    if (this.closed) {
      throw new Error('the broadcast is closed')
    }
    const encoding = publishSource(
      (onKeyframeRequest, onDemandChange) =>
        this.broadcast.addSource(
          name,
          label,
          videoBitrate(options),
          videoFramerate(options),
          stillFrameRepeat,
          audioName,
          options.cmaf ?? false,
          options.audioDelivery === 'datagram',
          options.dred === true,
          onKeyframeRequest,
          onDemandChange
        ),
      { video: name, audio: audioName },
      new MediaStream(tracks.map(encodedTrack)),
      options,
      this.startedAtMs,
      this.report,
      this.session
    )
    const source = new Source(
      { session: this.session, namespace: this.namespace, name },
      trackNames,
      encoding,
      tracks,
      audioProcessor,
      () => this.removeSource(name)
    )
    // Listed here: a `close` before `addSource` resumes must find it.
    this.sources.set(name, source)
    return source
  }

  source(name: string): LocalSource | undefined {
    return this.sources.get(name)
  }

  async removeSource(name: string): Promise<void> {
    const source = this.sources.get(name)
    if (!source) {
      return
    }
    this.sources.delete(name)
    this.closing.add(source)
    try {
      await source.close()
    } finally {
      this.closing.delete(source)
    }
  }

  close(): Promise<void> {
    return (this.closeResult ??= this.closeSources())
  }

  private async closeSources(): Promise<void> {
    this.closed = true
    const timelinesClosed = Promise.allSettled([...this.timelines.values()].map((timeline) => timeline.close()))
    // One `removeSource` is still closing holds its devices until that ends.
    const sources = [...this.sources.values(), ...this.closing]
    this.sources.clear()
    try {
      // Every source closes before the broadcast does, even when one of them
      // fails.
      for (const result of await Promise.allSettled(sources.map((source) => source.close()))) {
        if (result.status === 'rejected') {
          throw result.reason
        }
      }
    } finally {
      await timelinesClosed
      await this.broadcast.close()
    }
  }

  private checkName(kind: 'source' | 'track', name: string, trackNames: string[], taken: Set<string>): void {
    const reason = rejectedName(name, trackNames, taken)
    if (reason) {
      throw new Error(`a ${kind} cannot be named ${JSON.stringify(name)}: ${reason}`)
    }
  }

  /// The tracks the broadcast writes itself, and those of `others`.
  private ownTrackNames(others: Source[] = []): Set<string> {
    const sources = [...this.sources.values(), ...others]
    return new Set([...this.pending, ...this.offers.keys(), ...sources.flatMap((source) => source.trackNames)])
  }
}

type CapturedTrack = {
  kind: MediaKind
  track: MediaStreamTrack
  owned: boolean
  processed?: ProcessedAudio
}

function encodedTrack({ track, processed }: CapturedTrack): MediaStreamTrack {
  return processed?.track ?? track
}

async function processAudio(tracks: CapturedTrack[], processor: AudioProcessor | undefined): Promise<void> {
  const audio = tracks.find(({ kind }) => kind === 'audio')
  if (audio && processor) {
    audio.processed = await processor(audio.track)
  }
}

async function capture(input: SourceInput): Promise<CapturedTrack[]> {
  if (input.display !== undefined) {
    if (input.video !== undefined || input.audio !== undefined || input.stream !== undefined) {
      throw new Error('display takes the place of video, audio and stream')
    }
    const options = input.display === true ? { video: true } : input.display
    return firstTracks(await navigator.mediaDevices.getDisplayMedia(options), true)
  }
  if (input.stream !== undefined) {
    if (input.video !== undefined || input.audio !== undefined) {
      throw new Error('stream takes the place of video and audio')
    }
    return firstTracks(input.stream, false)
  }
  return captureInputs({ video: input.video, audio: input.audio })
}

function release(tracks: CapturedTrack[]): void {
  for (const { track, owned, processed } of tracks) {
    processed?.close()
    if (owned) {
      track.stop()
    }
  }
}

function firstTracks(stream: MediaStream, owned: boolean): CapturedTrack[] {
  const video = stream.getVideoTracks()[0]
  const audio = stream.getAudioTracks()[0]
  return [
    ...(video ? [{ kind: 'video' as const, track: video, owned }] : []),
    ...(audio ? [{ kind: 'audio' as const, track: audio, owned }] : [])
  ]
}

async function captureInputs(inputs: Partial<Record<MediaKind, TrackInput>>): Promise<CapturedTrack[]> {
  const given: CapturedTrack[] = []
  const constraints: MediaStreamConstraints = {}
  for (const kind of ['video', 'audio'] as const) {
    const input = inputs[kind]
    if (input instanceof MediaStreamTrack) {
      given.push({ kind, track: input, owned: false })
    } else if (input !== undefined) {
      constraints[kind] = input
    }
  }
  if (constraints.video === undefined && constraints.audio === undefined) {
    return given
  }
  return [...given, ...firstTracks(await navigator.mediaDevices.getUserMedia(constraints), true)]
}

type SourceIdentity = { session: MoqSession; namespace: string[]; name: string }

class Source implements LocalSource {
  readonly stream = new MediaStream()
  readonly name: string
  private readonly tracks = new Map<MediaKind, CapturedTrack>()
  private readonly setRevisions = new Map<MediaKind, number>()
  private stopAudioTrackLog: (() => void) | undefined
  private readonly listeners = new Set<LocalSourceListener>()
  private readonly unregisterStats: () => void
  private closed = false

  constructor(
    private readonly identity: SourceIdentity,
    readonly trackNames: string[],
    private readonly encoding: SourceEncoding,
    tracks: CapturedTrack[],
    private audioProcessor: AudioProcessor | undefined,
    private readonly removeFromBroadcast: () => Promise<void>
  ) {
    this.name = identity.name
    for (const track of tracks) {
      this.attach(track)
    }
    this.unregisterStats = registerPublisherStats(() => {
      const { audio, video } = this.encoding.stats()
      if (!audio && !video) {
        return undefined
      }
      return {
        session: identity.session,
        trackNamespace: identity.namespace.join('/'),
        mediaSource: identity.name,
        audio,
        video
      }
    })
  }

  setVideo(input: TrackInput | false): Promise<void> {
    return this.set('video', input)
  }

  setAudio(input: TrackInput | false): Promise<void> {
    return this.set('audio', input)
  }

  async setAudioProcessor(processor: AudioProcessor | undefined): Promise<void> {
    this.audioProcessor = processor
    const captured = this.tracks.get('audio')
    if (this.closed || !captured || (!processor && !captured.processed)) {
      return
    }
    const processed = processor && (await processor(captured.track))
    if (this.audioProcessor !== processor || this.tracks.get('audio') !== captured) {
      processed?.close()
      return
    }
    await this.encoding.replaceTrack('audio', processed?.track ?? captured.track)
    if (this.tracks.get('audio') !== captured) {
      processed?.close()
      return
    }
    captured.processed?.close()
    captured.processed = processed
  }

  setMuted(kind: MediaKind, muted: boolean): Promise<void> {
    return this.encoding.setMuted(kind, muted)
  }

  isMuted(kind: MediaKind): boolean {
    return this.encoding.isMuted(kind)
  }

  setVideoEncoding(options: VideoEncodingOptions): void {
    this.encoding.setVideoEncoding(options)
  }

  stats(): SourcePublicationStats {
    return this.encoding.stats()
  }

  listen(listener: LocalSourceListener): () => void {
    this.listeners.add(listener)
    return () => this.listeners.delete(listener)
  }

  async close(): Promise<void> {
    this.closed = true
    this.unregisterStats()
    try {
      await this.encoding.close()
    } finally {
      for (const kind of [...this.tracks.keys()]) {
        this.detach(kind)
      }
    }
  }

  private async set(kind: MediaKind, input: TrackInput | false): Promise<void> {
    if (this.closed) {
      return
    }
    const revision = (this.setRevisions.get(kind) ?? 0) + 1
    this.setRevisions.set(kind, revision)
    const current = () => !this.closed && this.setRevisions.get(kind) === revision
    if (input === false) {
      await this.encoding.removeTrack(kind)
      this.detach(kind)
      return
    }
    const [next] = await captureInputs({ [kind]: input })
    if (!current()) {
      release([next])
      return
    }
    try {
      await processAudio([next], this.audioProcessor)
    } catch (error) {
      release([next])
      throw error
    }
    if (!current()) {
      release([next])
      return
    }
    await this.encoding.replaceTrack(kind, encodedTrack(next))
    if (this.closed) {
      release([next])
      return
    }
    this.detach(kind)
    this.attach(next)
  }

  private attach(captured: CapturedTrack): void {
    this.tracks.set(captured.kind, captured)
    this.stream.addTrack(captured.track)
    if (captured.owned) {
      captured.track.addEventListener('ended', () => void this.trackEnded(captured), { once: true })
    }
    if (captured.kind === 'audio') {
      this.stopAudioTrackLog = this.logTrackEvents(captured.track)
    }
  }

  private logTrackEvents(track: MediaStreamTrack): () => void {
    const { session, namespace, name } = this.identity
    const controller = new AbortController()
    for (const type of ['mute', 'unmute', 'ended'] as const) {
      track.addEventListener(
        type,
        () =>
          sdkLog(session, 'info', TARGET, AUDIO_TRACK_EVENT_MESSAGES[type], {
            track_namespace: namespace.join('/'),
            track_name: audioTrackName(name),
            ready_state: track.readyState
          }),
        { signal: controller.signal }
      )
    }
    return () => controller.abort()
  }

  private detach(kind: MediaKind): void {
    const captured = this.tracks.get(kind)
    if (!captured) {
      return
    }
    this.tracks.delete(kind)
    if (kind === 'audio') {
      this.stopAudioTrackLog?.()
      this.stopAudioTrackLog = undefined
    }
    this.stream.removeTrack(captured.track)
    release([captured])
  }

  private async trackEnded(captured: CapturedTrack): Promise<void> {
    if (this.closed || this.tracks.get(captured.kind) !== captured) {
      return
    }
    await this.encoding.removeTrack(captured.kind, encodedTrack(captured))
    if (this.tracks.get(captured.kind) !== captured) {
      return
    }
    this.detach(captured.kind)
    for (const listener of this.listeners) {
      callPage(() => listener.onTrackEnded?.(captured.kind))
    }
    if (this.tracks.size > 0) {
      return
    }
    await this.removeFromBroadcast()
    for (const listener of this.listeners) {
      callPage(() => listener.onEnded?.())
    }
  }
}

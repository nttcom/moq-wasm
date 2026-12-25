import type { MoqSession } from '../core/session'
import { sdkLog } from '../core/log'
import { extractCatalogTracks } from './catalog'
import { parseCatalog } from '../../pkg/moqt'
import type { AudioLevel } from './internal/loc'
import { callEach, callPage } from './internal/callPage'
import { getErrorMessage } from './internal/status'
import { BroadcastCatalog, type CatalogDecryptionError } from './player/broadcastCatalog'
import { LivePlayer, type LivePlayerStats } from './player/livePlayer'
import type { PlayerLogLevel } from './player/trackContext'
import { type CatalogSource, catalogSources, liveSource } from './sourceNames'
import { type KeyRing, validateKeyRing } from './keyRing'

const TARGET = 'moq-wasm::media::remote_broadcast'
const VIDEO_SIZE_CHECK_MS = 500

export type SourceViewState = {
  /// `waiting` until a frame of the subscribed video is shown, `off` while the
  /// catalog lists no video of the source or the page turned it off.
  video: 'waiting' | 'playing' | 'off'
  /// `off` while the catalog lists no audio of the source.
  audio: 'playing' | 'off'
  /// Absent until a frame is shown.
  videoSize?: { width: number; height: number }
}

/// What a listener throws is reported with `reportError`, as an exception of an
/// event listener is; the view goes on as if it had returned and the other
/// listeners are still told.
export type SourceViewListener = {
  onChange?(view: SourceView): void
  onPlayerChange?(view: SourceView): void
}

export interface SourceView {
  readonly name: string
  /// The catalog `label` of the source's video, or of its audio without one.
  readonly label: string
  /// Created by the SDK, which removes it when the source leaves the catalog.
  /// The page places it and may move it to another parent within one task
  /// without the picture stopping.
  readonly element: HTMLElement
  readonly state: SourceViewState
  /// The source's player, for the operations a view does not carry, such as
  /// seeking or choosing a track.
  readonly player: LivePlayer
  /// Returns the function that removes the listener.
  listen(listener: SourceViewListener): () => void
  setVolume(volume: number): void
  stats(): LivePlayerStats
  /// The LOC Audio Level (draft-ietf-moq-loc-04 §2.3.3.2) of the audio object
  /// playing at the current position, live or in review, as
  /// `LivePlayer.playingAudioLevel`.
  playingAudioLevel(): AudioLevel | undefined
  /// `false` unsubscribes the video and keeps the audio. Showing the view
  /// again does not turn back on a video the page turned off.
  setVideoEnabled(enabled: boolean): Promise<void>
}

/// What a listener throws is reported with `reportError`, as an exception of an
/// event listener is, and the broadcast goes on as if it had returned: the
/// other sources are still created and removed, and the other listeners told.
export type RemoteBroadcastListener = {
  onSourceAdd?(view: SourceView): void
  /// The source left `sources` and its element left the page; the SDK goes on
  /// disposing of its player in the background. Told before `onSourceAdd` of a
  /// source of the same name that returns.
  onSourceRemove?(view: SourceView): void
  /// The LOC Audio Level (draft-ietf-moq-loc-04 §2.3.3.2) of each live audio
  /// object that carries one.
  onAudioLevel?(view: SourceView, level: AudioLevel): void
  /// The catalog could not be decrypted for `reason`; a listener added later
  /// is told the current unresolved reasons.
  onDecryptionError?(reason: CatalogDecryptionError): void
  /// `parseCatalog` refused a catalog with `error`: it is ignored and the
  /// sources stay as they are. A listener added later is told of the refusal
  /// until a readable catalog applies or the publisher leaves.
  onCatalogError?(error: Error): void
}

export type RemoteBroadcastOptions = {
  /// Decrypts the catalog and every view's tracks with these keys; requires
  /// MoQT draft-18.
  keys?: KeyRing
  /// Receives the logs of the broadcast's catalog and players instead of the
  /// console. What it throws is reported with `reportError`.
  onLog?: (level: PlayerLogLevel, message: string) => void
  /// Unsubscribes the video of a view whose element is off screen, detached
  /// or hidden, until it shows again; the audio plays on. On by default.
  pauseHiddenVideo?: boolean
  /// Plays the views' live sound through the page's context, as
  /// `LivePlayerOptions.audioContext` does: the page resumes it from a user
  /// gesture and picks the speaker with its `setSinkId`.
  audioContext?: AudioContext
  /// As `LivePlayerOptions.keepLiveWhileReviewing`, for every view's player.
  keepLiveWhileReviewing?: boolean
  /// As `LivePlayerOptions.deliveryTimeoutMs`, for every view's player.
  deliveryTimeoutMs?: number | null
  /// As `LivePlayerOptions.groupOrder`, for every view's player.
  groupOrder?: 'ascending' | 'descending'
}

/// A broadcast someone else publishes, played source by source: it
/// subscribes to the catalog once and creates a view for each source the
/// catalog lists (see `catalogSources`), until `dispose`.
export class RemoteBroadcast {
  private readonly views = new Map<string, View>()
  private readonly listeners = new Set<RemoteBroadcastListener>()
  private readonly broadcastCatalog: BroadcastCatalog
  private readonly unlistenCatalog: () => void
  private readonly log: (level: PlayerLogLevel, message: string) => void
  private disposed = false
  private catalogError: Error | undefined

  constructor(
    readonly session: MoqSession,
    readonly namespace: string[],
    private readonly options: RemoteBroadcastOptions = {}
  ) {
    validateKeyRing(session, options.keys)
    const onLog = options.onLog
    this.log = onLog
      ? (level, message) => callPage(() => onLog(level, message))
      : (level, message) => sdkLog(session, level, TARGET, message)
    this.broadcastCatalog = new BroadcastCatalog(session, namespace, {
      onLog: options.onLog,
      keys: options.keys
    })
    this.unlistenCatalog = this.broadcastCatalog.listen({
      onCatalog: (text) => this.applyCatalog(text),
      onPublisherAbsent: () => {
        this.catalogError = undefined
        this.applySources([])
      },
      onDecryptionError: (reason) => this.onDecryptionError(reason)
    })
    this.broadcastCatalog.start().catch((error: unknown) => this.log('error', `catalog: ${getErrorMessage(error)}`))
  }

  get sources(): ReadonlyMap<string, SourceView> {
    return this.views
  }

  /// Owned by the broadcast: `dispose` closes it, so do not close it yourself.
  get catalog(): BroadcastCatalog {
    return this.broadcastCatalog
  }

  /// Tells `onSourceAdd` of every source there is before returning. Returns
  /// the function that removes the listener.
  listen(listener: RemoteBroadcastListener): () => void {
    this.listeners.add(listener)
    for (const view of this.views.values()) {
      callPage(() => listener.onSourceAdd?.(view))
    }
    for (const reason of this.broadcastCatalog.unresolvedDecryptionErrors()) {
      callPage(() => listener.onDecryptionError?.(reason))
    }
    const catalogError = this.catalogError
    if (catalogError) {
      callPage(() => listener.onCatalogError?.(catalogError))
    }
    return () => this.listeners.delete(listener)
  }

  /// Disposes of the views and unsubscribes the catalog. The session stays open.
  async dispose(): Promise<void> {
    this.disposed = true
    this.unlistenCatalog()
    this.catalogError = undefined
    const views = [...this.views.values()]
    this.views.clear()
    await Promise.all(views.map((view) => view.dispose()))
    await this.broadcastCatalog.close()
  }

  private applyCatalog(text: string): void {
    let catalog: unknown
    try {
      catalog = parseCatalog(text)
    } catch (error) {
      this.log('warn', `catalog ignored: ${getErrorMessage(error)}`)
      // `parseCatalog` throws only `Error`s.
      const refusal = error as Error
      this.catalogError = refusal
      callEach(this.listeners, (listener) => listener.onCatalogError?.(refusal))
      return
    }
    this.catalogError = undefined
    this.applySources(
      catalogSources(
        extractCatalogTracks(catalog, 'video'),
        extractCatalogTracks(catalog, 'audio'),
        extractCatalogTracks(catalog, 'mediatimeline')
      )
    )
  }

  private applySources(sources: CatalogSource[]): void {
    if (this.disposed) {
      return
    }
    const listed = new Map(sources.map((source) => [source.name, source]))
    for (const [name, view] of this.views) {
      if (!listed.has(name)) {
        this.views.delete(name)
        view.dispose().catch((error: unknown) => this.log('error', `source ${name}: ${getErrorMessage(error)}`))
        callEach(this.listeners, (listener) => listener.onSourceRemove?.(view))
      }
    }
    for (const source of sources) {
      const existing = this.views.get(source.name)
      if (existing) {
        existing.update(source)
        continue
      }
      const view = new View(source, this.log, this.options, (level) => this.audioLevel(view, level))
      this.views.set(source.name, view)
      view.player
        .start(this.session, this.namespace, this.catalog)
        .catch((error: unknown) => this.log('error', `source ${source.name}: ${getErrorMessage(error)}`))
      callEach(this.listeners, (listener) => listener.onSourceAdd?.(view))
    }
  }

  private audioLevel(view: View, level: AudioLevel): void {
    callEach(this.listeners, (listener) => listener.onAudioLevel?.(view, level))
  }

  private onDecryptionError(reason: CatalogDecryptionError): void {
    callEach(this.listeners, (listener) => listener.onDecryptionError?.(reason))
  }
}

class View implements SourceView {
  readonly element = document.createElement('div')
  readonly player: LivePlayer
  readonly name: string
  label: string
  state: SourceViewState
  private readonly listeners = new Set<SourceViewListener>()
  private listed: { video: boolean; audio: boolean }
  private videoEnabled = true
  private shown = true
  private readonly visibility: IntersectionObserver | undefined
  private videoSizeCheckedAtMs = Number.NEGATIVE_INFINITY

  constructor(
    source: CatalogSource,
    log: (level: PlayerLogLevel, message: string) => void,
    options: RemoteBroadcastOptions,
    onAudioLevel: (level: AudioLevel) => void
  ) {
    this.name = source.name
    this.label = source.label
    this.listed = { video: source.video !== undefined, audio: source.audio !== undefined }
    this.state = { video: this.listed.video ? 'waiting' : 'off', audio: this.listed.audio ? 'playing' : 'off' }
    this.element.className = 'moq-source'
    this.element.dataset.source = source.name
    this.player = new LivePlayer({
      container: this.element,
      source: liveSource(source),
      audioContext: options.audioContext,
      keepLiveWhileReviewing: options.keepLiveWhileReviewing,
      deliveryTimeoutMs: options.deliveryTimeoutMs,
      groupOrder: options.groupOrder,
      keys: options.keys,
      callbacks: {
        onStateChange: () => {
          callEach(this.listeners, (listener) => listener.onPlayerChange?.(this))
        },
        onLiveFrame: () => this.framePresented(),
        onLog: log,
        onAudioLevel
      }
    })
    this.showState()
    if (options.pauseHiddenVideo ?? true) {
      this.shown = false
      void this.player.setVideoEnabled(false)
      // A busy page gets several entries in one call, oldest first.
      this.visibility = new IntersectionObserver(
        (entries) => void this.setShown(entries[entries.length - 1].isIntersecting)
      )
      this.visibility.observe(this.element)
    }
  }

  listen(listener: SourceViewListener): () => void {
    this.listeners.add(listener)
    return () => this.listeners.delete(listener)
  }

  setVolume(volume: number): void {
    this.player.setVolume(volume)
  }

  stats(): LivePlayerStats {
    return this.player.stats()
  }

  playingAudioLevel(): AudioLevel | undefined {
    return this.player.playingAudioLevel()
  }

  async setVideoEnabled(enabled: boolean): Promise<void> {
    this.videoEnabled = enabled
    this.refresh()
    await this.player.setVideoEnabled(enabled && this.shown)
  }

  private async setShown(shown: boolean): Promise<void> {
    if (shown === this.shown) {
      return
    }
    this.shown = shown
    if (shown && this.state.video === 'playing') {
      this.setState({ ...this.state, video: 'waiting' })
    }
    await this.player.setVideoEnabled(this.videoEnabled && shown)
  }

  update(source: CatalogSource): void {
    this.label = source.label
    this.listed = { video: source.video !== undefined, audio: source.audio !== undefined }
    this.refresh()
  }

  async dispose(): Promise<void> {
    this.listeners.clear()
    this.visibility?.disconnect()
    this.element.remove()
    await this.player.dispose()
  }

  private refresh(): void {
    const videoOn = this.listed.video && this.videoEnabled
    const video = !videoOn ? 'off' : this.state.video === 'off' ? 'waiting' : this.state.video
    this.setState({ ...this.state, video, audio: this.listed.audio ? 'playing' : 'off' })
  }

  private framePresented(): void {
    const nowMs = performance.now()
    if (this.state.video === 'playing' && nowMs - this.videoSizeCheckedAtMs < VIDEO_SIZE_CHECK_MS) {
      return
    }
    this.videoSizeCheckedAtMs = nowMs
    if (this.state.video === 'off') {
      return
    }
    const videoSize = this.player.stats().frameSize ?? this.state.videoSize
    const sameSize =
      videoSize?.width === this.state.videoSize?.width && videoSize?.height === this.state.videoSize?.height
    if (this.state.video === 'playing' && sameSize) {
      return
    }
    this.setState({ ...this.state, video: 'playing', videoSize })
  }

  private setState(state: SourceViewState): void {
    const changed =
      state.video !== this.state.video ||
      state.audio !== this.state.audio ||
      state.videoSize?.width !== this.state.videoSize?.width ||
      state.videoSize?.height !== this.state.videoSize?.height
    this.state = state
    if (!changed) {
      return
    }
    this.showState()
    callEach(this.listeners, (listener) => listener.onChange?.(this))
  }

  private showState(): void {
    this.element.dataset.video = this.state.video
    this.element.dataset.audio = this.state.audio
  }
}

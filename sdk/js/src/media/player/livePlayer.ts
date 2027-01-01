import { forwardSdkLog } from '../../core/log'
import { RequestError, RequestErrorCode } from '../../core/requestError'
import { type PlayerStatsSample, registerPlayerStats } from '../../core/telemetry'
import type { MoqLocation, MoqSession, PublishDone, ReceivedObject } from '../../core/session'
import { audioDecoderConfig } from '../internal/decoders/audioDecoderConfig'
import { callPage } from '../internal/callPage'
import { monotonicUnixMicros } from '../internal/clock'
import { OBJECT_STATUS_END_OF_GROUP } from '../internal/groupOrderGate'
import { fragmentCaptureMicros, mediaTimescale } from '../internal/fmp4'
import { type AudioLevel, TIMESTAMP_ID, readLocHeader } from '../internal/loc'
import { isAtOrBefore } from '../internal/location'
import { AddedAudioTrack, type AddedAudioTrackListener } from './addedAudioTrack'
import { AddedTextTrack, type AddedTextTrackListener } from './addedTextTrack'
import { playableVideoTracks } from './playableVideoTracks'
import { AdaptiveBitrate, type LatencyTolerance, bitrateLadder, renditionAboveHeight } from './adaptiveBitrate'
import type { MseTrackSource } from '../internal/mseSink'
import type { BufferPolicy } from './jitterBuffer'
import type { AudioVideoSync, CatchUp, LateSamples } from './livePlayout'
import type { LivePictureKind } from './livePictureSink'
import { BroadcastCatalog, PUBLISHER_RETRY_MS } from './broadcastCatalog'
import { type DeliveryObserver, UNOBSERVED_DELIVERIES } from './deliveryObserver'
import { CmafLive, cmafSource } from './cmafLive'
import { CmafReview } from './cmafReview'
import { type LiveStats, LocLive, formatSyncOffset } from './locLive'
import { LocReview } from './locReview'
import { PictureStage } from './pictureStage'
import { PresentedVideoFrames } from './presentedVideoFrames'
import { type GroupLink, type GroupMember, registerGroupMember } from './groupMember'
import { ReviewClock } from './reviewClock'
import { ReviewGroupStore } from './reviewGroupStore'
import {
  type ReviewFetchWindow,
  type ReviewHost,
  ReviewSession,
  type ReviewWindow,
  type ReviewWindowResult,
  reviewWindowBytes
} from './reviewSession'
import type { GroupMark } from './rewind'
import { type SeekAxis, SeekTimeline } from './seekTimeline'
import { StallWatch } from './stallWatch'
import { TextTracks } from './textTrack'
import type { PlayerLogLevel, MediaKind, Packaging, PlayedTrack, TrackContext } from './trackContext'
import { type TrackSubscription, TrackSubscriptions } from './trackSubscriptions'
import { VideoSwitcher } from './videoSwitcher'
import { type StatusState, getErrorMessage } from '../internal/status'
import { type KeyRing, validateKeyRing } from '../keyRing'
import {
  CATALOG_TRACK_NAME,
  type LiveSource,
  type MediaCatalogTrack,
  catalogTrackNamespace,
  catalogTrackNamespacePath,
  extractCatalogTracks,
  mediaTimelineOf,
  sourceTracks,
  namedTrack
} from '../catalog'
import { parseCatalog } from '../../../pkg/moqt'

const MICROS_PER_SECOND = 1_000_000
const REVIEW_PLAYHEAD_STEP_US = 1_000_000
const ADAPT_INTERVAL_MS = 500
const PROGRESS_NOTIFY_INTERVAL_MS = 200

export type { Packaging } from './trackContext'

/// What a callback throws is reported with `reportError`, as an exception of
/// an event listener is, and the player goes on as if it had returned.
export type LivePlayerCallbacks = {
  onStateChange?(): void
  onLiveFrame?(): void
  onLog?(level: PlayerLogLevel, message: string): void
  /// Called with the LOC Audio Level (draft-ietf-moq-loc-04 §2.3.3.2) of each
  /// live LOC audio object that carries one.
  onAudioLevel?(level: AudioLevel): void
}

const DEFAULT_DELIVERY_TIMEOUT_MS = 2_000

export type LivePlayerOptions = {
  container: HTMLElement
  callbacks?: LivePlayerCallbacks
  deliveryObserver?: DeliveryObserver
  /// Decrypts the catalog and every subscribed track with these keys; requires
  /// MoQT draft-18. Pass the same keys to a shared `BroadcastCatalog`.
  keys?: KeyRing
  livePicture?: LivePictureKind
  /// Keep live subscriptions and decoding running during review so `goLive()` switches immediately.
  keepLiveWhileReviewing?: boolean
  /// `DELIVERY TIMEOUT` in ms for selected video/audio, timeline, and `addAudioTrack` subscriptions (default `2000`; `null` disables timeout-based resets).
  /// Measured from relay receipt; on expiry the relay stops sending that subgroup. Never applied to catalog, captions, or `addTextTrack`. Throws `RangeError` unless `null` or an integer from 1 to 4294967295.
  deliveryTimeoutMs?: number | null
  /// `Group Order` for the same `SUBSCRIBE`s: `'ascending'` (default; older groups first, delay grows on congestion) or `'descending'` (newest first, older groups arrive late or drop with `deliveryTimeoutMs`).
  groupOrder?: 'ascending' | 'descending'
  /// Restrict playback to a single catalog source; otherwise every video and audio track is selectable.
  source?: LiveSource
  /// Shared `AudioContext` for LOC audio, live and review (ignored for CMAF). The caller owns it, resumes it after a user gesture, and the player only disconnects its nodes (never suspends or closes it). Players in one `PlaybackGroup` must not be given different ones; one given none plays through the one the others were given.
  audioContext?: AudioContext
  /// Tolerance before ABR steps down on lag (`'low'` default; use `'high'` for screen shares). See `setLatencyTolerance`.
  latencyTolerance?: LatencyTolerance
  /// How live LOC video is timed against the audio (`'synced'` default; `'independent'` shows each frame as soon as it is decoded, for games and remote control). See `setAudioVideoSync`.
  audioVideoSync?: AudioVideoSync
}

/// What a `PlayerStatus` reports, as a `key` and the values its text is made of,
/// for a page that words the status itself.
export type PlayerStatusDetail =
  | { key: 'catalogNotLoaded' }
  /// `returning`: the publisher ended its tracks with PUBLISH_DONE.
  | { key: 'waitingForPublisher'; returning: boolean }
  | { key: 'catalogError'; message: string }
  | { key: 'mediaTimelineNotLoaded' }
  | { key: 'mediaTimelineLoaded' }
  | { key: 'mediaTimelineError'; message: string }
  /// `source`: `given` is the `LiveTracks` the page passed.
  | { key: 'tracksLoaded'; source: 'catalog' | 'given'; videoTracks: number; audioTracks: number }
  | { key: 'playbackIdle' }
  | { key: 'playing'; trackName: string }
  | { key: 'reviewing' }
  | { key: 'outOfRange' }
  | { key: 'ended' }
  /// The publisher ended `trackName` with PUBLISH_DONE; `reason` is its Reason Phrase, empty when none.
  | { key: 'publisherEnded'; trackName: string; reason: string }
  | { key: 'live' }
  /// `syncOffsetMs`: A/V sync offset of the review playout, undefined until measured.
  | { key: 'rewound'; behindSeconds: number; syncOffsetMs: number | undefined }
  | { key: 'vod'; syncOffsetMs: number | undefined }
  | { key: 'rewindUnavailable'; reason: 'nothingBuffered' | 'noVideoCodec' | 'noInitSegment' }
  | { key: 'rewindFailed'; message: string }

/// `text` is the English wording of the detail, and `state` its kind for styling.
export type PlayerStatus = PlayerStatusDetail & { text: string; state: StatusState }

/// The LOC tracks of a publisher that announces no catalog; at least one
/// video or audio track.
export type LiveTracks = { video?: MediaCatalogTrack[]; audio?: MediaCatalogTrack[] }

export type LivePlayerState = {
  started: boolean
  videoTracks: MediaCatalogTrack[]
  audioTracks: MediaCatalogTrack[]
  selectedVideoTrack: string
  selectedAudioTrack: string
  adaptiveVideo: boolean
  cmafAvailable: boolean
  packaging: Packaging
  mode: 'live' | 'review'
  /// False for a broadcast none of whose tracks is live (draft-ietf-moq-msf-02
  /// §5.2.8), which plays as VOD.
  isLive: boolean
  /// Set once VOD playback has reached the end, which pauses it.
  ended: boolean
  /// False while the position of the player's `PlaybackGroup` lies outside
  /// what the player can play; the player then fetches nothing.
  inRange: boolean
  paused: boolean
  stalled: boolean
  playbackRate: number
  playbackRateAdjustable: boolean
  catalogStatus: PlayerStatus
  /// `mediaTimelineNotLoaded`, `mediaTimelineLoaded` or `mediaTimelineError`.
  /// A broadcast that is not live cannot play without its media timeline; after
  /// an error, `stop` and `start` the player to try again. A live broadcast plays
  /// on, and one whose catalog lists no media timeline stays `mediaTimelineNotLoaded`.
  mediaTimelineStatus: PlayerStatus
  playbackStatus: PlayerStatus
  rewindStatus: PlayerStatus
  seek: SeekAxis & {
    anchorSeconds: number | undefined
    playheadSeconds: number | undefined
    /// The capture time of the review frame on screen; undefined while the
    /// frame of a seek is still being fetched, and outside a review.
    shownSeconds: number | undefined
  }
  delivery: {
    liveVideoDeliveryId: bigint | undefined
    liveAudioDeliveryId: bigint | undefined
    mediaTimelineTrackName: string | undefined
    reviewFetchWindows: ReviewFetchWindow[]
  }
}

/// Live objects received since the player started or its publisher last left; `audioObjects` counts LOC audio only.
export type LivePlayerStats = LiveStats & { videoObjects: number; audioObjects: number }

export class LivePlayer {
  private readonly context: TrackContext
  private readonly callbacks: LivePlayerCallbacks
  private readonly keepLiveWhileReviewing: boolean
  private readonly source: LiveSource | undefined
  private readonly keys: KeyRing | undefined
  private readonly textTracks: TextTracks
  private readonly addedTracks = new Set<AddedAudioTrack | AddedTextTrack>()
  private catalog: { catalog: BroadcastCatalog; owned: boolean; unlisten: () => void } | undefined
  private readonly subscriptions: TrackSubscriptions
  private readonly timeline = new SeekTimeline()
  private readonly stage: PictureStage
  private readonly container: HTMLElement
  private readonly resizeObserver: ResizeObserver
  private readonly locLive: LocLive
  private readonly presentedFrames = new PresentedVideoFrames()
  private readonly cmafLive = new CmafLive()
  private readonly reviewClock = new ReviewClock()
  private readonly locReview: LocReview
  private readonly cmafReview = new CmafReview()
  private readonly stallWatch: StallWatch
  private readonly reviewHost: ReviewHost
  private readonly reviewGroups = new ReviewGroupStore<ReviewWindowResult>(reviewWindowBytes)
  private awaitingLiveFrame = false
  private tracks: Record<MediaKind, MediaCatalogTrack[]> = { video: [], audio: [] }
  private cmafTracks: MediaCatalogTrack[] = []
  private selected: Record<MediaKind, string> = { video: '', audio: '' }
  private readonly failedKinds = new Set<MediaKind>()
  private packaging: Packaging = 'loc'
  private review: ReviewSession | undefined
  private group: GroupLink | undefined
  private started = false
  private disposed = false
  private readonly unregisterStats: () => void
  private givenTracks: LiveTracks | undefined
  private watchGeneration = 0
  private publisherWaitGeneration: number | undefined
  private trackChanges: Promise<void> = Promise.resolve()
  private paused = false
  private steppingFrame = false
  private ended = false
  private volume = 1
  private playbackRate = 1
  private videoObjectCount = 0
  private audioObjectCount = 0
  private progressNotifiedAt = Number.NEGATIVE_INFINITY
  private newestVideoGroup: bigint | undefined
  /// Unsubscribes the media timeline `timeline` follows.
  private unsubscribeMediaTimeline: (() => Promise<void>) | undefined
  private readonly videoSwitcher: VideoSwitcher
  private readonly adaptiveBitrate = new AdaptiveBitrate()
  private adaptiveVideo = true
  private videoEnabled = true
  private nextAdaptAtMs = 0
  private pictureHeightPx: number | undefined
  private catalogStatus = playerStatus({ key: 'catalogNotLoaded' })
  private mediaTimelineStatus = playerStatus({ key: 'mediaTimelineNotLoaded' })
  private playbackStatus = playerStatus({ key: 'playbackIdle' })
  private rewindStatus = playerStatus({ key: 'live' })

  constructor(options: LivePlayerOptions) {
    this.callbacks = options.callbacks ?? {}
    this.keepLiveWhileReviewing = options.keepLiveWhileReviewing ?? false
    this.source = options.source
    this.keys = options.keys
    this.context = {
      session: undefined,
      namespace: [],
      observer: options.deliveryObserver ?? UNOBSERVED_DELIVERIES,
      log: (level, message) => {
        forwardSdkLog(this.context.session, level, 'moq-wasm::media::live_player', message)
        callPage(() => this.callbacks.onLog?.(level, message))
      }
    }
    this.textTracks = new TextTracks(this.context)
    this.subscriptions = new TrackSubscriptions(
      this.context,
      (kind, done, leading) => this.publisherEnded(kind, done, leading),
      {
        deliveryTimeoutMs:
          options.deliveryTimeoutMs === null ? undefined : (options.deliveryTimeoutMs ?? DEFAULT_DELIVERY_TIMEOUT_MS),
        groupOrder: options.groupOrder
      },
      (subscription, groupId) => this.groupReset(subscription, groupId)
    )
    this.videoSwitcher = new VideoSwitcher({
      subscriptions: this.subscriptions,
      play: (trackName, groupId, object) => this.handleLocObject('video', trackName, groupId, object),
      handedOver: (next, start) => {
        this.adaptiveBitrate.restart(monotonicUnixMicros() / 1_000)
        this.locLive.configureTrack('video', next.track)
        if (!start.aligned) {
          this.timeline.groups.reset()
        }
      },
      incomingEnded: () => {
        this.abandonVideoSwitch()
        this.changed()
      },
      log: (level, message) => this.context.log(level, message)
    })
    this.stallWatch = new StallWatch(() => this.changed())
    if (options.latencyTolerance !== undefined) {
      this.adaptiveBitrate.setLatencyTolerance(options.latencyTolerance)
    }
    this.stage = new PictureStage(options.container, () => !this.disposed && !this.paused && !this.review)
    this.container = options.container
    this.resizeObserver = new ResizeObserver(() => this.pictureResized())
    this.resizeObserver.observe(options.container)
    this.locLive = new LocLive(
      this.stage.liveVideo,
      this.stage.liveCanvas,
      options.livePicture,
      {
        onPresented: (picture) => this.notePresentedFrame(picture),
        onFrameShown: (ids, captureMicros) => {
          if (this.awaitingLiveFrame) {
            this.awaitingLiveFrame = false
            this.stage.show(this.livePicture())
          }
          const deliveryId = this.subscriptions.get('video')?.deliveryId
          if (ids && deliveryId !== undefined) {
            this.context.observer.setPlayhead({ kind: 'subscribe', deliveryId, ...ids, captureMicros })
          }
          callPage(() => this.callbacks.onLiveFrame?.())
        },
        onKeyFrameNeeded: (groupId) => this.requestGroupAfterCut(groupId)
      },
      () => this.context.session,
      options.audioContext
    )
    if (options.audioVideoSync !== undefined) {
      this.locLive.setAudioVideoSync(options.audioVideoSync)
    }
    this.unregisterStats = registerPlayerStats(() => this.statsSample())
    this.reviewClock.usePageContext(options.audioContext)
    this.locReview = new LocReview(
      this.stage.reviewCanvas,
      {
        onFrameShown: (captureMicros, playhead) => {
          if (playhead) {
            this.context.observer.setPlayhead(playhead)
          }
          this.stage.show(this.locReview.canvas)
          this.notePresentedFrame(this.locReview.canvas)
          this.noteReviewFrameShown(captureMicros)
        },
        onSoundPlayed: (captureMicros) => this.advanceReviewPlayhead(captureMicros),
        onClockStarted: () => this.startCmafReview(),
        onLog: this.context.log
      },
      this.reviewClock
    )
    this.reviewHost = {
      playedTrack: (kind) => this.playedTrack(kind),
      playWindow: (window, session) => this.playReviewWindow(window, session),
      reachedEnd: (session, throughMicros) => void this.endPlayback(session, throughMicros),
      caughtUp: (session, throughMicros) => this.finishLiveReview(session, throughMicros),
      windowStarted: () => this.renderReviewStatus(),
      windowsEnded: () => this.locReview.playout.releaseClock(),
      paused: () => this.paused,
      fastForwardDrained: () => this.playbackRateAdjustable() && this.playbackRate > 1 && this.cmafReview.drained(),
      observeLiveGroup: (groupId) => this.observeLiveGroup(groupId),
      resumeLiveForward: () => this.resumeLiveForward(),
      goLive: () => this.endReview(true),
      seek: (captureMicros) => (this.group ? this.group.placeAgain() : this.seekAlone(captureMicros)),
      failed: (description) => {
        this.stallWatch.clear()
        this.setRewindStatus({ key: 'rewindFailed', message: description })
      }
    }
    this.stage.show(this.locLive.picture.element)
    for (const video of this.stage.videos()) {
      this.watchPresentedFrames(video)
    }
    registerGroupMember(this, this.groupMember(options.audioContext))
  }

  get state(): LivePlayerState {
    const axis = this.timeline.axis()
    const review = this.review
    return {
      started: this.started,
      videoTracks: this.tracks.video,
      audioTracks: this.tracks.audio,
      selectedVideoTrack: this.selected.video,
      selectedAudioTrack: this.selected.audio,
      adaptiveVideo: this.adaptiveVideo,
      cmafAvailable: this.cmafTracks.length > 0,
      packaging: this.packaging,
      mode: review ? 'review' : 'live',
      isLive: this.timeline.live,
      ended: this.ended,
      inRange: this.review?.inRange ?? true,
      paused: this.paused,
      stalled: this.stallWatch.stalled,
      playbackRate: this.playbackRate,
      playbackRateAdjustable: this.playbackRateAdjustable(),
      catalogStatus: this.catalogStatus,
      mediaTimelineStatus: this.mediaTimelineStatus,
      playbackStatus: this.playbackStatus,
      rewindStatus: this.rewindStatus,
      seek: {
        ...axis,
        anchorSeconds: review && review.anchorMicros / MICROS_PER_SECOND,
        playheadSeconds: review && review.playheadMicros / MICROS_PER_SECOND,
        shownSeconds: review?.shownMicros === undefined ? undefined : review.shownMicros / MICROS_PER_SECOND
      },
      delivery: {
        liveVideoDeliveryId: this.subscriptions.get('video')?.deliveryId,
        liveAudioDeliveryId: this.subscriptions.get('audio')?.deliveryId,
        mediaTimelineTrackName: this.timeline.mediaTimelineTrackName,
        reviewFetchWindows: review?.fetchWindows ?? []
      }
    }
  }

  stats(): LivePlayerStats {
    return { ...this.liveStats(), videoObjects: this.videoObjectCount, audioObjects: this.audioObjectCount }
  }

  /// The LOC Audio Level (draft-ietf-moq-loc-04 §2.3.3.2) of the audio object
  /// playing at the current position, live or in review; `undefined` when
  /// paused, when no audio plays, when the object carries no Audio Level, or
  /// once the sound has passed. `undefined` for CMAF packaging, which carries
  /// no LOC Audio Level. The level is what the publisher measured, so the
  /// player's output volume does not change it.
  playingAudioLevel(): AudioLevel | undefined {
    if (this.paused || this.packaging !== 'loc') {
      return undefined
    }
    if (this.review) {
      return this.locReview.playout.playingAudioLevel()
    }
    return this.locLive.playout.playingAudioLevel()
  }

  private liveStats(): LiveStats {
    const videoShown = this.videoEnabled && this.playedTrack('video') !== undefined
    return {
      ...this.locLive.stats(),
      videoFramesPerSecond: videoShown ? this.presentedFrames.framesPerSecond(performance.now()) : undefined
    }
  }

  private statsSample(): PlayerStatsSample | undefined {
    if (!this.started) {
      return undefined
    }
    return {
      session: this.context.session,
      trackNamespace: this.context.namespace.join('/'),
      mediaSource: this.source?.video,
      values: this.liveStats()
    }
  }

  /// Milliseconds from the start of a broadcast that is not live to the
  /// position `captureMicros`. `undefined` while live: a live media timeline
  /// does not say when the broadcast started.
  elapsedMsAt(captureMicros: number): number | undefined {
    return this.timeline.live ? undefined : this.timeline.media.elapsedMsAt(captureMicros)
  }

  /// The session stays the caller's to close.
  /// Tracks given by the page replace the catalog: nothing is subscribed for
  /// them but the tracks themselves, and they never change. A
  /// `BroadcastCatalog` replaces `session` and `namespace` with its own, is
  /// shared with its other listeners, and stays open after `stop`; without
  /// tracks or a catalog the player subscribes the catalog itself.
  /// Resolves once the tracks are subscribed or, when nobody publishes the
  /// namespace yet, once the player has started waiting for the publisher.
  /// Rejects given tracks that list neither a video nor an audio track.
  /// A failed media timeline does not reject and is reported in `state.mediaTimelineStatus`.
  async start(session: MoqSession, namespace: string[], tracks?: LiveTracks | BroadcastCatalog): Promise<void> {
    if (this.disposed) {
      throw new Error('the player is disposed')
    }
    if (!(tracks instanceof BroadcastCatalog) && tracks && !tracks.video?.length && !tracks.audio?.length) {
      throw new Error('the given tracks list no video or audio track')
    }
    const shared = tracks instanceof BroadcastCatalog ? tracks : undefined
    const given = tracks instanceof BroadcastCatalog ? undefined : tracks
    if (shared) {
      session = shared.session
      namespace = shared.namespace
    }
    validateKeyRing(session, this.keys)
    const catalog = given
      ? undefined
      : (shared ??
        new BroadcastCatalog(session, namespace, {
          deliveryObserver: this.context.observer,
          onLog: this.context.log,
          keys: this.keys
        }))
    let generation = 0
    await this.queueTrackChange(async () => {
      this.context.session = session
      this.context.namespace = namespace
      this.context.keys = this.keys
      this.givenTracks = given
      this.started = true
      this.watchGeneration += 1
      generation = this.watchGeneration
      if (catalog) {
        this.listenTo(catalog, !shared)
      }
      this.changed()
    })
    if (given) {
      if (!(await this.followGivenTracks(given, generation))) {
        void this.waitForPublisher(generation)
      }
      return
    }
    if (catalog && this.catalog?.catalog === catalog) {
      await catalog.start()
    }
  }

  /// Sends no SUBSCRIBE once called, but waits for the answer to one already
  /// sent. Resolves even when an UNSUBSCRIBE fails, which is logged, so the
  /// caller can go on to close the session.
  stop(): Promise<void> {
    this.started = false
    return this.queueTrackChange(() => this.stopWatching())
  }

  /// Stops the watch and releases the decoder workers, the audio contexts and
  /// the pictures in the container, for a page that creates a player per
  /// broadcast it shows. A player in a `PlaybackGroup` leaves it.
  /// The player cannot start again.
  dispose(): Promise<void> {
    this.disposed = true
    this.started = false
    this.unregisterStats()
    return this.queueTrackChange(async () => {
      await this.stopWatching()
      this.group?.leave()
      this.resizeObserver.disconnect()
      this.locLive.dispose()
      this.reviewClock.close()
      this.stage.remove()
    })
  }

  private listenTo(catalog: BroadcastCatalog, owned: boolean): void {
    const unlisten = catalog.listen({
      onCatalog: (text) => void this.queueTrackChange(() => this.applyCatalog(text)),
      onPublisherAbsent: (done) =>
        void this.queueTrackChange(async () => {
          if (!this.started) {
            return
          }
          await (done
            ? this.forgetPublisher(true, publisherEnded(CATALOG_TRACK_NAME, done))
            : this.forgetPublisher(false, { key: 'playbackIdle' }))
        }),
      onDecryptionError: (reason) =>
        void this.queueTrackChange(async () => {
          if (!this.started) {
            return
          }
          const message = `the catalog cannot be decrypted (${reason})`
          this.catalogStatus = playerStatus({ key: 'catalogError', message })
          this.changed()
          this.context.log('error', `catalog: ${message}`)
        })
    })
    this.catalog = { catalog, owned, unlisten }
  }

  private async followGivenTracks(tracks: LiveTracks, generation: number): Promise<boolean> {
    try {
      return await this.queueTrackChange(async () => {
        if (generation !== this.watchGeneration) {
          return true
        }
        const outcome = await this.applyGivenTracks(tracks)
        if (outcome === 'absent') {
          await this.forgetPublisher(false, { key: 'playbackIdle' })
          return false
        }
        return outcome === 'done'
      })
    } catch (error) {
      if (!isTrackDoesNotExist(error)) {
        throw error
      }
      return await this.queueTrackChange(async () => {
        if (generation !== this.watchGeneration) {
          return true
        }
        await this.forgetPublisher(false, { key: 'playbackIdle' })
        return false
      })
    }
  }

  private async waitForPublisher(generation: number): Promise<void> {
    if (this.publisherWaitGeneration === generation) {
      return
    }
    this.publisherWaitGeneration = generation
    try {
      for (;;) {
        await new Promise((resolve) => setTimeout(resolve, PUBLISHER_RETRY_MS))
        if (generation !== this.watchGeneration) {
          return
        }
        const tracks = this.givenTracks
        if (!tracks) {
          return
        }
        try {
          if (await this.followGivenTracks(tracks, generation)) {
            return
          }
        } catch (error) {
          this.context.log('error', `waiting for the publisher: ${getErrorMessage(error)}`)
          return
        }
      }
    } finally {
      if (this.publisherWaitGeneration === generation) {
        this.publisherWaitGeneration = undefined
      }
    }
  }

  private async publisherLeft(ended: PlayerStatusDetail): Promise<void> {
    const generation = this.watchGeneration
    await this.queueTrackChange(async () => {
      if (generation === this.watchGeneration) {
        await this.forgetPublisher(true, ended)
      }
    })
    void this.waitForPublisher(generation)
  }

  private async stopWatching(): Promise<void> {
    this.started = false
    this.watchGeneration += 1
    const catalog = this.catalog
    this.catalog = undefined
    catalog?.unlisten()
    if (catalog?.owned) {
      await catalog.catalog.close()
    }
    await this.forgetPublisher(undefined, { key: 'playbackIdle' })
  }

  private async forgetPublisher(returning: boolean | undefined, playback: PlayerStatusDetail): Promise<void> {
    const unsubscribing = this.subscriptions.unsubscribeAll()
    this.timeline.reset()
    this.reviewGroups.clear()
    this.endReview()
    this.cmafLive.close()
    this.locLive.reset()
    this.presentedFrames.reset()
    this.stallWatch.clear()
    this.awaitingLiveFrame = false
    this.stage.show(this.locLive.picture.element)
    this.abandonVideoSwitch()
    await unsubscribing
    this.newestVideoGroup = undefined
    await this.textTracks.unsubscribeAll()
    this.tracks = { video: [], audio: [] }
    await Promise.all([...this.addedTracks].map((added) => added.close()))
    this.cmafTracks = []
    this.selected = { video: '', audio: '' }
    this.videoObjectCount = 0
    this.audioObjectCount = 0
    this.catalogStatus = playerStatus(
      returning === undefined ? { key: 'catalogNotLoaded' } : { key: 'waitingForPublisher', returning }
    )
    this.mediaTimelineStatus = playerStatus({ key: 'mediaTimelineNotLoaded' })
    this.playbackStatus = playerStatus(playback)
    this.changed()
  }

  /// A track picked by hand ends the automatic choice of the rendition.
  selectVideoTrack(name: string): Promise<void> {
    this.adaptiveVideo = false
    return this.selectTrack('video', name)
  }

  /// See *Automatic quality* in docs/architecture/browser-examples/live-player.md.
  setAdaptiveVideo(enabled: boolean): void {
    this.adaptiveVideo = enabled
    this.adaptiveBitrate.restart(monotonicUnixMicros() / 1_000)
    this.changed()
  }

  /// How much more the live video may lag behind its capture than it did
  /// at its best before the automatic quality steps down: `'low'` (400 ms),
  /// `'high'` (2 s), or milliseconds, `Infinity` for never. Throws a RangeError
  /// for a negative number or NaN. The same tolerance applies to how far the
  /// video decoder is behind while its queue grows.
  setLatencyTolerance(tolerance: LatencyTolerance): void {
    this.adaptiveBitrate.setLatencyTolerance(tolerance)
  }

  /// Sets `deliveryTimeoutMs` (`null` sends none) and subscribes the selected
  /// video and audio again with it, so the picture restarts from the start of
  /// a group and a review goes back to live. The media timeline and the tracks
  /// added with `addAudioTrack` keep the timeout they were subscribed with.
  /// Throws a `RangeError` unless `null` or an integer from 1 to 4294967295.
  setDeliveryTimeout(deliveryTimeoutMs: number | null): Promise<void> {
    const timeout = deliveryTimeoutMs ?? undefined
    if (timeout === this.subscriptions.delivery.deliveryTimeoutMs) {
      return Promise.resolve()
    }
    this.subscriptions.setDeliveryTimeout(timeout)
    return this.queueTrackChange(async () => {
      if (!this.started) {
        return
      }
      // Otherwise the rendition switched to can take over during the unsubscribe, with the old timeout.
      this.videoSwitcher.abandon()
      for (const kind of ['video', 'audio'] as const) {
        await this.subscriptions.unsubscribe(kind)
        try {
          await this.resubscribe(kind)
        } catch (error) {
          this.context.log('warn', `${kind} SUBSCRIBE failed: ${getErrorMessage(error)}`)
        }
      }
      await this.openLiveMse()
    })
  }

  selectAudioTrack(name: string): Promise<void> {
    return this.selectTrack('audio', name)
  }

  /// Plays another live LOC audio track of the catalog next to the selected
  /// one, on the same clock, without touching the selected one: it starts
  /// silent, and the page sets both volumes. It plays on behind a review.
  /// The player closes it when it stops or its publisher leaves. Rejects when
  /// the catalog does not list `name`, the player plays CMAF, the SUBSCRIBE
  /// is refused, or the player stops before it is answered.
  async addAudioTrack(name: string, listener: AddedAudioTrackListener = {}): Promise<AddedAudioTrack> {
    const track = this.tracks.audio.find((candidate) => candidate.name === name)
    if (!track) {
      throw new Error(`the catalog lists no audio track ${name}`)
    }
    if (this.packaging !== 'loc') {
      throw new Error('an added audio track plays on the LOC clock, and the player plays CMAF')
    }
    return this.keepAdded(name, (onClosed) =>
      AddedAudioTrack.open(
        this.context,
        this.locLive.playout,
        track,
        listener,
        onClosed,
        this.subscriptions.delivery.deliveryTimeoutMs
      )
    )
  }

  /// Delivers the objects of a text track in the catalog's namespace, such as
  /// captions, when the live LOC sound captured with them plays. The player
  /// closes it when it stops or its publisher leaves. Rejects when the player
  /// plays CMAF, the SUBSCRIBE is refused, or the player stops before it is
  /// answered.
  async addTextTrack(name: string, listener: AddedTextTrackListener): Promise<AddedTextTrack> {
    if (this.packaging !== 'loc') {
      throw new Error('an added text track follows the LOC clock, and the player plays CMAF')
    }
    return this.keepAdded(name, (onClosed) =>
      AddedTextTrack.open(this.context, this.locLive.playout, name, listener, onClosed)
    )
  }

  private async keepAdded<Added extends AddedAudioTrack | AddedTextTrack>(
    name: string,
    open: (onClosed: () => void) => Promise<Added>
  ): Promise<Added> {
    const tracks = this.tracks
    const added = await open(() => this.addedTracks.delete(added))
    if (this.tracks !== tracks) {
      await added.close()
      throw new Error(`the player stopped before ${name} was subscribed`)
    }
    this.addedTracks.add(added)
    return added
  }

  /// Unsubscribes the live video and leaves the audio playing, so a page that
  /// hides the picture lets the publisher stop sending it; enabling it again
  /// subscribes the video from its current group. Live CMAF plays its audio
  /// only with its video, so it falls silent as well.
  setVideoEnabled(enabled: boolean): Promise<void> {
    return this.queueTrackChange(async () => {
      if (enabled === this.videoEnabled) {
        return
      }
      this.videoEnabled = enabled
      if (!enabled) {
        this.presentedFrames.reset()
      }
      if (this.started) {
        await this.resubscribe('video')
        await this.openLiveMse()
      }
      if (!enabled) {
        this.stallWatch.clear()
      }
      this.changed()
    })
  }

  /// Sets the Subscriber Priority of the video (draft-14 §7.2), an integer
  /// from 0 to 255 that is 128 until set: among the tracks a session
  /// receives, the relay sends those of a lower value first. The audio stays
  /// at 32, the text tracks at 16 and the catalog at 0, so a video at 32 or
  /// less is level with or ahead of them: keep it above 32 on a link the
  /// videos can fill. Throws a `RangeError` for any other value.
  setVideoPriority(priority: number): void {
    if (!Number.isInteger(priority) || priority < 0 || priority > 255) {
      throw new RangeError(`video priority ${priority} is not an integer from 0 to 255`)
    }
    this.subscriptions.setVideoPriority(priority)
  }

  private selectTrack(kind: MediaKind, name: string): Promise<void> {
    return this.queueTrackChange(async () => {
      if (kind === 'video') {
        this.abandonVideoSwitch()
        if (await this.spliceVideo(name)) {
          return
        }
      }
      this.selected[kind] = name
      await this.resubscribe(kind)
      await this.openLiveMse()
    })
  }

  setPackaging(packaging: Packaging): Promise<void> {
    return this.queueTrackChange(async () => {
      if (packaging === this.packaging) {
        return
      }
      this.packaging = packaging
      this.changed()
      await this.resubscribe('video')
      await this.resubscribe('audio')
      if (this.packaging === 'cmaf') {
        await this.openLiveMse()
      } else {
        const previous = this.cmafLive.detach()
        this.stage.replace(this.locLive.picture.element, () => this.packaging === 'loc' && !this.review, previous)
      }
      this.context.log('info', `packaging switched to ${this.packaging}`)
    })
  }

  setBufferPolicy(policy: BufferPolicy): void {
    this.locLive.setBufferPolicy(policy)
  }

  setCatchUp(catchUp: CatchUp): void {
    this.locLive.playout.setCatchUp(catchUp)
  }

  setLateSamples(lateSamples: LateSamples): void {
    this.locLive.playout.setLateSamples(lateSamples)
  }

  /// For live LOC playback; `'synced'` by default. With `'independent'`,
  /// `setBufferPolicy`, `setCatchUp` and `setLateSamples` apply to the audio
  /// only, `LiveStats.syncOffsetMs` reports how far the sound trails, and the
  /// picture does not follow a `PlaybackGroup`'s clock. Switching to or from it
  /// restarts the live clock.
  setAudioVideoSync(audioVideoSync: AudioVideoSync): void {
    this.locLive.setAudioVideoSync(audioVideoSync)
  }

  /// Skips from the position on screen: the review playhead, the live frame
  /// shown last, or the live edge before a frame has been shown. From live, a
  /// skip back goes back that many seconds from the live edge; when the target
  /// is past the newest group's start and no live object has arrived past it
  /// (silence after an idle newest group), it lands at the newest closed
  /// group's start so the last buffered audio plays instead of going live, and
  /// further skips keep moving back from there. A skip back inside the data an
  /// active open newest group has received keeps normal skip semantics. A skip
  /// back stops at the oldest retained group, and a skip that reaches the live
  /// seek boundary keeps the pause. In a `PlaybackGroup`, skips the group.
  skip(seconds: number): void {
    if (this.group) {
      this.group.skip(seconds)
      return
    }
    const from = this.positionMicros()
    if (from === undefined) {
      return
    }
    let target = from + seconds * MICROS_PER_SECOND
    if (!this.review && this.timeline.live && seconds < 0) {
      target = this.timeline.skipBackFromLiveMicros(target)
    }
    this.seekAlone(this.timeline.clampToReplayableStart(target))
  }

  /// Steps a LOC review one video frame forward or back from the frame on screen, crossing into
  /// the neighboring group at a group's end. Frames are found by capture time, not frame rate.
  /// Does nothing past the newest closed group, before the oldest group, or while an earlier step
  /// is still looking up its frame.
  stepFrame(direction: 1 | -1): void {
    void this.stepFrameAlone(direction)
  }

  private async stepFrameAlone(direction: 1 | -1): Promise<void> {
    if (this.group || this.packaging === 'cmaf' || this.steppingFrame || (this.review && !this.review.inRange)) {
      return
    }
    // A paused live player has no review yet: the step starts from the live frame on screen.
    const shownMicros = this.review?.shownMicros ?? this.review?.anchorMicros ?? this.positionMicros()
    const here = shownMicros === undefined ? undefined : this.timeline.groups.resolveSeekTarget(shownMicros)
    if (shownMicros === undefined || !here) {
      return
    }
    if (!this.review) {
      // The open group at the live edge cannot be fetched, so its frames cannot be stepped through.
      if (direction > 0) {
        return
      }
      this.seekAlone(here.captureMicros)
    }
    const review = this.review
    if (!review) {
      return
    }
    this.steppingFrame = true
    try {
      const target = await review.steppedFrame(shownMicros, direction)
      if (target !== undefined && this.review === review) {
        this.seekAlone(target)
      }
    } finally {
      this.steppingFrame = false
    }
  }

  private positionMicros(): number | undefined {
    if (this.review) {
      return this.review.playheadMicros
    }
    const shown = this.locLive.shownCaptureMicros
    if (this.timeline.live) {
      return shown ?? this.timeline.groups.liveEdgeMicros
    }
    return shown ?? this.timeline.groups.latest?.captureMicros
  }

  /// In a live broadcast, a position at or past the live edge, including
  /// `Number.POSITIVE_INFINITY` to always go live, goes live. In VOD, a position
  /// past the end, including `Number.POSITIVE_INFINITY`, plays from the last
  /// group. In a live broadcast, a position at or past
  /// the start of the newest group also goes live, since that group may still
  /// be open and cannot be fetched from the relay cache. Any other position is
  /// replayed from the closed keyframe group that holds it: the frames before
  /// it are decoded without pacing and only the ones from the position on are
  /// shown. Playback starts at the position once its frame is decoded. A seek
  /// keeps the pause, both at the position and at the live picture when the
  /// seek goes live; `goLive()` resumes. In a live broadcast, a position before
  /// the oldest retained group is unavailable; in a broadcast that is not live,
  /// a position before its first group plays from the first group. In a
  /// `PlaybackGroup`, seeks the group.
  seek(captureMicros: number): void {
    if (this.group) {
      this.group.seek(captureMicros)
      return
    }
    this.seekAlone(captureMicros)
  }

  private seekAlone(captureMicros: number): void {
    if (this.timeline.live) {
      const boundary = this.timeline.liveSeekBoundaryMicros()
      if (boundary === undefined) {
        return
      }
      if (captureMicros >= boundary) {
        this.returnToLive(true)
        return
      }
    } else if (!this.timeline.groups.latest) {
      return
    }
    const target = this.timeline.groups.resolveSeekTarget(captureMicros)
    if (!target) {
      if (this.timeline.live) {
        this.setRewindStatus({ key: 'rewindUnavailable', reason: 'nothingBuffered' })
      }
      return
    }
    const session = this.beginReview(target, captureMicros)
    this.reviewClock.anchor(session.anchorMicros, this.paused)
    this.playReview(session, this.reviewClock)
  }

  private align(positionMicros: number): void {
    const target = this.timeline.groups.resolveSeekTarget(positionMicros)
    if (!target) {
      return
    }
    // Calls the page's delivery observer, which may take this player out of the group.
    this.abandonVideoSwitch()
    if (this.group) {
      this.playReview(this.beginReview(target, positionMicros), this.group.clock)
    }
  }

  private hold(positionMicros: number): void {
    this.beginReview(undefined, positionMicros)
    this.locReview.playout.stop()
    this.cmafReview.close()
    this.stallWatch.clear()
    this.applyVolume()
    this.playbackStatus = playerStatus({ key: 'outOfRange' })
    this.changed()
  }

  private beginReview(target: GroupMark | undefined, captureMicros: number): ReviewSession {
    const from = this.positionMicros()
    this.review?.end()
    this.ended = false
    this.awaitingLiveFrame = false
    this.abandonVideoSwitch()
    const session = new ReviewSession(
      this.context,
      this.timeline,
      this.subscriptions,
      this.reviewHost,
      target,
      captureMicros,
      this.reviewGroups,
      from !== undefined && captureMicros > from ? 1n : -1n
    )
    this.review = session
    if (!this.keepLiveWhileReviewing && this.timeline.live) {
      this.subscriptions.pauseForward()
    }
    this.cmafReview.needsOpen = true
    return session
  }

  private playReview(session: ReviewSession, clock: ReviewClock): void {
    this.locReview.playout.start(clock, session.anchorMicros)
    this.applyPaused(this.paused)
    this.applyVolume()
    this.playbackStatus = playerStatus(
      this.timeline.live ? { key: 'reviewing' } : { key: 'playing', trackName: this.selected.video }
    )
    this.changed()
    session.start()
  }

  /// Does nothing for a broadcast that is not live, which has no live edge.
  /// Takes the player live and resumes playback, even when paused; a seek or
  /// skip that goes live keeps the pause. In a `PlaybackGroup`, takes the
  /// group live.
  goLive(): void {
    if (this.group) {
      this.group.goLive()
    } else if (this.timeline.live) {
      this.returnToLive()
    }
  }

  private endReview(keepPaused = false): void {
    if (this.group) {
      this.group.placeAgain()
    } else {
      this.returnToLive(keepPaused)
    }
  }

  private returnToLive(keepPaused = false): void {
    this.review?.end()
    this.review = undefined
    this.reviewGroups.clear()
    this.ended = false
    this.locLive.shownCaptureMicros = undefined
    this.resumeLiveForward()
    this.locReview.clearFrameIds()
    this.context.observer.clearPlayhead('fetch')
    this.applyPaused(keepPaused && this.paused)
    this.locReview.playout.stop()
    this.reviewClock.reset()
    this.playbackRate = 1
    this.applyVolume()
    if (this.cmafLive.sink) {
      this.stage.show(this.livePicture())
    } else {
      this.awaitingLiveFrame = true
    }
    this.cmafReview.close()
    this.rewindStatus = playerStatus({ key: 'live' })
    this.changed()
  }

  /// Pausing holds whatever is on screen; a seek or skip keeps the pause,
  /// while `goLive()` and packaging or quality changes resume. Resuming live
  /// CMAF jumps to the end of what is buffered so the picture is live again;
  /// the LOC MediaStream has no backlog to skip. Resuming VOD that has ended
  /// plays it from the start, as a media element does. In a `PlaybackGroup`,
  /// pauses or resumes the group.
  setPaused(paused: boolean): void {
    if (this.group) {
      this.group.setPaused(paused)
      return
    }
    if (!paused && this.ended) {
      this.paused = false
      this.seekAlone(0)
      return
    }
    this.applyPaused(paused)
  }

  private applyPaused(paused: boolean): void {
    this.paused = paused
    if (paused) {
      this.stallWatch.clear()
    }
    for (const media of this.playingMedia()) {
      if (paused || this.cmafReviewHeld()) {
        media.pause()
      } else if (!media.ended) {
        // `play` would start an ended review over; its sink plays on when more arrives.
        void media.play().catch(() => undefined)
      }
    }
    const liveSink = this.cmafLive.sink
    if (!this.review && !liveSink) {
      this.locLive.playout.setPaused(paused)
    }
    if (this.review && this.packaging === 'loc') {
      this.activeReviewClock().setPaused(paused)
    }
    const liveEnd = liveSink?.bufferedEnd()
    if (!paused && !this.review && liveSink && liveEnd !== undefined) {
      liveSink.element.currentTime = liveEnd
    }
    this.changed()
  }

  /// Review carries its own sound, so whatever live audio is still buffered when
  /// a review starts is silenced, and it is heard again on the way back to live.
  /// The live LOC sound approaches `volume` with this time constant, as in
  /// `AudioParam.setTargetAtTime`.
  setVolume(volume: number, timeConstantSeconds?: number): void {
    this.volume = volume
    this.applyVolume(timeConstantSeconds)
  }

  setPlaybackRate(rate: number): void {
    this.playbackRate = rate
    this.changed()
  }

  private queueTrackChange<T>(change: () => Promise<T>): Promise<T> {
    const run = this.trackChanges.then(change)
    this.trackChanges = run.then(
      () => undefined,
      () => undefined
    )
    return run
  }

  private changed(): void {
    this.applyPlaybackRate()
    callPage(() => this.callbacks.onStateChange?.())
  }

  private setRewindStatus(detail: PlayerStatusDetail): void {
    this.rewindStatus = playerStatus(detail)
    this.changed()
  }

  private async applyCatalog(payload: string): Promise<void> {
    if (!this.started) {
      return
    }
    try {
      const catalog = parseCatalog(payload)
      const sourceNames =
        this.source && new Set(sourceTracks(extractCatalogTracks(catalog), this.source).map(({ name }) => name))
      const ofSource = (role?: 'video' | 'audio') =>
        extractCatalogTracks(catalog, role).filter((track) => !sourceNames || sourceNames.has(track.name))
      this.cmafTracks = ofSource().filter((track) => track.packaging === 'cmaf')
      const changed = this.replaceAllTracks(
        await playableVideoTracks(ofSource('video').filter(isLocTrack)),
        ofSource('audio').filter(isLocTrack),
        'catalog'
      )
      for (const result of await Promise.allSettled([
        this.subscribeMediaTimeline(catalog),
        this.subscribeReplacedTracks(changed)
      ])) {
        if (result.status === 'rejected') {
          throw result.reason
        }
      }
    } catch (error) {
      this.catalogStatus = playerStatus({ key: 'catalogError', message: getErrorMessage(error) })
      this.changed()
      this.context.log('error', `catalog: ${getErrorMessage(error)}`)
    }
  }

  private async applyGivenTracks(tracks: LiveTracks): Promise<'done' | 'partial' | 'absent'> {
    if (!this.started) {
      return 'done'
    }
    this.cmafTracks = []
    const video = await playableVideoTracks(tracks.video ?? [])
    const audio = tracks.audio ?? []
    const changed = this.replaceAllTracks(video, audio, 'given')
    const absent = await this.subscribeReplacedTracks(changed, true)
    if (absent.length === 0) {
      return 'done'
    }
    const requested = (['video', 'audio'] as const).filter((kind) => this.tracks[kind].length > 0)
    return requested.every((kind) => absent.includes(kind)) ? 'absent' : 'partial'
  }

  private replaceAllTracks(
    video: MediaCatalogTrack[],
    audio: MediaCatalogTrack[],
    source: 'catalog' | 'given'
  ): boolean {
    this.timeline.applyCatalogTracks([...video, ...audio])
    const videoChanged = this.replaceTracks('video', video)
    const audioChanged = this.replaceTracks('audio', audio)
    this.catalogStatus = playerStatus({
      key: 'tracksLoaded',
      source,
      videoTracks: video.length,
      audioTracks: audio.length
    })
    this.changed()
    return videoChanged || audioChanged
  }

  private async subscribeReplacedTracks(changed: boolean, reportAbsent = false): Promise<MediaKind[]> {
    const absent: MediaKind[] = []
    const subscribe = async (kind: MediaKind) => {
      if (!changed && !this.failedKinds.has(kind)) {
        return
      }
      try {
        await this.resubscribe(kind)
      } catch (error) {
        if (reportAbsent && isTrackDoesNotExist(error)) {
          absent.push(kind)
        } else {
          this.context.log('warn', `${kind} SUBSCRIBE failed: ${getErrorMessage(error)}`)
        }
      }
    }
    if (reportAbsent) {
      // In turn: audio of given tracks that ends without a video subscription means the publisher left.
      await subscribe('video')
      await subscribe('audio')
    } else {
      await Promise.all([subscribe('video'), subscribe('audio')])
    }
    if (changed) {
      await this.openLiveMse()
    }
    this.reconfigureDecoders()
    return absent
  }

  private replaceTracks(kind: MediaKind, tracks: MediaCatalogTrack[]): boolean {
    const previous = this.tracks[kind]
    this.tracks[kind] = tracks
    const unchanged =
      tracks.length === previous.length &&
      tracks.every(
        (track, index) =>
          track.name === previous[index].name &&
          catalogTrackNamespacePath(track, this.context.namespace) ===
            catalogTrackNamespacePath(previous[index], this.context.namespace)
      )
    if (unchanged) {
      return false
    }
    const names = tracks.map((track) => track.name)
    this.selected[kind] = names.includes(this.selected[kind]) ? this.selected[kind] : this.startingTrack(kind, tracks)
    return true
  }

  private startingTrack(kind: MediaKind, tracks: MediaCatalogTrack[]): string {
    const [first] = tracks
    if (!first) {
      return ''
    }
    if (kind !== 'video' || !this.adaptiveVideo) {
      return first.name
    }
    return renditionAboveHeight(bitrateLadder(tracks, first), first.name, this.pictureHeightPx) ?? first.name
  }

  private measurePictureHeight(): void {
    const heightPx = this.container.clientHeight
    this.pictureHeightPx = heightPx > 0 ? heightPx : undefined
  }

  private pictureResized(): void {
    const waiting = this.pictureHeightPx === undefined
    this.measurePictureHeight()
    if (waiting && this.pictureHeightPx !== undefined && this.started && !this.subscriptions.get('video')) {
      void this.queueTrackChange(async () => {
        await this.resubscribe('video')
        await this.openLiveMse()
      })
    }
  }

  private playedVideo(): PlayedTrack | undefined {
    if (!this.videoEnabled) {
      return undefined
    }
    if (!this.adaptiveVideo || this.subscriptions.get('video')) {
      return this.selectedTrack('video')
    }
    this.measurePictureHeight()
    if (this.pictureHeightPx === undefined) {
      return undefined
    }
    this.selected.video = this.startingTrack('video', this.tracks.video)
    this.adaptiveBitrate.forgetCeiling()
    return this.selectedTrack('video')
  }

  private async subscribeMediaTimeline(catalog: unknown): Promise<void> {
    if (!this.started) {
      return
    }
    const found = mediaTimelineOf(catalog, [...this.tracks.video, ...this.tracks.audio], this.context.namespace)
    if (!found) {
      if (!this.timeline.live) {
        this.mediaTimelineFailed('the catalog lists no media timeline for its tracks')
      }
      return
    }
    if (!this.timeline.followMediaTimeline(found)) {
      return
    }
    const { track } = found
    const leaving = this.unsubscribeMediaTimeline
    this.unsubscribeMediaTimeline = undefined
    await leaving?.()
    this.mediaTimelineStatus = playerStatus({ key: 'mediaTimelineNotLoaded' })
    this.changed()
    // onStateChange may have stopped the player.
    if (!this.started) {
      return
    }
    let newest: MoqLocation | undefined
    const onTimeline = (text: string, groupId: bigint, objectId: bigint) => {
      if (isAtOrBefore({ groupId, objectId }, newest)) {
        return
      }
      try {
        this.timeline.replaceMediaTimeline(text, this.seekedName())
        newest = { groupId, objectId }
      } catch (error) {
        this.context.log('error', `media timeline: ${getErrorMessage(error)}`)
        this.mediaTimelineFailed(getErrorMessage(error))
        return
      }
      if (!this.timeline.live && !this.timeline.axis().seekable) {
        this.mediaTimelineFailed('the media timeline lists no group of the played track')
        return
      }
      this.mediaTimelineStatus = playerStatus({ key: 'mediaTimelineLoaded' })
      this.changed()
      if (!this.timeline.live && !this.review) {
        this.seek(0)
      }
    }
    try {
      this.unsubscribeMediaTimeline = await this.textTracks.subscribe(track.name, onTimeline, {
        namespace: catalogTrackNamespace(track, this.context.namespace),
        currentGroup: !this.timeline.live,
        delivery: this.subscriptions.delivery,
        onEnded: (done) => {
          if (this.mediaTimelineStatus.key === 'mediaTimelineNotLoaded') {
            const reason = done.reason ? `: ${done.reason}` : ''
            this.mediaTimelineFailed(`the publisher ended the media timeline before a document arrived${reason}`)
          }
        },
        onCurrentGroupMissing: (error) => {
          this.context.log('warn', `media timeline FETCH failed: ${getErrorMessage(error)}`)
          this.mediaTimelineFailed(getErrorMessage(error))
        }
      })
    } catch (error) {
      this.timeline.forgetMediaTimeline()
      this.context.log('warn', `media timeline SUBSCRIBE failed: ${getErrorMessage(error)}`)
      this.mediaTimelineFailed(getErrorMessage(error))
    }
  }

  /// Ignored while the last document that loaded is still in use.
  private mediaTimelineFailed(message: string): void {
    const usable = this.timeline.live || this.timeline.axis().seekable
    if (this.mediaTimelineStatus.key === 'mediaTimelineLoaded' && usable) {
      return
    }
    this.mediaTimelineStatus = playerStatus({ key: 'mediaTimelineError', message })
    this.changed()
  }

  private async resubscribe(kind: MediaKind): Promise<void> {
    if (!this.started) {
      return
    }
    const played = kind === 'video' ? this.playedVideo() : this.selectedTrack(kind)
    if (!this.timeline.live) {
      return
    }
    const current = this.subscriptions.get(kind)
    if (
      played &&
      current?.name === played.name &&
      catalogTrackNamespacePath(current.track, this.context.namespace) ===
        catalogTrackNamespacePath(played.track, this.context.namespace)
    ) {
      return
    }

    if (kind === 'video') {
      // The selection already names the track subscribed here, so it is not reverted.
      this.videoSwitcher.abandon()
      this.newestVideoGroup = undefined
      this.adaptiveBitrate.restart(monotonicUnixMicros() / 1_000)
      this.timeline.groups.reset()
      this.endReview()
    } else {
      this.timeline.audio.reset()
      if (!this.playedTrack('video')) {
        this.timeline.groups.reset()
        this.endReview()
      }
    }
    await this.subscriptions.unsubscribe(kind)
    this.failedKinds.delete(kind)
    if (!played) {
      return
    }
    try {
      await this.subscribePlayed(kind, played)
    } catch (error) {
      this.failedKinds.add(kind)
      throw error
    }
    if (kind === 'video') {
      this.timeline.groups.reset()
    }
  }

  private async subscribePlayed(kind: MediaKind, { name, track }: PlayedTrack): Promise<void> {
    const cmaf = this.packaging === 'cmaf'
    if (!cmaf) {
      this.locLive.configureTrack(kind, track)
    }
    const source = cmaf && kind === 'audio' ? this.cmafSourceOf({ name, track }) : undefined
    const audioTimescale = source && mediaTimescale(source.initSegment)
    await this.subscriptions.subscribe(
      kind,
      name,
      track,
      (groupId, object, cached) => {
        if (cmaf) {
          this.handleCmafObject(kind, name, groupId, object, cached, audioTimescale)
        } else {
          this.handleLocObject(kind, name, groupId, object, cached)
        }
      },
      kind === 'video'
    )
  }

  private selectedTrack(kind: MediaKind): PlayedTrack | undefined {
    const track = this.tracks[kind].find((candidate) => candidate.name === this.selected[kind])
    const wire =
      track &&
      (this.packaging === 'cmaf' ? this.cmafTracks.find((candidate) => candidate.name === `${track.name}_cmaf`) : track)
    return track && wire && { name: wire.name, track }
  }

  private async spliceVideo(name: string): Promise<boolean> {
    const outgoing = this.subscriptions.get('video')
    const track = this.tracks.video.find((candidate) => candidate.name === name)
    if (
      this.packaging !== 'loc' ||
      this.review ||
      !outgoing ||
      !track ||
      outgoing.name === name ||
      outgoing.track.altGroup === undefined ||
      outgoing.track.altGroup !== track.altGroup
    ) {
      return false
    }
    const previousName = this.selected.video
    this.selected.video = name
    this.changed()
    try {
      await this.videoSwitcher.begin(outgoing, name, track, this.newestVideoGroup, previousName)
    } catch (error) {
      this.abandonVideoSwitch()
      this.changed()
      throw error
    }
    return true
  }

  private abandonVideoSwitch(): void {
    const previousName = this.videoSwitcher.abandon()
    if (previousName !== undefined) {
      this.selected.video = previousName
    }
  }

  private handleLocObject(
    kind: MediaKind,
    trackName: string,
    groupId: bigint,
    object: ReceivedObject,
    cached = false
  ): void {
    const endOfGroup = object.objectStatus === OBJECT_STATUS_END_OF_GROUP
    const recordInTimeline = (timeline: SeekTimeline['groups'] | SeekTimeline['audio']): void => {
      timeline.record(groupId, object.locHeader, cached)
      if (endOfGroup) {
        timeline.endGroup(groupId)
      }
    }
    if (kind === 'video') {
      if (!this.videoSwitcher.acceptOutgoing(trackName, groupId)) {
        return
      }
      if (this.newestVideoGroup === undefined || groupId > this.newestVideoGroup) {
        this.newestVideoGroup = groupId
      }
      // After a switch the outgoing rendition plays on until the next group, and says nothing about the new one.
      if (!cached && this.subscriptions.get('video')?.name === trackName) {
        this.observeVideoDelivery(object)
      }
      this.videoObjectCount += 1
      recordInTimeline(this.timeline.groups)
      this.notePlaying(trackName)
    } else {
      recordInTimeline(this.timeline.audio)
      this.audioObjectCount += 1
      if (!this.subscriptions.get('video')) {
        recordInTimeline(this.timeline.groups)
        this.notePlaying(trackName)
      }
      const audioLevel = readLocHeader(object.locHeader).audioLevel
      if (audioLevel) {
        callPage(() => this.callbacks.onAudioLevel?.(audioLevel))
      }
    }
    const codec = this.tracks[kind].find((track) => track.name === trackName)?.codec
    this.locLive.push(kind, groupId, object, codec, cached)
  }

  private handleCmafObject(
    kind: MediaKind,
    trackName: string,
    groupId: bigint,
    object: ReceivedObject,
    cached: boolean,
    audioTimescale: number | undefined
  ): void {
    if (object.objectStatus != null) {
      return
    }
    if (kind === 'video') {
      this.videoObjectCount += 1
      this.notePlaying(trackName)
    } else {
      // CMAF objects carry no LOC header; their capture time is the fragment's decode time.
      const captureMicros = audioTimescale && fragmentCaptureMicros(object.objectPayload, audioTimescale)
      const locHeader = captureMicros ? [{ id: TIMESTAMP_ID, value: { varint: captureMicros } }] : undefined
      this.timeline.audio.record(groupId, locHeader, cached)
    }
    this.cmafLive.append(kind, object)
  }

  private observeVideoDelivery(object: ReceivedObject): void {
    const arrivedAtMs = monotonicUnixMicros() / 1_000
    const captureMicros = readLocHeader(object.locHeader).timestampMicros
    this.adaptiveBitrate.observe({
      arrivedAtMs,
      bytes: object.objectPayloadLength,
      lagMs: captureMicros === undefined ? undefined : arrivedAtMs - captureMicros / 1_000,
      decodeLag: this.locLive.decodeLag
    })
    this.adaptVideo()
  }

  private adaptVideo(): void {
    const nowMs = monotonicUnixMicros() / 1_000
    const current = this.subscriptions.get('video')
    if (
      !this.adaptiveVideo ||
      this.packaging !== 'loc' ||
      this.review ||
      this.videoSwitcher.waiting ||
      !current ||
      nowMs < this.nextAdaptAtMs
    ) {
      return
    }
    this.nextAdaptAtMs = nowMs + ADAPT_INTERVAL_MS
    const ladder = bitrateLadder(this.tracks.video, current.track)
    const choice = this.adaptiveBitrate.decideUnderHeight(nowMs, ladder, current.name, this.pictureHeightPx)
    if (choice) {
      this.context.log(
        'info',
        `adaptive quality: ${current.name} -> ${choice.name} (reason=${choice.reason}` +
          ` height_px=${roundOrNone(this.pictureHeightPx)} recent_lag_ms=${roundOrNone(choice.recentLagMs)}` +
          ` baseline_lag_ms=${roundOrNone(choice.baselineLagMs)}` +
          ` decode_lag_ms=${roundOrNone(choice.decodeLagMs)}` +
          ` throughput_kbps=${Math.round(choice.throughputBps / 1_000)})`
      )
      this.selectTrack('video', choice.name).catch((error) => {
        this.context.log('error', `adaptive quality: ${getErrorMessage(error)}`)
      })
    }
  }

  private publisherEnded(kind: MediaKind, done: PublishDone, leading: boolean): void {
    if (kind === 'video') {
      this.stallWatch.clear()
    }
    const ended = publisherEnded(kind, done)
    this.playbackStatus = playerStatus(ended)
    this.changed()
    if (leading && this.givenTracks) {
      void this.publisherLeft(ended)
    }
  }

  private notePlaying(trackName: string): void {
    const status = this.playbackStatus
    const statusChanged = !this.review && !(status.key === 'playing' && status.trackName === trackName)
    if (statusChanged) {
      this.playbackStatus = playerStatus({ key: 'playing', trackName })
    }
    const now = performance.now()
    if (!statusChanged && now - this.progressNotifiedAt < PROGRESS_NOTIFY_INTERVAL_MS) {
      return
    }
    this.progressNotifiedAt = now
    this.changed()
  }

  private reconfigureDecoders(): void {
    if (this.packaging !== 'loc') {
      return
    }
    for (const [kind, subscription] of this.subscriptions.entries()) {
      const track = this.tracks[kind].find((candidate) => candidate.name === subscription.track.name)
      if (!track || JSON.stringify(track) === JSON.stringify(subscription.track)) {
        continue
      }
      this.locLive.configureTrack(kind, track)
      subscription.track = track
      this.context.log('info', `${kind} track ${track.name} redefined by the catalog`)
    }
  }

  private playedTrack(kind: MediaKind): PlayedTrack | undefined {
    return this.timeline.live ? this.subscriptions.get(kind) : this.selectedTrack(kind)
  }

  private seekedTrack(): PlayedTrack | undefined {
    return this.playedTrack('video') ?? this.playedTrack('audio')
  }

  private seekedName() {
    const seeked = this.seekedTrack()
    return seeked && namedTrack(seeked.name, seeked.track, this.context.namespace)
  }

  private cmafSourceOf(played: PlayedTrack | undefined): MseTrackSource | undefined {
    const track = this.cmafTracks.find((candidate) => candidate.name === played?.name)
    return track && cmafSource(track)
  }

  private async openLiveMse(): Promise<void> {
    if (this.packaging !== 'cmaf') {
      return
    }
    const video = this.cmafSourceOf(this.subscriptions.get('video'))
    if (!video) {
      return
    }
    const previous = await this.cmafLive.open(this.stage.freeMseElement(), {
      video,
      audio: this.cmafSourceOf(this.subscriptions.get('audio'))
    })
    const next = this.cmafLive.sink
    this.applyVolume()
    if (next) {
      this.stage.replace(next.element, () => this.cmafLive.sink === next && !this.review, previous)
    }
  }

  private livePicture(): HTMLElement {
    return this.cmafLive.sink?.element ?? this.locLive.picture.element
  }

  private wantedPicture(): HTMLElement | undefined {
    if (!this.review) {
      return this.livePicture()
    }
    return this.packaging === 'cmaf' ? this.cmafReview.sink?.element : this.locReview.canvas
  }

  private watchPresentedFrames(video: HTMLVideoElement): void {
    const onFrame = () => {
      this.notePresentedFrame(video)
      video.requestVideoFrameCallback(onFrame)
    }
    video.requestVideoFrameCallback(onFrame)
  }

  private notePresentedFrame(picture: HTMLElement): void {
    if (this.paused || picture !== this.wantedPicture()) {
      return
    }
    this.stallWatch.framePresented(this.subscriptions.get('video')?.track)
    this.presentedFrames.present(performance.now())
  }

  private resumeLiveForward(): void {
    if (this.subscriptions.resumeForward()) {
      this.cmafLive.sink?.resumeAtNewestRange()
      this.adaptiveBitrate.restart(monotonicUnixMicros() / 1_000)
    }
  }

  private groupReset(subscription: TrackSubscription, groupId: bigint): void {
    if (subscription === this.subscriptions.get('video')) {
      this.requestGroupAfterCut(groupId)
    } else {
      this.videoSwitcher.groupReset(subscription, groupId)
    }
  }

  private requestGroupAfterCut(groupId: bigint): void {
    const video = this.subscriptions.get('video')
    if (!video || this.review || (this.newestVideoGroup !== undefined && this.newestVideoGroup > groupId)) {
      return
    }
    this.context.log('info', `video group ${groupId} cut short, asking for a new group`)
    void this.subscriptions.requestNewGroup(video, groupId)
  }

  private observeLiveGroup(groupId: bigint): void {
    if (!this.timeline.stampedByMediaTimeline(this.seekedName())) {
      this.timeline.groups.recordLiveGroup(groupId)
    }
    this.changed()
  }

  private activeReviewClock(): ReviewClock {
    return this.group?.clock ?? this.reviewClock
  }

  private cmafReviewHeld(): boolean {
    return this.review !== undefined && this.packaging === 'cmaf' && this.activeReviewClock().held
  }

  private startCmafReview(): void {
    if (this.review && this.packaging === 'cmaf' && !this.paused) {
      void this.cmafReview.sink?.element.play().catch(() => undefined)
    }
  }

  private async playReviewWindow(window: ReviewWindow, session: ReviewSession): Promise<boolean> {
    if (this.packaging === 'cmaf') {
      return this.playCmafReviewWindow(window, session)
    }
    const config = this.reviewVideoConfig()
    if (!config && this.playedTrack('video')) {
      this.setRewindStatus({ key: 'rewindUnavailable', reason: 'noVideoCodec' })
      return false
    }
    const audio = this.playedTrack('audio')?.track
    return this.locReview.play(
      window.frames,
      window.audio,
      config,
      audio && audioDecoderConfig(audio),
      session.originMicros,
      session.isCurrent
    )
  }

  private async playCmafReviewWindow(window: ReviewWindow, session: ReviewSession): Promise<boolean> {
    if (this.cmafReview.needsOpen) {
      const video = this.cmafSourceOf(this.playedTrack('video'))
      if (!video) {
        this.setRewindStatus({ key: 'rewindUnavailable', reason: 'noInitSegment' })
        return false
      }
      const origin = session.originMicros
      const opened = await this.cmafReview.open(
        this.stage.freeMseElement(),
        {
          video,
          audio: this.cmafSourceOf(this.playedTrack('audio')),
          startAtSeconds: (session.anchorMicros - origin) / MICROS_PER_SECOND
        },
        session.isCurrent,
        {
          onPosition: (secondsFromStart) => {
            if (session.isCurrent()) {
              this.noteReviewFrameShown(origin + secondsFromStart * MICROS_PER_SECOND)
            }
          },
          onFirstFrame: () => {
            if (session.isCurrent()) {
              this.locReview.playout.releaseClock()
            }
          },
          mayPlay: () => !this.paused && !this.cmafReviewHeld()
        }
      )
      if (!opened) {
        return false
      }
      this.applyVolume()
      this.applyPlaybackRate()
      this.stage.replace(opened.sink.element, session.isCurrent, opened.previous)
    }
    if (window.frames.length === 0 || (window.audio.length === 0 && this.cmafReview.sink?.waitsForAudio)) {
      // The element cannot show a frame of this window to release the clock with.
      this.locReview.playout.releaseClock()
    }
    return this.cmafReview.append(window.frames, window.audio, session.isCurrent)
  }

  private reviewVideoConfig(): VideoDecoderConfig | undefined {
    const track = this.playedTrack('video')?.track
    if (!track?.codec) {
      return undefined
    }
    return { codec: track.codec, optimizeForLatency: true }
  }

  private noteReviewFrameShown(captureMicros: number): void {
    const review = this.review
    if (!review) {
      return
    }
    const first = review.shownMicros === undefined
    review.shownMicros = captureMicros
    this.advanceReviewPlayhead(captureMicros)
    if (first) {
      this.changed()
    }
  }

  private advanceReviewPlayhead(captureMicros: number): void {
    const review = this.review
    if (!review || Math.abs(captureMicros - review.playheadMicros) < REVIEW_PLAYHEAD_STEP_US) {
      return
    }
    review.playheadMicros = captureMicros
    this.renderReviewStatus()
  }

  private renderReviewStatus(): void {
    const review = this.review
    if (!review) {
      return
    }
    const syncOffsetMs = this.locReview.playout.syncOffsetMs()
    this.setRewindStatus(
      this.timeline.live
        ? { key: 'rewound', behindSeconds: review.behindSeconds, syncOffsetMs }
        : { key: 'vod', syncOffsetMs }
    )
  }

  /// Resolves once what the review has handed to its playout has played, up to `throughMicros` for LOC.
  private async waitUntilPlayed(session: ReviewSession, throughMicros: number | undefined): Promise<void> {
    if (this.packaging === 'cmaf') {
      await this.cmafReview.playOut(session.isCurrent)
    } else if (throughMicros !== undefined) {
      await this.locReview.playout.waitUntilDue(throughMicros, session.isCurrent)
    }
  }

  private async finishLiveReview(session: ReviewSession, throughMicros: number | undefined): Promise<void> {
    await this.waitUntilPlayed(session, throughMicros)
    if (session.isCurrent()) {
      this.endReview()
    }
  }

  private async endPlayback(session: ReviewSession, throughMicros: number | undefined): Promise<void> {
    if (this.group) {
      return
    }
    await this.waitUntilPlayed(session, throughMicros)
    if (!session.isCurrent()) {
      return
    }
    session.playheadMicros = throughMicros ?? session.playheadMicros
    this.ended = true
    this.playbackStatus = playerStatus({ key: 'ended' })
    this.applyPaused(true)
  }

  private groupMember(audioContext: AudioContext | undefined): GroupMember {
    return {
      audioContext,
      range: () => {
        const axis = this.timeline.axis()
        if (!axis.seekable) {
          return undefined
        }
        const endMicros = this.timeline.live
          ? (this.timeline.liveSeekBoundaryMicros() ?? axis.liveEdgeSeconds * MICROS_PER_SECOND)
          : axis.liveEdgeSeconds * MICROS_PER_SECOND
        return {
          startMicros: axis.replayableStartSeconds * MICROS_PER_SECOND,
          endMicros,
          live: this.timeline.live
        }
      },
      rangeFailed: () => !this.timeline.live && this.mediaTimelineStatus.key === 'mediaTimelineError',
      livePositionMicros: () => this.positionMicros(),
      join: (link) => {
        if (this.group) {
          throw new Error('the player is in a PlaybackGroup already')
        }
        this.group = link
      },
      leave: (positionMicros) => {
        this.group = undefined
        if (!this.review) {
          return
        }
        if (positionMicros !== undefined && this.timeline.groups.resolveSeekTarget(positionMicros)) {
          this.seekAlone(positionMicros)
        } else {
          this.returnToLive()
        }
      },
      goLive: (keepPaused) => this.returnToLive(keepPaused),
      skipBackFromLiveMicros: (targetMicros) => this.timeline.skipBackFromLiveMicros(targetMicros),
      align: (positionMicros) => this.align(positionMicros),
      hold: (positionMicros) => this.hold(positionMicros),
      setPaused: (paused) => this.applyPaused(paused)
    }
  }

  private playingMedia(): HTMLMediaElement[] {
    if (this.review) {
      return this.cmafReview.sink ? [this.cmafReview.sink.element] : []
    }
    if (this.cmafLive.sink) {
      return [this.cmafLive.sink.element]
    }
    const live = this.locLive.picture.element
    return live instanceof HTMLMediaElement ? [live] : []
  }

  private applyVolume(timeConstantSeconds?: number): void {
    const liveVolume = this.review ? 0 : this.volume
    this.locLive.playout.setVolume(liveVolume, timeConstantSeconds)
    this.locReview.playout.setVolume(this.volume)
    if (this.cmafLive.sink) {
      this.cmafLive.sink.element.volume = liveVolume
    }
    if (this.cmafReview.sink) {
      this.cmafReview.sink.element.volume = this.volume
    }
  }

  private playbackRateAdjustable(): boolean {
    return this.packaging === 'cmaf' && this.review !== undefined
  }

  private applyPlaybackRate(): void {
    if (this.playbackRateAdjustable() && this.cmafReview.sink) {
      this.cmafReview.sink.element.playbackRate = this.playbackRate
    }
  }
}

function publisherEnded(trackName: string, done: PublishDone): PlayerStatusDetail {
  return { key: 'publisherEnded', trackName, reason: done.reason }
}

function playerStatus(detail: PlayerStatusDetail): PlayerStatus {
  return { ...detail, ...playerStatusWording(detail) }
}

function playerStatusWording(detail: PlayerStatusDetail): { text: string; state: StatusState } {
  switch (detail.key) {
    case 'catalogNotLoaded':
      return { text: 'Catalog not loaded yet', state: 'idle' }
    case 'waitingForPublisher':
      return {
        text: detail.returning ? 'Waiting for the publisher to return' : 'Waiting for the publisher',
        state: 'idle'
      }
    case 'catalogError':
      return { text: `Catalog error: ${detail.message}`, state: 'error' }
    case 'mediaTimelineNotLoaded':
      return { text: 'Media timeline not loaded yet', state: 'idle' }
    case 'mediaTimelineLoaded':
      return { text: 'Media timeline loaded', state: 'ok' }
    case 'mediaTimelineError':
      return { text: `Media timeline error: ${detail.message}`, state: 'error' }
    case 'tracksLoaded': {
      const source = detail.source === 'catalog' ? 'Catalog loaded' : 'Tracks given'
      return { text: `${source}: ${detail.videoTracks} video / ${detail.audioTracks} audio`, state: 'ok' }
    }
    case 'playbackIdle':
      return { text: 'Playback idle', state: 'idle' }
    case 'playing':
      return { text: `Playing ${detail.trackName}`, state: 'ok' }
    case 'reviewing':
      return { text: 'Reviewing', state: 'review' }
    case 'outOfRange':
      return { text: 'Out of range', state: 'idle' }
    case 'ended':
      return { text: 'Ended', state: 'idle' }
    case 'publisherEnded': {
      const reason = detail.reason ? `: ${detail.reason}` : ''
      return { text: `Publisher ended the ${detail.trackName} track${reason}`, state: 'idle' }
    }
    case 'live':
      return { text: 'Live', state: 'ok' }
    case 'rewound':
      return { text: `Rewound ${detail.behindSeconds.toFixed(1)}s${syncSuffix(detail.syncOffsetMs)}`, state: 'review' }
    case 'vod':
      return { text: `VOD${syncSuffix(detail.syncOffsetMs)}`, state: 'review' }
    case 'rewindUnavailable':
      return { text: `Rewind unavailable: ${REWIND_UNAVAILABLE_TEXT[detail.reason]}`, state: 'error' }
    case 'rewindFailed':
      return { text: `Rewind failed: ${detail.message}`, state: 'error' }
  }
}

const REWIND_UNAVAILABLE_TEXT = {
  nothingBuffered: 'nothing buffered yet',
  noVideoCodec: 'the video track has no codec',
  noInitSegment: 'the CMAF track has no init segment'
} as const

function syncSuffix(offsetMs: number | undefined): string {
  return offsetMs === undefined ? '' : ` · A/V ${formatSyncOffset(offsetMs)}`
}

function isLocTrack(track: MediaCatalogTrack): boolean {
  return track.packaging !== 'cmaf'
}

function isTrackDoesNotExist(error: unknown): boolean {
  return error instanceof RequestError && error.errorCode === RequestErrorCode.TrackDoesNotExist
}

function roundOrNone(value: number | undefined): string {
  return value === undefined ? 'none' : String(Math.round(value))
}

import { type GroupMark, type ReviewFrame, sortReviewFrames } from './rewind'
import { type FetchFailure, fetchFrames, isFetchFailure } from './reviewFetch'
import type { ReviewGroupStore } from './reviewGroupStore'
import type { GroupRange } from './audioGroups'
import type { SeekTimeline } from './seekTimeline'
import { type MediaKind, type PlayedTrack, type TrackContext, sessionOf } from './trackContext'
import type { TrackSubscriptions } from './trackSubscriptions'
import { getErrorMessage } from '../internal/status'

const REWIND_GROUP_COUNT = 4n
const PAUSED_PREFETCH_GROUPS = 2n
const CLOSED_GROUP_POLL_MS = 200
const TRACK_STATUS_POLL_MS = 500
const AUDIO_GROUP_CLOSE_WAIT_MS = 2_000

export type ReviewWindow = {
  start: bigint
  nextGroup: bigint
  frames: ReviewFrame[]
  audio: ReviewFrame[]
}

type ReviewWindowFailure = FetchFailure & { start: bigint }

/// The window after the last group of a broadcast that is not live.
const END_OF_TRACK = 'end of track'

export type ReviewWindowResult = ReviewWindow | ReviewWindowFailure | typeof END_OF_TRACK | undefined

function isReviewWindow(result: ReviewWindowResult): result is ReviewWindow {
  return typeof result === 'object' && 'frames' in result
}

export function reviewWindowBytes(result: ReviewWindowResult): number {
  if (!isReviewWindow(result)) {
    return 0
  }
  return [...result.frames, ...result.audio].reduce((bytes, frame) => bytes + frame.data.byteLength, 0)
}

export type ReviewFetchWindow = { video?: bigint; audio?: bigint }

export type ReviewHost = {
  playedTrack(kind: MediaKind): PlayedTrack | undefined
  playWindow(window: ReviewWindow, session: ReviewSession): Promise<boolean>
  /// No group is left to fetch of a broadcast that is not live; `throughMicros`,
  /// when known, is the capture timestamp of the last frame shown, or of the
  /// last sound of a window without video.
  reachedEnd(session: ReviewSession, throughMicros: number | undefined): void
  windowStarted(): void
  /// The review plays no further window, as when its fetch failed.
  windowsEnded(): void
  /// A paused review is stepped rather than played.
  paused(): boolean
  fastForwardDrained(): boolean
  /// `groupId` is the largest group of the track whose groups are the seek
  /// targets: the video, or the audio of a broadcast played without video.
  observeLiveGroup(groupId: bigint): void
  resumeLiveForward(): void
  goLive(): void
  seek(captureMicros: number): void
  failed(description: string): void
}

/// One review, from a seek until the next seek or the way back to live.
/// Nothing it started may act once it has ended. A review without a `target`
/// fetches nothing: no group covers its position.
export class ReviewSession {
  readonly originMicros: number
  readonly anchorMicros: number
  playheadMicros: number
  /// The capture time of the frame on screen, once this review has shown one.
  shownMicros: number | undefined
  behindSeconds = 0
  readonly fetchWindows: ReviewFetchWindow[] = []
  private ended = false
  private audioPlayedThroughMicros = Number.NEGATIVE_INFINITY
  readonly isCurrent = (): boolean => !this.ended

  constructor(
    private readonly context: TrackContext,
    private readonly timeline: SeekTimeline,
    private readonly subscriptions: TrackSubscriptions,
    private readonly host: ReviewHost,
    private readonly target: GroupMark | undefined,
    captureMicros: number,
    private readonly groups: ReviewGroupStore<ReviewWindowResult>,
    /// Which way the position moved to get here: 1n toward the live edge, -1n away from it.
    private readonly direction: 1n | -1n
  ) {
    this.originMicros = target?.captureMicros ?? captureMicros
    this.anchorMicros = Math.max(captureMicros, this.originMicros)
    this.playheadMicros = this.anchorMicros
  }

  get inRange(): boolean {
    return this.target !== undefined
  }

  start(): void {
    if (!this.target) {
      return
    }
    void this.pollLiveEdge()
    void this.run(this.target).finally(() => {
      if (this.isCurrent()) {
        this.host.windowsEnded()
      }
    })
  }

  end(): void {
    this.ended = true
  }

  /// Review playback is paced by capture timestamps, so it trails the live edge
  /// until the viewer asks to go back. The FETCH for the next window is issued
  /// while the current one plays, so a window boundary does not stall on the
  /// request. The first window is the target group alone, so the frame at the
  /// seek position does not wait for the groups after it. A paused review is
  /// stepped instead: the next step is most likely one more the same way, so
  /// the groups on that side are fetched in place of the window after this one.
  private async run(target: GroupMark): Promise<void> {
    let pending = await this.groupWindow(target.groupId)
    let previous: ReviewWindow | undefined
    while (pending && this.isCurrent()) {
      if (pending === END_OF_TRACK) {
        this.host.reachedEnd(this, previous && lastPlayedMicros(previous))
        return
      }
      if (!isReviewWindow(pending)) {
        this.recover(pending)
        return
      }
      this.fetchWindows.push({ video: pending.frames[0]?.requestId, audio: pending.audio[0]?.requestId })
      const stepped = this.host.paused()
      const upcoming = stepped ? undefined : this.fetchWindow(pending.nextGroup)
      if (stepped) {
        void this.fetchBeside(pending.start)
      }
      this.behindSeconds = this.timeline.groups.secondsBehindLive(pending.start)
      this.host.windowStarted()
      const played = await this.host.playWindow({ ...pending, audio: this.unplayedAudio(pending.audio) }, this)
      previous = pending
      pending = played ? await (upcoming ?? this.fetchWindow(pending.nextGroup)) : undefined
    }
  }

  /// One group, from the player's store when it holds it. The fetch belongs to
  /// the store, so it runs on after this review has ended and serves the next.
  private groupWindow(groupId: bigint): Promise<ReviewWindowResult> {
    const video = this.host.playedTrack('video')
    const audio = this.host.playedTrack('audio')
    if (!video && !audio) {
      return Promise.resolve(undefined)
    }
    const tracks = `${video?.name ?? ''} ${audio?.name ?? ''}`
    return this.groups.fetched(tracks, groupId, (isCurrent) => this.fetchWindow(groupId, 0n, isCurrent))
  }

  private async fetchBeside(groupId: bigint): Promise<void> {
    for (let step = 1n; step <= PAUSED_PREFETCH_GROUPS && this.isCurrent(); step += 1n) {
      const beside = groupId + this.direction * step
      const { oldest, newestClosed } = this.timeline.groups
      if (!oldest || !newestClosed || beside < oldest.groupId || beside > newestClosed.groupId) {
        return
      }
      await this.groupWindow(beside)
    }
  }

  /// Without live delivery the timeline would stop at the review's start, so
  /// TRACK_STATUS stands in for it: the groups it reports as the largest are the
  /// ones review may fetch up to next. A relay that cannot answer gets the live
  /// subscriptions forwarding again.
  private async pollLiveEdge(): Promise<void> {
    while (this.isCurrent() && this.subscriptions.paused) {
      try {
        const [videoGroup, audioGroup] = await Promise.all([
          this.largestLiveGroup('video'),
          this.largestLiveGroup('audio')
        ])
        if (!this.isCurrent()) {
          return
        }
        const seekedGroup = this.subscriptions.get('video') ? videoGroup : audioGroup
        if (seekedGroup !== undefined) {
          this.host.observeLiveGroup(seekedGroup)
        }
        if (audioGroup !== undefined) {
          this.timeline.audio.recordLiveGroup(audioGroup)
        }
      } catch (error) {
        this.context.log('warn', `track status: ${getErrorMessage(error)}; live subscriptions forward during review`)
        this.host.resumeLiveForward()
        return
      }
      await new Promise((resolve) => setTimeout(resolve, TRACK_STATUS_POLL_MS))
    }
  }

  private async largestLiveGroup(kind: MediaKind): Promise<bigint | undefined> {
    const name = this.subscriptions.get(kind)?.name
    if (!name) {
      return undefined
    }
    const largest = await sessionOf(this.context).trackStatus(this.context.namespace, name)
    return largest?.groupId
  }

  private recover(failure: ReviewWindowFailure): void {
    const reason = `fetch from group ${failure.start}: ${failure.description}`
    if (!failure.evicted) {
      this.host.failed(failure.description)
      this.context.log('error', reason)
      return
    }
    const { groups } = this.timeline
    groups.forget(failure.start)
    const afterMicros = groups.startAfter(failure.start)
    const next = afterMicros === undefined ? undefined : groups.resolveSeekTarget(afterMicros)
    if (next && next.groupId > failure.start) {
      this.context.log('warn', `${reason}; resuming from group ${next.groupId}`)
      this.host.seek(next.captureMicros)
    } else if (this.timeline.live) {
      this.context.log('warn', `${reason}; no later group is cached, going live`)
      this.host.goLive()
    } else {
      this.context.log('warn', `${reason}; no later group is listed`)
      this.host.reachedEnd(this, undefined)
    }
  }

  private async fetchWindow(
    start: bigint,
    groupsAfterStart = REWIND_GROUP_COUNT,
    isCurrent = this.isCurrent
  ): Promise<ReviewWindowResult> {
    const end = await this.awaitClosedWindowEnd(start, groupsAfterStart, isCurrent)
    if (end === END_OF_TRACK) {
      return end
    }
    const video = this.host.playedTrack('video')
    const audioName = this.host.playedTrack('audio')?.name
    if (end === undefined) {
      return undefined
    }
    if (!video) {
      return audioName ? this.fetchSoundWindow(audioName, start, end, isCurrent) : undefined
    }
    const [frames, audio] = await Promise.all([
      fetchFrames(this.context, video.name, start, end, isCurrent),
      audioName ? this.fetchAudio(audioName, start, end, isCurrent) : Promise.resolve([])
    ])
    if (!frames || !audio) {
      return undefined
    }
    if (isFetchFailure(frames) && !frames.evicted) {
      return { start, ...frames }
    }
    if (isFetchFailure(audio)) {
      this.context.log('error', `fetch ${audioName}: ${audio.description}`)
    }
    const audioFrames = isFetchFailure(audio) ? [] : sortReviewFrames(audio)
    const window = { start, nextGroup: end + 1n, audio: audioFrames }
    // A window whose camera was off has sound but no video, and a rendition
    // can lack a group the media timeline lists; neither says the range aged
    // out. Nothing ages out of a broadcast that is not live.
    if (isFetchFailure(frames) || frames.length === 0) {
      const description = isFetchFailure(frames) ? frames.description : 'no cached objects'
      if (audioFrames.length > 0 || !this.timeline.live) {
        this.context.log('warn', `no video in groups ${start}-${end}: ${description}`)
        return { ...window, frames: [] }
      }
      return { start, evicted: true, description }
    }
    const sorted = sortReviewFrames(frames)
    const [first] = sorted
    // The caches evict object by object, so the oldest group the media timeline
    // lists can have lost its keyframe while its later objects remain.
    if (first.objectId !== 0n) {
      return { start, evicted: true, description: `group ${first.groupId} starts at object ${first.objectId}` }
    }
    this.context.log('info', `fetched ${frames.length} objects from group ${start}`)
    return { ...window, frames: sorted }
  }

  /// Any audio object decodes on its own, so a window that lost its first
  /// objects to eviction still plays.
  private async fetchSoundWindow(
    trackName: string,
    start: bigint,
    end: bigint,
    isCurrent: () => boolean
  ): Promise<ReviewWindowResult> {
    const audio = await fetchFrames(this.context, trackName, start, end, isCurrent)
    if (!audio) {
      return undefined
    }
    if (isFetchFailure(audio) && !audio.evicted) {
      return { start, ...audio }
    }
    const window = { start, nextGroup: end + 1n, frames: [] }
    if (isFetchFailure(audio) || audio.length === 0) {
      const description = isFetchFailure(audio) ? audio.description : 'no cached objects'
      if (this.timeline.live) {
        return { start, evicted: true, description }
      }
      this.context.log('warn', `no audio in groups ${start}-${end}: ${description}`)
      return { ...window, audio: [] }
    }
    this.context.log('info', `fetched ${audio.length} audio objects from group ${start}`)
    return { ...window, audio: sortReviewFrames(audio) }
  }

  private async fetchAudio(
    trackName: string,
    start: bigint,
    end: bigint,
    isCurrent: () => boolean
  ): Promise<ReviewFrame[] | FetchFailure | undefined> {
    const range = await this.awaitAudioRange(trackName, start, end, isCurrent)
    if (!isCurrent()) {
      return undefined
    }
    if (!range) {
      this.context.log('warn', `no audio group covers video groups ${start}-${end}`)
      return []
    }
    return fetchFrames(this.context, trackName, range.start, range.end, isCurrent)
  }

  /// The audio of a group ends a little after its video: the source interleaves
  /// audio behind video, so audio captured just before a keyframe arrives after
  /// that keyframe has opened the next group. The audio groups are fetched once
  /// the audio track has moved on past the window, or after a bounded wait. When
  /// the audio groups share the ids of the video groups the window's audio is
  /// the same group range; otherwise it is the range of audio groups whose
  /// capture times cover the window's. A broadcast that is not live has every
  /// group closed, so there is nothing to wait for.
  private async awaitAudioRange(
    trackName: string,
    start: bigint,
    end: bigint,
    isCurrent: () => boolean
  ): Promise<GroupRange | undefined> {
    const { audio, groups } = this.timeline
    const fromMicros = groups.startOf(start)
    const untilMicros = groups.startAfter(end)
    const byCapture =
      fromMicros !== undefined &&
      untilMicros !== undefined &&
      !this.timeline.audioSharesVideoIds(this.host.playedTrack('video')?.name, trackName)
    const movedOn = () =>
      !groups.live ||
      (byCapture ? audio.closedUntil(untilMicros) : audio.newestGroupId !== undefined && audio.newestGroupId > end)
    const deadline = performance.now() + AUDIO_GROUP_CLOSE_WAIT_MS
    while (isCurrent() && !movedOn() && performance.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, CLOSED_GROUP_POLL_MS))
    }
    return byCapture ? audio.covering(fromMicros, untilMicros) : { start, end }
  }

  /// Audio groups that cover consecutive windows are fetched for each of them,
  /// so what an earlier window has already played is left out.
  private unplayedAudio(audio: ReviewFrame[]): ReviewFrame[] {
    const unplayed = audio.filter(
      (chunk) => chunk.captureMicros === undefined || chunk.captureMicros > this.audioPlayedThroughMicros
    )
    this.audioPlayedThroughMicros = unplayed.reduce(
      (through, chunk) => Math.max(through, chunk.captureMicros ?? through),
      this.audioPlayedThroughMicros
    )
    return unplayed
  }

  /// The live edge group is still open and a FETCH that reaches into it escapes
  /// the relay cache, so a window can only end at the newest closed group. Once
  /// playback has consumed those, wait for the publisher to close another one;
  /// at more than real time that wait would recur on every group from then on,
  /// so review that has played out everything fetched goes live instead. A
  /// broadcast that is not live has no group to wait for.
  private async awaitClosedWindowEnd(
    start: bigint,
    groupsAfterStart: bigint,
    isCurrent: () => boolean
  ): Promise<bigint | typeof END_OF_TRACK | undefined> {
    while (isCurrent()) {
      const newestClosed = this.timeline.groups.newestClosed
      if (newestClosed && start <= newestClosed.groupId) {
        const bounded = start + groupsAfterStart
        return bounded < newestClosed.groupId ? bounded : newestClosed.groupId
      }
      if (!this.timeline.live) {
        return END_OF_TRACK
      }
      if (newestClosed && this.host.fastForwardDrained()) {
        this.host.goLive()
        return undefined
      }
      await new Promise((resolve) => setTimeout(resolve, CLOSED_GROUP_POLL_MS))
    }
    return undefined
  }
}

/// With B-frames the last frame in decode order is not the last one shown.
function lastPlayedMicros(window: ReviewWindow): number | undefined {
  const frames = window.frames.length > 0 ? window.frames : window.audio
  const captures = frames.flatMap(({ captureMicros }) => (captureMicros === undefined ? [] : [captureMicros]))
  return captures.length > 0 ? Math.max(...captures) : undefined
}

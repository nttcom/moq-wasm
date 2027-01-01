import { type GroupMark, type ReviewFrame, sortReviewFrames } from './rewind'
import { type FetchFailure, fetchFrames, isFetchFailure } from './reviewFetch'
import type { ReviewGroupStore } from './reviewGroupStore'
import type { GroupRange } from './audioGroups'
import type { SeekTimeline } from './seekTimeline'
import { type MediaKind, type PlayedTrack, type TrackContext, sessionOf } from './trackContext'
import type { TrackSubscriptions } from './trackSubscriptions'
import { getErrorMessage } from '../internal/status'
import { catalogTrackNamespace, namedTrack } from '../catalog'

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

const END_OF_TRACK = 'end of track'
const END_OF_LIVE = 'end of live'

export type ReviewWindowResult =
  ReviewWindow | ReviewWindowFailure | typeof END_OF_TRACK | typeof END_OF_LIVE | undefined

function isReviewWindow(result: ReviewWindowResult): result is ReviewWindow {
  return typeof result === 'object' && 'frames' in result
}

export function reviewWindowBytes(result: ReviewWindowResult): number {
  if (!isReviewWindow(result)) {
    return 0
  }
  return [...result.frames, ...result.audio].reduce((bytes, frame) => bytes + frame.data.byteLength, 0)
}

/// `times` must be in ascending order.
export function steppedFrameMicros(times: number[], shownMicros: number, direction: 1 | -1): number | undefined {
  return direction > 0 ? times.find((time) => time > shownMicros) : times.findLast((time) => time < shownMicros)
}

export type ReviewFetchWindow = { video?: bigint; audio?: bigint }

export type ReviewHost = {
  playedTrack(kind: MediaKind): PlayedTrack | undefined
  playWindow(window: ReviewWindow, session: ReviewSession): Promise<boolean>
  reachedEnd(session: ReviewSession, throughMicros: number | undefined): void
  caughtUp(session: ReviewSession, throughMicros: number | undefined): Promise<void>
  windowStarted(): void
  windowsEnded(): void
  paused(): boolean
  fastForwardDrained(): boolean
  observeLiveGroup(groupId: bigint): void
  resumeLiveForward(): void
  goLive(): void
  seek(captureMicros: number): void
  failed(description: string): void
}

export class ReviewSession {
  readonly originMicros: number
  readonly anchorMicros: number
  playheadMicros: number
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

  /// The capture time one frame step from `shownMicros`, crossing into the neighboring group at
  /// a group's end. `undefined` when no closed group lies on that side.
  async steppedFrame(shownMicros: number, direction: 1 | -1): Promise<number | undefined> {
    const { groups } = this.timeline
    const here = groups.resolveSeekTarget(shownMicros)
    if (!here) {
      return undefined
    }
    const target = steppedFrameMicros(await this.frameTimes(here.groupId), shownMicros, direction)
    if (target !== undefined) {
      return target
    }
    const besideMicros = direction > 0 ? groups.startAfter(here.groupId) : here.captureMicros - 1
    const beside = besideMicros === undefined ? undefined : groups.resolveSeekTarget(besideMicros)
    if (!beside || beside.groupId === here.groupId) {
      return undefined
    }
    return steppedFrameMicros(await this.frameTimes(beside.groupId), shownMicros, direction)
  }

  /// The capture times of a closed group's video frames, in order.
  private async frameTimes(groupId: bigint): Promise<number[]> {
    const window = await this.groupWindow(groupId)
    if (!isReviewWindow(window)) {
      return []
    }
    return window.frames.flatMap(({ captureMicros }) => (captureMicros === undefined ? [] : [captureMicros]))
  }

  private async run(target: GroupMark): Promise<void> {
    let pending = await this.groupWindow(target.groupId)
    let previous: ReviewWindow | undefined
    while (pending && this.isCurrent()) {
      if (pending === END_OF_TRACK) {
        this.host.reachedEnd(this, previous && lastPlayedMicros(previous))
        return
      }
      if (pending === END_OF_LIVE) {
        await this.host.caughtUp(this, previous && lastPlayedMicros(previous))
        return
      }
      if (!isReviewWindow(pending)) {
        this.recover(pending)
        return
      }
      this.fetchWindows.push({ video: pending.frames[0]?.deliveryId, audio: pending.audio[0]?.deliveryId })
      const stepped = this.host.paused()
      const upcoming = stepped ? undefined : this.fetchWindow(pending.nextGroup)
      if (stepped) {
        void this.fetchBeside(pending.start)
      }
      this.behindSeconds = this.timeline.groups.secondsBehindLive(pending.start)
      this.host.windowStarted()
      if (!this.isCurrent()) {
        return
      }
      const played = await this.host.playWindow({ ...pending, audio: this.unplayedAudio(pending.audio) }, this)
      previous = pending
      pending = played ? await (upcoming ?? this.fetchWindow(pending.nextGroup)) : undefined
    }
  }

  private groupWindow(groupId: bigint): Promise<ReviewWindowResult> {
    const video = this.host.playedTrack('video')
    const audio = this.host.playedTrack('audio')
    if (!video && !audio) {
      return Promise.resolve(undefined)
    }
    const tracks = JSON.stringify(
      [video, audio].map(
        (played) => played && [catalogTrackNamespace(played.track, this.context.namespace), played.name]
      )
    )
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
    const subscription = this.subscriptions.get(kind)
    if (!subscription) {
      return undefined
    }
    const namespace = catalogTrackNamespace(subscription.track, this.context.namespace)
    const largest = await sessionOf(this.context).trackStatus(namespace, subscription.name)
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
    if (end === END_OF_TRACK || end === END_OF_LIVE) {
      return end
    }
    const video = this.host.playedTrack('video')
    const sound = this.host.playedTrack('audio')
    const main = video ?? sound
    if (end === undefined || !main) {
      return undefined
    }
    const [fetched, audio] = await Promise.all([
      this.fetch(main, start, end, isCurrent),
      video && sound ? this.fetchAudio(sound, start, end, isCurrent) : Promise.resolve([])
    ])
    if (!fetched || !audio) {
      return undefined
    }
    if (isFetchFailure(fetched) && !fetched.evicted) {
      return { start, ...fetched }
    }
    if (isFetchFailure(audio)) {
      this.context.log('error', `fetch ${sound?.name}: ${audio.description}`)
    }
    const audioFrames = isFetchFailure(audio) ? [] : sortReviewFrames(audio)
    const window = { start, nextGroup: end + 1n, frames: [], audio: audioFrames }
    if (isFetchFailure(fetched) || fetched.length === 0) {
      const description = isFetchFailure(fetched) ? fetched.description : 'no cached objects'
      if (audioFrames.length > 0 || !this.timeline.live) {
        this.context.log('warn', `no ${video ? 'video' : 'audio'} in groups ${start}-${end}: ${description}`)
        return window
      }
      return { start, evicted: true, description }
    }
    const sorted = sortReviewFrames(fetched)
    if (!video) {
      this.context.log('info', `fetched ${sorted.length} audio objects from group ${start}`)
      return { ...window, audio: sorted }
    }
    const [first] = sorted
    if (first.objectId !== 0n) {
      return { start, evicted: true, description: `group ${first.groupId} starts at object ${first.objectId}` }
    }
    this.context.log('info', `fetched ${sorted.length} objects from group ${start}`)
    return { ...window, frames: sorted }
  }

  private fetch(played: PlayedTrack, start: bigint, end: bigint, isCurrent: () => boolean) {
    return fetchFrames(this.context, played, start, end, isCurrent, this.subscriptions.hasReceived(played))
  }

  private async fetchAudio(
    sound: PlayedTrack,
    start: bigint,
    end: bigint,
    isCurrent: () => boolean
  ): Promise<ReviewFrame[] | FetchFailure | undefined> {
    const range = await this.awaitAudioRange(sound, start, end, isCurrent)
    if (!isCurrent()) {
      return undefined
    }
    if (!range) {
      this.context.log('warn', `no audio group covers video groups ${start}-${end}`)
      return []
    }
    return this.fetch(sound, range.start, range.end, isCurrent)
  }

  /// The audio groups of video groups `start` to `end`: the same IDs, or, for
  /// audio whose groups are numbered apart from the video's, the groups at the
  /// video's capture times. Audio of another broadcast than the video is taken
  /// to be numbered apart until a group ID known in both tracks shows otherwise.
  /// When no audio start is known (a recording, CMAF whose decode times are not
  /// wall-clock), the video's group IDs are used.
  private async awaitAudioRange(
    sound: PlayedTrack,
    start: bigint,
    end: bigint,
    isCurrent: () => boolean
  ): Promise<GroupRange | undefined> {
    const { audio, groups } = this.timeline
    const fromMicros = groups.startOf(start)
    const untilMicros = groups.startAfter(end)
    const named = ({ name, track }: PlayedTrack) => namedTrack(name, track, this.context.namespace)
    const played = this.host.playedTrack('video')
    const video = played && named(played)
    const heard = named(sound)
    const fromOtherBroadcast = video !== undefined && video.namespace !== heard.namespace
    const byVideoIds = fromOtherBroadcast
      ? !audio.hasStarts || audio.sharesVideoIds((groupId) => groups.startOf(groupId), false)
      : this.timeline.audioSharesVideoIds(video, heard)
    const byCapture = fromMicros !== undefined && untilMicros !== undefined && !byVideoIds
    const movedOn = () =>
      !groups.live ||
      (byCapture ? audio.closedUntil(untilMicros) : audio.newestGroupId !== undefined && audio.newestGroupId > end)
    const deadline = performance.now() + AUDIO_GROUP_CLOSE_WAIT_MS
    while (isCurrent() && !movedOn() && performance.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, CLOSED_GROUP_POLL_MS))
    }
    return byCapture ? audio.covering(fromMicros, untilMicros) : { start, end }
  }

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

  private async awaitClosedWindowEnd(
    start: bigint,
    groupsAfterStart: bigint,
    isCurrent: () => boolean
  ): Promise<bigint | typeof END_OF_TRACK | typeof END_OF_LIVE | undefined> {
    while (isCurrent()) {
      const newestClosed = this.timeline.groups.newestClosed
      if (newestClosed && start <= newestClosed.groupId) {
        const bounded = start + groupsAfterStart
        return bounded < newestClosed.groupId ? bounded : newestClosed.groupId
      }
      if (!this.timeline.live) {
        return END_OF_TRACK
      }
      if (newestClosed && this.timeline.groups.latest?.groupId === newestClosed.groupId) {
        return END_OF_LIVE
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

function lastPlayedMicros(window: ReviewWindow): number | undefined {
  const frames = window.frames.length > 0 ? window.frames : window.audio
  const captures = frames.flatMap(({ captureMicros }) => (captureMicros === undefined ? [] : [captureMicros]))
  return captures.length > 0 ? Math.max(...captures) : undefined
}

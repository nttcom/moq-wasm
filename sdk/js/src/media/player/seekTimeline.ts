import { AudioGroups } from './audioGroups'
import { MediaTimeline } from './mediaTimeline'
import { type GroupTimelineState, GroupTimeline } from './rewind'
import { RELAY_CACHE_TTL_MICROS } from './streamConventions'
import type { MediaCatalogTrack } from '../catalog'

const MICROS_PER_SECOND = 1_000_000
const MICROS_PER_MILLI = 1_000

export type SeekAxis = {
  /// The right end: the live edge, or the end of a broadcast that is not live.
  /// While live, the live edge advances with the wall clock through silence.
  liveEdgeSeconds: number
  replayableStartSeconds: number
  /// The left end of a broadcast that is not live: its first group. `undefined`
  /// while live, since a live media timeline does not say when the broadcast
  /// started.
  broadcastStartSeconds: number | undefined
  /// Length of the replayable window. While live, groups age out behind the
  /// live edge as it advances through silence, so this can shrink to 0.
  replayableSeconds: number
  seekable: boolean
}

export class SeekTimeline {
  readonly groups = new GroupTimeline(RELAY_CACHE_TTL_MICROS)
  readonly media = new MediaTimeline()
  readonly audio = new AudioGroups()
  private mediaTrack: { name: string; depends: string[] } | undefined
  private durationMicros: number | undefined

  get mediaTimelineTrackName(): string | undefined {
    return this.mediaTrack?.name
  }

  get live(): boolean {
    return this.groups.live
  }

  applyCatalogTracks(tracks: MediaCatalogTrack[]): void {
    this.groups.live = tracks.length === 0 || tracks.some((track) => track.isLive !== false)
    const durationMs = Math.max(...tracks.map(({ trackDuration }) => trackDuration ?? 0))
    this.durationMicros = this.groups.live || durationMs === 0 ? undefined : durationMs * MICROS_PER_MILLI
  }

  followMediaTimeline(track: MediaCatalogTrack): boolean {
    if (this.mediaTrack) {
      if (this.mediaTrack.name === track.name) {
        this.mediaTrack.depends = track.depends ?? []
      }
      return false
    }
    this.mediaTrack = { name: track.name, depends: track.depends ?? [] }
    return true
  }

  forgetMediaTimeline(): void {
    this.mediaTrack = undefined
  }

  replaceMediaTimeline(document: string, videoTrackName: string | undefined): void {
    this.media.replace(document)
    this.groups.replaceListed(this.stampedByMediaTimeline(videoTrackName) ? this.media.groupMarks() : [])
  }

  stampedByMediaTimeline(trackName: string | undefined): boolean {
    return trackName !== undefined && (this.mediaTrack?.depends.includes(trackName) ?? false)
  }

  audioSharesVideoIds(videoTrackName: string | undefined, audioTrackName: string): boolean {
    if (this.stampedByMediaTimeline(videoTrackName) && this.stampedByMediaTimeline(audioTrackName)) {
      return true
    }
    return this.audio.sharesVideoIds((groupId) => this.groups.startOf(groupId))
  }

  reset(): void {
    this.groups.reset()
    this.groups.live = true
    this.durationMicros = undefined
    this.media.reset()
    this.mediaTrack = undefined
    this.audio.reset()
  }

  /// Clamps a live position to the oldest retained group: a relative skip
  /// back from the start of the window restarts that group instead of asking
  /// `resolveSeekTarget` for a position in the aged-out part. A broadcast
  /// that is not live, or a live timeline with no group, is left alone.
  clampToReplayableStart(captureMicros: number): number {
    const oldest = this.groups.oldest
    return this.live && oldest ? Math.max(captureMicros, oldest.captureMicros) : captureMicros
  }

  /// The capture time at or past which a live seek goes live: the start of the
  /// newest group, which may still be open, or the live edge with no group.
  liveSeekBoundaryMicros(): number | undefined {
    return this.live ? this.groups.liveSeekBoundaryMicros : undefined
  }

  /// Where a skip back from live lands: the requested capture time, unless the
  /// target is past the newest group's start and no live object has arrived
  /// past it (silence after an idle newest group, or an audio-only group with
  /// no data past the target). Then it lands at the newest closed group's
  /// start so the last replayable group plays instead of going live. A skip
  /// back inside the data an open newest group has received keeps the target.
  skipBackFromLiveMicros(targetMicros: number): number {
    const boundary = this.liveSeekBoundaryMicros()
    if (boundary === undefined || targetMicros < boundary) {
      return targetMicros
    }
    const latestObject = this.latestLiveObjectMicros()
    if (latestObject !== undefined && latestObject > targetMicros) {
      return targetMicros
    }
    return this.groups.newestClosed?.captureMicros ?? targetMicros
  }

  private latestLiveObjectMicros(): number | undefined {
    const liveEdge = this.groups.liveEdgeMicros
    const latestObjects = [this.groups.latestLiveObjectMicros, this.audio.latestLiveObjectMicros].filter(
      (captureMicros): captureMicros is number =>
        captureMicros !== undefined && (liveEdge === undefined || captureMicros <= liveEdge)
    )
    return latestObjects.length === 0 ? undefined : Math.max(...latestObjects)
  }

  axis(): SeekAxis {
    const snapshot = this.groups.snapshot()
    if (!this.live) {
      return this.vodAxis(snapshot)
    }
    const liveEdgeMicros = snapshot.liveEdgeMicros
    if (liveEdgeMicros === undefined) {
      return {
        liveEdgeSeconds: 0,
        replayableStartSeconds: 0,
        broadcastStartSeconds: undefined,
        replayableSeconds: 0,
        seekable: false
      }
    }
    const replayableStartMicros = snapshot.oldest?.captureMicros ?? liveEdgeMicros
    const replayableMicros = Math.max(0, liveEdgeMicros - replayableStartMicros)
    return {
      liveEdgeSeconds: liveEdgeMicros / MICROS_PER_SECOND,
      replayableStartSeconds: replayableStartMicros / MICROS_PER_SECOND,
      broadcastStartSeconds: undefined,
      replayableSeconds: replayableMicros / MICROS_PER_SECOND,
      seekable: snapshot.newestClosed !== undefined && replayableMicros > 0
    }
  }

  private vodAxis(snapshot: GroupTimelineState): SeekAxis {
    const startMicros = this.media.groupMarks()[0]?.captureMicros
    const { oldest, latest } = snapshot
    if (startMicros === undefined || !oldest || !latest) {
      return {
        liveEdgeSeconds: 0,
        replayableStartSeconds: 0,
        broadcastStartSeconds: undefined,
        replayableSeconds: 0,
        seekable: false
      }
    }
    const endMicros = this.durationMicros === undefined ? latest.captureMicros : startMicros + this.durationMicros
    return {
      liveEdgeSeconds: endMicros / MICROS_PER_SECOND,
      replayableStartSeconds: oldest.captureMicros / MICROS_PER_SECOND,
      broadcastStartSeconds: startMicros / MICROS_PER_SECOND,
      replayableSeconds: (endMicros - oldest.captureMicros) / MICROS_PER_SECOND,
      seekable: true
    }
  }
}

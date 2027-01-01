import { type GroupLink, type GroupMember, type PlayableRange, groupMemberOf } from './groupMember'
import type { LivePlayer } from './livePlayer'
import { callPage } from '../internal/callPage'
import { ReviewClock } from './reviewClock'
import type { RecordedEvent } from '../recordedEvents'
import { type ShownRecordedEvents, shownRecordedEvents } from './shownRecordedEvents'

const MICROS_PER_SECOND = 1_000_000
const PLACE_INTERVAL_MS = 250

/// What a callback throws is reported with `reportError`, as an exception of
/// an event listener is, and the group goes on as if it had returned.
export type PlaybackGroupCallbacks = {
  /// Called when the mode, the pause or the end changes, and on every seek;
  /// the position moves on without a call.
  onStateChange(): void
}

export type PlaybackGroupState = {
  mode: 'live' | 'review'
  /// The capture timestamp, in microseconds, every player in range presents;
  /// undefined while live.
  positionMicros: number | undefined
  paused: boolean
  /// Set once every player is VOD and the position has passed the end of
  /// every range and the last added event; ending pauses the group. A VOD
  /// player whose `mediaTimelineStatus` is `mediaTimelineError` is not waited
  /// for; one still loading is.
  ended: boolean
  /// From the earliest start to the latest end of the players' ranges and the
  /// added events (a live player's range ends at its live edge); undefined
  /// until one is known.
  range: { startMicros: number; endMicros: number } | undefined
}

type Entry = { member: GroupMember; placement: 'live' | 'aligned' | 'held' | undefined }

/// Plays several `LivePlayer`s at one position, on one clock and one
/// AudioContext (the one any of them was given, otherwise the clock's own):
/// a meeting rewound for everyone, or a recorded meeting played
/// back with everyone in step. The position is the LOC capture timestamp,
/// which the publishers stamp from one wall clock. While live, each player
/// plays at its own live edge; the players are aligned only while rewinding
/// and while playing VOD.
///
/// A player in the group is operated through it: its own `seek`, `skip`,
/// `goLive` and `setPaused` act on the whole group. To rewind one player
/// alone, remove it; adding it back aligns it to the group's position.
/// A player whose range does not cover the position fetches nothing and
/// reports `inRange: false` until the position reaches its range. This lets a
/// participant who joined late, left early or rejoined under another
/// namespace play only for its part.
export class PlaybackGroup {
  private readonly clock = new ReviewClock()
  private readonly members = new Map<LivePlayer, Entry>()
  private events: NonNullable<PlaybackGroupState['range']> | undefined
  private reviewing = false
  private paused = false
  private ended = false
  private timer: ReturnType<typeof setTimeout> | undefined

  constructor(private readonly callbacks?: PlaybackGroupCallbacks) {}

  get state(): PlaybackGroupState {
    const ranges = this.ranges()
    return {
      mode: this.reviewing ? 'review' : 'live',
      positionMicros: this.reviewing ? this.clock.positionMicros() : undefined,
      paused: this.paused,
      ended: this.ended,
      range:
        ranges.length > 0
          ? {
              startMicros: Math.min(...ranges.map(({ startMicros }) => startMicros)),
              endMicros: Math.max(...ranges.map(({ endMicros }) => endMicros))
            }
          : undefined
    }
  }

  /// The player takes the group's pause and position. A VOD player joining a
  /// live group starts the group at the earliest start of the known ranges,
  /// the same way a VOD player starts once its media timeline arrives. Added
  /// to an ended group, the player leaves it paused, and clears `state.ended`
  /// once its range is known to reach past the position. Throws when the
  /// player is in another group, or was given another
  /// `LivePlayerOptions.audioContext` than a player in this group.
  add(player: LivePlayer): void {
    if (this.members.has(player)) {
      return
    }
    const entry: Entry = { member: groupMemberOf(player), placement: undefined }
    const groupContext = this.pageAudioContext()
    const { audioContext } = entry.member
    if (groupContext && audioContext && audioContext !== groupContext) {
      throw new Error('the players in a PlaybackGroup must be given the same audioContext')
    }
    entry.member.join(this.linkFor(player, entry))
    this.members.set(player, entry)
    this.clock.usePageContext(audioContext ?? groupContext)
    entry.member.setPaused(this.paused)
    if (!this.reviewing && entry.member.range()?.live === false) {
      this.seek(0)
      return
    }
    this.place(entry)
    this.clearEnd()
    this.watch()
    this.changed()
  }

  /// Widens the group's range to the times of recorded events, such as those
  /// of a participant who only chatted and has no player: a seek before every
  /// player's range plays from the earliest event, and the group ends only
  /// past the last. Like a VOD player joining, events added to a group with
  /// no live player start it at the earliest start, and a group that ended
  /// before the new last event is no longer ended.
  addEvents(events: readonly RecordedEvent[]): void {
    if (events.length === 0) {
      return
    }
    let { startMicros, endMicros } = this.events ?? { startMicros: Infinity, endMicros: -Infinity }
    for (const { atMicros } of events) {
      startMicros = Math.min(startMicros, atMicros)
      endMicros = Math.max(endMicros, atMicros)
    }
    this.events = { startMicros, endMicros }
    if (!this.reviewing && !this.hasLivePlayer()) {
      this.seek(0)
      return
    }
    this.clearEnd()
    this.watch()
    this.changed()
  }

  /// The player plays on alone from the group's position. The AudioContext the
  /// group made is closed once the last player leaves; one given by the page
  /// stays open.
  remove(player: LivePlayer): void {
    const entry = this.members.get(player)
    if (!entry) {
      return
    }
    this.members.delete(player)
    this.clock.usePageContext(this.pageAudioContext())
    entry.member.leave(this.state.positionMicros)
    if (this.members.size === 0) {
      this.clock.close()
    }
    this.changed()
  }

  /// Resuming a group that has ended plays it from the start.
  play(): void {
    this.setPaused(false)
  }

  /// Every player holds its picture, and a seek or skip keeps the pause.
  pause(): void {
    this.setPaused(true)
  }

  /// The recorded events shown at the group's current position
  /// (`state.positionMicros`), or at `positionMicros` when given: every event
  /// at or before it, in time order (for a chat or transcript list), and each
  /// speaker's latest transcript utterance from the preceding 4 s (for
  /// captions). Empty while the position is undefined.
  shownEvents(events: readonly RecordedEvent[], positionMicros = this.state.positionMicros): ShownRecordedEvents {
    return shownRecordedEvents(events, positionMicros)
  }

  /// A position at or past the end of every live player's range (its live
  /// edge, or the start of its newest open group), including
  /// `Number.POSITIVE_INFINITY` to always go live, goes live. A seek keeps the
  /// pause, including when it takes the group live; `goLive()` resumes. While
  /// the group cannot go live (see `goLive()`), such a position does nothing. One
  /// before every player's range plays from the earliest start. Each player
  /// whose range covers the position plays from it; the others hold.
  seek(captureMicros: number): void {
    const ranges = this.ranges()
    if (ranges.length === 0) {
      return
    }
    const liveEdges = ranges.filter(({ live }) => live).map(({ endMicros }) => endMicros)
    if (liveEdges.length > 0 && liveEdges.every((edgeMicros) => captureMicros >= edgeMicros)) {
      if (this.canGoLive()) {
        this.enterLive()
      }
      return
    }
    const positionMicros = Math.max(captureMicros, Math.min(...ranges.map(({ startMicros }) => startMicros)))
    this.reviewing = true
    this.ended = false
    this.clock.anchor(positionMicros, this.paused)
    this.placeAll()
    this.watch()
    this.changed()
  }

  /// Skips from the position, or while live from the newest position a player
  /// shows, landing a live skip back in silence at the newest closed group
  /// like a standalone player. A skip keeps the pause.
  skip(seconds: number): void {
    const fromMicros = this.reviewing ? this.clock.positionMicros() : this.newestLivePositionMicros()
    if (fromMicros === undefined) {
      return
    }
    let targetMicros = fromMicros + seconds * MICROS_PER_SECOND
    if (!this.reviewing && seconds < 0) {
      const adjusted = [...this.members.values()].map(({ member }) => member.skipBackFromLiveMicros(targetMicros))
      targetMicros = Math.max(...adjusted)
    }
    this.seek(targetMicros)
  }

  /// Takes the group live and resumes playback. Does nothing while a player
  /// is VOD, or once events were added to a group with no live player: neither
  /// has a live edge.
  goLive(): void {
    if (!this.canGoLive()) {
      return
    }
    this.paused = false
    this.enterLive()
  }

  private canGoLive(): boolean {
    return (
      !(this.events && !this.hasLivePlayer()) &&
      ![...this.members.values()].some(({ member }) => member.range()?.live === false)
    )
  }

  private enterLive(): void {
    this.reviewing = false
    this.ended = false
    this.clock.reset()
    this.placeAll()
    this.changed()
  }

  private setPaused(paused: boolean): void {
    const restart = !paused && this.ended
    this.paused = paused
    if (this.reviewing) {
      this.clock.setPaused(paused)
    }
    for (const { member } of this.members.values()) {
      member.setPaused(paused)
    }
    if (restart) {
      this.ended = false
      if (this.ranges().length > 0) {
        this.seek(0)
        return
      }
    }
    this.changed()
  }

  private place(entry: Entry): void {
    const { member, placement } = entry
    if (!this.reviewing) {
      if (placement !== 'live') {
        entry.placement = 'live'
        member.goLive(this.paused)
        member.setPaused(this.paused)
      }
      return
    }
    const positionMicros = this.clock.positionMicros()
    if (positionMicros === undefined) {
      return
    }
    const range = member.range()
    if (placement === 'aligned') {
      if (!range || (!range.live && positionMicros > range.endMicros)) {
        entry.placement = 'held'
        member.hold(positionMicros)
      }
      return
    }
    if (range && covers(range, positionMicros)) {
      entry.placement = 'aligned'
      member.align(positionMicros)
    } else if (placement !== 'held') {
      entry.placement = 'held'
      member.hold(positionMicros)
    }
  }

  private placeAll(): void {
    for (const entry of this.members.values()) {
      entry.placement = undefined
      this.place(entry)
    }
  }

  private watch(): void {
    if (this.timer !== undefined || !this.reviewing || (this.members.size === 0 && !this.events)) {
      return
    }
    this.timer = setTimeout(() => {
      this.timer = undefined
      if (!this.reviewing) {
        return
      }
      for (const entry of this.members.values()) {
        this.place(entry)
      }
      if (this.clearEnd()) {
        this.changed()
      }
      this.endIfPastEveryRange()
      this.watch()
    }, PLACE_INTERVAL_MS)
  }

  private endIfPastEveryRange(): void {
    const positionMicros = this.clock.positionMicros()
    if (this.ended || this.paused || positionMicros === undefined) {
      return
    }
    if (this.pastEveryRange(positionMicros)) {
      this.ended = true
      this.setPaused(true)
    }
  }

  private pastEveryRange(positionMicros: number): boolean {
    const ranges = this.endingRanges()
    return (
      ranges.length > 0 &&
      ranges.every((range) => range !== undefined && !range.live && positionMicros >= range.endMicros)
    )
  }

  /// A range still loading does not clear the end: it may turn out to be over,
  /// and `play` restarts only an ended group.
  private clearEnd(): boolean {
    const positionMicros = this.clock.positionMicros()
    if (
      !this.ended ||
      positionMicros === undefined ||
      !this.endingRanges().some((range) => range && (range.live || positionMicros < range.endMicros))
    ) {
      return false
    }
    this.ended = false
    return true
  }

  /// The ranges that decide the end: `undefined` while one loads, and none from
  /// a player whose range failed to load.
  private endingRanges(): (PlayableRange | undefined)[] {
    const ranges = [...this.members.values()]
      .filter(({ member }) => !member.rangeFailed())
      .map(({ member }) => member.range())
    return this.events ? [...ranges, { ...this.events, live: false }] : ranges
  }

  private hasLivePlayer(): boolean {
    return [...this.members.values()].some(({ member }) => member.range()?.live === true)
  }

  private pageAudioContext(): AudioContext | undefined {
    return [...this.members.values()].find(({ member }) => member.audioContext)?.member.audioContext
  }

  private ranges(): PlayableRange[] {
    const ranges = [...this.members.values()].flatMap(({ member }) => member.range() ?? [])
    return this.events ? [...ranges, { ...this.events, live: false }] : ranges
  }

  private newestLivePositionMicros(): number | undefined {
    const positions = [...this.members.values()].flatMap(({ member }) => member.livePositionMicros() ?? [])
    return positions.length > 0 ? Math.max(...positions) : undefined
  }

  private linkFor(player: LivePlayer, entry: Entry): GroupLink {
    return {
      clock: this.clock,
      seek: (captureMicros) => this.seek(captureMicros),
      skip: (seconds) => this.skip(seconds),
      goLive: () => this.goLive(),
      setPaused: (paused) => this.setPaused(paused),
      placeAgain: () => {
        entry.placement = undefined
        this.place(entry)
      },
      leave: () => this.remove(player)
    }
  }

  private changed(): void {
    callPage(() => this.callbacks?.onStateChange())
  }
}

function covers(range: PlayableRange, positionMicros: number): boolean {
  return positionMicros >= range.startMicros && (range.live || positionMicros <= range.endMicros)
}

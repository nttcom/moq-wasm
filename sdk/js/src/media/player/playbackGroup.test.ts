import { expect, test } from '@playwright/test'
import { type GroupLink, type GroupMember, type PlayableRange, registerGroupMember } from './groupMember'
import type { LivePlayer } from './livePlayer'
import { PlaybackGroup } from './playbackGroup'
import type { RecordedEvent } from '../recordedEvents'
import { type FakeAudioContext, FakeMediaEnvironment } from './testing/fakeMediaEnvironment'
import { collectReportedErrors } from '../internal/testing/reportedErrors'

const SECOND = 1_000_000
const T0 = 1_759_924_100_000_000
type Call = { kind: 'live' | 'align' | 'hold' | 'leave'; positionMicros?: number }

class FakeMember implements GroupMember {
  readonly calls: Call[] = []
  link: GroupLink | undefined
  paused = false
  audioContext: AudioContext | undefined
  failed = false
  holdsClock = false

  constructor(
    public playable: PlayableRange | undefined,
    public shownMicros?: number
  ) {}

  range(): PlayableRange | undefined {
    return this.playable
  }

  rangeFailed(): boolean {
    return this.failed
  }

  livePositionMicros(): number | undefined {
    return this.shownMicros
  }

  join(link: GroupLink): void {
    this.link = link
  }

  leave(positionMicros: number | undefined): void {
    this.calls.push({ kind: 'leave', positionMicros })
  }

  goLive(_keepPaused: boolean): void {
    this.calls.push({ kind: 'live' })
  }

  skipBackFromLiveMicros(targetMicros: number): number {
    return this.liveSkipTargetMicros ?? targetMicros
  }

  liveSkipTargetMicros: number | undefined

  align(positionMicros: number): void {
    this.calls.push({ kind: 'align', positionMicros })
    if (this.holdsClock) {
      this.link?.clock.follow(this)
      this.link?.clock.hold(this)
    }
  }

  followPause(): void {}

  followStart(): void {}

  hold(positionMicros: number): void {
    this.calls.push({ kind: 'hold', positionMicros })
  }

  setPaused(paused: boolean): void {
    this.paused = paused
  }

  get kinds(): Call['kind'][] {
    return this.calls.map(({ kind }) => kind)
  }

  get last(): Call | undefined {
    return this.calls.at(-1)
  }
}

function vod(startSeconds: number, endSeconds: number): PlayableRange {
  return { startMicros: T0 + startSeconds * SECOND, endMicros: T0 + endSeconds * SECOND, live: false }
}

function live(startSeconds: number, edgeSeconds: number): PlayableRange {
  return { startMicros: T0 + startSeconds * SECOND, endMicros: T0 + edgeSeconds * SECOND, live: true }
}

function fakePlayer(member: FakeMember): LivePlayer {
  const player = {} as LivePlayer
  registerGroupMember(player, member)
  return player
}

function groupOf(...members: FakeMember[]): PlaybackGroup {
  const group = new PlaybackGroup()
  for (const member of members) {
    group.add(fakePlayer(member))
  }
  return group
}

const reported = collectReportedErrors()
let environment: FakeMediaEnvironment

test.beforeEach(() => {
  environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
})

test.afterEach(() => {
  environment.uninstall()
})

function advanceSeconds(seconds: number): void {
  environment.advanceTo(environment.nowMs + seconds * 1_000)
}

test('a VOD player joining starts the group at its start, and a later range holds until the position reaches it', () => {
  // Arrange
  const first = new FakeMember(vod(0, 60))
  const lateJoiner = new FakeMember(vod(1, 60))
  const group = groupOf(first, lateJoiner)

  // Act
  advanceSeconds(1.5)

  // Assert: the late joiner plays from where the group has got to, checked every 250 ms
  expect(first.calls).toEqual([{ kind: 'align', positionMicros: T0 }])
  expect(lateJoiner.kinds).toEqual(['hold', 'align'])
  expect(lateJoiner.last?.positionMicros).toBeGreaterThanOrEqual(T0 + SECOND)
  expect(lateJoiner.last?.positionMicros).toBeLessThan(T0 + 1.25 * SECOND)
  expect(group.state.mode).toBe('review')
})

test('a VOD group whose player holds the clock does not end until it releases the clock and plays out its range', () => {
  // Arrange
  const member = new FakeMember(vod(0, 1))
  member.holdsClock = true
  const group = groupOf(member)
  advanceSeconds(1.5)

  // Act: release the clock after holding it past the 1 s range
  const whileHeld = group.state
  member.link!.clock.release(member)
  const onRelease = group.state
  advanceSeconds(1.5)

  // Assert
  expect(whileHeld).toMatchObject({ ended: false, paused: false, positionMicros: T0 })
  expect(onRelease).toMatchObject({ ended: false, paused: false })
  expect(group.state).toMatchObject({ ended: true, paused: true })
})

test('a player is held once the position passes the end of its VOD range', () => {
  // Arrange
  const stays = new FakeMember(vod(0, 60))
  const earlyLeaver = new FakeMember(vod(0, 1))
  groupOf(stays, earlyLeaver)

  // Act
  advanceSeconds(1.5)

  // Assert
  expect(stays.kinds).toEqual(['align'])
  expect(earlyLeaver.kinds).toEqual(['align', 'hold'])
})

test('the group ends and pauses once the position passes the end of every player', () => {
  // Arrange
  const short = new FakeMember(vod(0, 1))
  const shorter = new FakeMember(vod(0, 0.5))
  const group = groupOf(short, shorter)

  // Act
  advanceSeconds(1.5)

  // Assert
  expect(group.state).toMatchObject({ mode: 'review', ended: true, paused: true })
  expect([short.paused, shorter.paused]).toEqual([true, true])
})

test('playing a group that has ended plays it from the start', () => {
  // Arrange
  const member = new FakeMember(vod(0, 1))
  const group = groupOf(member)
  advanceSeconds(1.5)

  // Act
  group.play()

  // Assert
  expect(group.state).toMatchObject({ ended: false, paused: false, positionMicros: T0 })
  expect(member.last).toEqual({ kind: 'align', positionMicros: T0 })
  expect(member.paused).toBe(false)
})

test('a seek aligns the players whose range covers it, holds the others, and starts no earlier than the earliest range', () => {
  // Arrange
  const early = new FakeMember(live(2, 60))
  const late = new FakeMember(live(5, 60))
  const group = groupOf(early, late)

  // Act
  group.seek(T0)

  // Assert
  expect(group.state.positionMicros).toBe(T0 + 2 * SECOND)
  expect(early.last).toEqual({ kind: 'align', positionMicros: T0 + 2 * SECOND })
  expect(late.last).toEqual({ kind: 'hold', positionMicros: T0 + 2 * SECOND })
})

test('a skip while live rewinds every player from the newest position one shows', () => {
  // Arrange
  const behind = new FakeMember(live(0, 60), T0 + 58 * SECOND)
  const ahead = new FakeMember(live(0, 60), T0 + 59 * SECOND)
  const group = groupOf(behind, ahead)

  // Act
  group.skip(-10)

  // Assert
  expect(group.state).toMatchObject({ mode: 'review', positionMicros: T0 + 49 * SECOND })
  expect([behind.last, ahead.last]).toEqual([
    { kind: 'align', positionMicros: T0 + 49 * SECOND },
    { kind: 'align', positionMicros: T0 + 49 * SECOND }
  ])
})

test('a skip while live lets each player snap a silent skip back to its newest closed group', () => {
  // Arrange: a live player whose newest group is idle after the closed group at 30 s
  const member = new FakeMember(live(0, 60), T0 + 58 * SECOND)
  member.liveSkipTargetMicros = T0 + 30 * SECOND
  const group = groupOf(member)

  // Act
  group.skip(-10)

  // Assert: the group seeks to the snapped position in review instead of going live
  expect(group.state).toMatchObject({ mode: 'review', positionMicros: T0 + 30 * SECOND })
  expect(member.last).toEqual({ kind: 'align', positionMicros: T0 + 30 * SECOND })
})

test('a skip while live stays at the target when any player does not snap a silent skip back', () => {
  // Arrange: one player snaps and another keeps the target (it has data past it)
  const silent = new FakeMember(live(0, 60), T0 + 58 * SECOND)
  silent.liveSkipTargetMicros = T0 + 30 * SECOND
  const active = new FakeMember(live(0, 60), T0 + 58 * SECOND)
  const group = groupOf(silent, active)

  // Act
  group.skip(-10)

  // Assert: the group takes the unadjusted target
  expect(group.state).toMatchObject({ mode: 'review', positionMicros: T0 + 48 * SECOND })
})

test('a seek at or past the live edge of every live player takes them live, each at its own edge', () => {
  // Arrange
  const first = new FakeMember(live(0, 60))
  const second = new FakeMember(live(0, 59))
  const group = groupOf(first, second)
  group.seek(T0 + 30 * SECOND)

  // Act
  group.seek(T0 + 60 * SECOND)

  // Assert
  expect(group.state).toMatchObject({ mode: 'live', positionMicros: undefined })
  expect([first.kinds, second.kinds]).toEqual([
    ['live', 'align', 'live'],
    ['live', 'align', 'live']
  ])
})

test('a seek at the live edge of a paused group keeps the pause while goLive resumes', () => {
  // Arrange: the group is reviewing and paused
  const member = new FakeMember(live(0, 60))
  const group = groupOf(member)
  group.seek(T0 + 30 * SECOND)
  group.pause()

  // Act: a seek to the live edge takes the group live
  group.seek(T0 + 60 * SECOND)

  // Assert
  expect(group.state).toMatchObject({ mode: 'live', paused: true })
  expect(member.paused).toBe(true)

  // Act: an explicit goLive resumes
  group.goLive()

  // Assert
  expect(group.state).toMatchObject({ mode: 'live', paused: false })
  expect(member.paused).toBe(false)
})

test('a skip from review that reaches the live edge of a paused group keeps the pause', () => {
  // Arrange: the group is reviewing and paused
  const member = new FakeMember(live(0, 60))
  const group = groupOf(member)
  group.seek(T0 + 30 * SECOND)
  group.pause()

  // Act
  group.skip(40)

  // Assert
  expect(group.state).toMatchObject({ mode: 'live', paused: true })
  expect(member.paused).toBe(true)
})

test('goLive does nothing while a player is VOD', () => {
  // Arrange
  const member = new FakeMember(vod(0, 60))
  const group = groupOf(member)

  // Act
  group.goLive()

  // Assert
  expect(group.state.mode).toBe('review')
  expect(member.kinds).toEqual(['align'])
})

test('a seek past every live edge does nothing while a player is VOD', () => {
  // Arrange
  const liveMember = new FakeMember(live(0, 60))
  const vodMember = new FakeMember(vod(0, 30))
  const group = groupOf(liveMember, vodMember)
  const vodBefore = vodMember.kinds.length
  const liveBefore = liveMember.kinds.length

  // Act
  group.seek(Number.POSITIVE_INFINITY)

  // Assert
  expect(vodMember.kinds.slice(vodBefore)).toEqual([])
  expect(liveMember.kinds.slice(liveBefore)).toEqual([])
})

test('a player added while the group reviews is aligned to its position and takes its pause', () => {
  // Arrange
  const member = new FakeMember(live(0, 60))
  const group = groupOf(member)
  group.seek(T0 + 30 * SECOND)
  group.pause()
  const added = new FakeMember(live(0, 60))

  // Act
  group.add(fakePlayer(added))

  // Assert
  expect(added.calls).toEqual([{ kind: 'align', positionMicros: T0 + 30 * SECOND }])
  expect(added.paused).toBe(true)
})

test('a removed player is told the position to play on from alone, and the group stops placing it', () => {
  // Arrange
  const stays = new FakeMember(live(0, 60))
  const leaves = new FakeMember(live(0, 60))
  const leavingPlayer = fakePlayer(leaves)
  const group = new PlaybackGroup()
  group.add(fakePlayer(stays))
  group.add(leavingPlayer)
  group.seek(T0 + 30 * SECOND)
  group.pause()

  // Act
  group.remove(leavingPlayer)
  group.seek(T0 + 40 * SECOND)

  // Assert
  expect(leaves.calls.slice(-2)).toEqual([
    { kind: 'align', positionMicros: T0 + 30 * SECOND },
    { kind: 'leave', positionMicros: T0 + 30 * SECOND }
  ])
  expect(stays.last).toEqual({ kind: 'align', positionMicros: T0 + 40 * SECOND })
})

test('the group closes the context it made when the last player leaves, and makes a new one for a later player', () => {
  // Arrange
  const first = new FakeMember(live(0, 60))
  const second = new FakeMember(live(0, 60))
  const firstPlayer = fakePlayer(first)
  const secondPlayer = fakePlayer(second)
  const group = new PlaybackGroup()
  group.add(firstPlayer)
  group.add(secondPlayer)
  const context = first.link!.clock.audioContext(48_000) as FakeAudioContext
  expect(environment.audioContexts).toEqual([context])
  expect(context.lifecycleCalls).toEqual([])

  // Act
  group.remove(firstPlayer)
  const whileOneRemains = [...context.lifecycleCalls]
  group.remove(secondPlayer)

  // Assert
  expect(whileOneRemains).toEqual([])
  expect(context.lifecycleCalls).toEqual(['close'])

  // Act
  const added = new FakeMember(live(0, 60))
  group.add(fakePlayer(added))
  const next = added.link!.clock.audioContext(48_000) as FakeAudioContext

  // Assert
  expect(next).not.toBe(context)
  expect(next.lifecycleCalls).toEqual([])
})

test('a context given by the page is never closed when every player leaves', () => {
  // Arrange
  const pageContext = new AudioContext({ sampleRate: 48_000 }) as FakeAudioContext
  const member = new FakeMember(live(0, 60))
  member.audioContext = pageContext
  const player = fakePlayer(member)
  const group = new PlaybackGroup()
  group.add(player)
  expect(member.link!.clock.audioContext(48_000)).toBe(pageContext)

  // Act
  group.remove(player)

  // Assert
  expect(pageContext.lifecycleCalls).toEqual([])
})

test('pausing stops the position and pauses every player', () => {
  // Arrange
  const first = new FakeMember(live(0, 60))
  const second = new FakeMember(live(0, 60))
  const group = groupOf(first, second)
  group.seek(T0 + 30 * SECOND)
  advanceSeconds(1)
  const pausedAt = group.state.positionMicros ?? 0

  // Act
  group.pause()
  advanceSeconds(2)

  // Assert
  expect(pausedAt).toBeGreaterThan(T0 + 30 * SECOND)
  expect(group.state.positionMicros).toBe(pausedAt)
  expect([first.paused, second.paused]).toEqual([true, true])
})

test('a player that loses its place, as when its range is evicted, is placed again', () => {
  // Arrange
  const member = new FakeMember(live(0, 60))
  groupOf(member)
  member.link?.seek(T0 + 30 * SECOND)
  member.playable = live(40, 60)

  // Act
  member.link?.placeAgain()

  // Assert
  expect(member.last).toEqual({ kind: 'hold', positionMicros: T0 + 30 * SECOND })
})

test('an onStateChange that throws is reported, and the group still places its players and ends', () => {
  // Arrange
  const error = new Error('onStateChange bug')
  const member = new FakeMember(vod(0, 1))
  const group = new PlaybackGroup({
    onStateChange: () => {
      throw error
    }
  })
  group.add(fakePlayer(member))

  // Act
  group.seek(T0 + 0.5 * SECOND)
  advanceSeconds(1)

  // Assert: told on the add, the seek and the end; the player is held past its end
  expect(reported).toEqual([error, error, error])
  expect(member.kinds.slice(-2)).toEqual(['align', 'hold'])
  expect(group.state).toMatchObject({ ended: true, paused: true })
})

test('the group plays through the context its players were given, and refuses a player given another', () => {
  // Arrange
  const pageContext = new AudioContext({ sampleRate: 48_000 })
  const given = new FakeMember(live(0, 10))
  given.audioContext = pageContext
  const other = new FakeMember(live(0, 10))
  other.audioContext = new AudioContext({ sampleRate: 48_000 })
  const plain = new FakeMember(live(0, 10))
  const group = groupOf(given)

  // Act
  group.add(fakePlayer(plain))
  const addOther = () => group.add(fakePlayer(other))

  // Assert
  expect(addOther).toThrow('the same audioContext')
  expect(other.link).toBeUndefined()
  expect(plain.link?.clock.audioContext(44_100)).toBe(pageContext)
})

test("shownEvents gives the events up to the position and each speaker's caption from the preceding four seconds", () => {
  // Arrange: events of a recording, media time in microseconds, out of order
  const events: RecordedEvent[] = [
    {
      atMicros: T0 + 1 * SECOND,
      eventType: 'com.example.chat.v1',
      participant: 'alice',
      data: { text: 'hello' },
      kind: 'chat',
      speaker: 'alice',
      text: 'hello'
    },
    {
      atMicros: T0 + SECOND / 2,
      eventType: 'com.example.reaction.v1',
      participant: 'alice',
      data: '👍',
      speaker: 'alice'
    },
    {
      atMicros: T0,
      eventType: 'io.skyway.research.moqt.transcript.v1',
      participant: 'alice',
      data: { speaker: 'alice', text: 'first' },
      kind: 'transcript',
      speaker: 'alice',
      text: 'first'
    },
    {
      atMicros: T0 + 1 * SECOND,
      eventType: 'io.skyway.research.moqt.transcript.v1',
      participant: 'alice',
      data: { speaker: 'alice', text: 'second' },
      kind: 'transcript',
      speaker: 'alice',
      text: 'second'
    },
    {
      atMicros: T0 + 1 * SECOND,
      eventType: 'io.skyway.research.moqt.transcript.v1',
      participant: 'bob',
      data: { speaker: 'bob', text: 'hi' },
      kind: 'transcript',
      speaker: 'bob',
      text: 'hi'
    }
  ]
  const group = groupOf(new FakeMember(vod(0, 60)))

  // Act / Assert: before a position there are no shown events
  expect(new PlaybackGroup().shownEvents(events)).toEqual({ events: [], captions: new Map() })

  // Act: seek to one second
  group.seek(T0 + 1 * SECOND)
  const atOne = group.shownEvents(events)

  // Assert
  expect(atOne.events.map(({ atMicros, text, data }) => [atMicros - T0, text ?? data])).toEqual([
    [0, 'first'],
    [SECOND / 2, '👍'],
    [SECOND, 'hello'],
    [SECOND, 'second'],
    [SECOND, 'hi']
  ])
  expect([...atOne.captions.values()].map(({ speaker, text }) => [speaker, text])).toEqual([
    ['alice', 'second'],
    ['bob', 'hi']
  ])

  // Act / Assert: a caption lasts less than four seconds
  group.seek(T0 + 4 * SECOND)
  expect([...group.shownEvents(events).captions.keys()]).toEqual(['alice', 'bob'])
  group.seek(T0 + 5 * SECOND)
  expect(group.shownEvents(events).captions).toEqual(new Map())

  // Act / Assert: an explicit position can be shown before the group seeks there
  expect(group.shownEvents(events, T0 + 2 * SECOND).events).toHaveLength(5)
})

function chatAt(seconds: number): RecordedEvent {
  return {
    atMicros: T0 + seconds * SECOND,
    eventType: 'com.example.chat.v1',
    participant: 'carol',
    data: { text: 'hi' },
    kind: 'chat',
    speaker: 'carol',
    text: 'hi'
  }
}

test('added events widen the range, so a seek reaches an event before every player and the group ends past the last', () => {
  // Arrange: a participant without media chatted before the video started and after it ended
  const video = new FakeMember(vod(2, 3))
  const group = groupOf(video)

  // Act
  group.addEvents([chatAt(4)])
  group.addEvents([chatAt(1)])
  group.seek(T0)

  // Assert: the video holds until the position reaches it
  expect(group.state.range).toEqual({ startMicros: T0 + 1 * SECOND, endMicros: T0 + 4 * SECOND })
  expect(group.state.positionMicros).toBe(T0 + 1 * SECOND)
  expect(group.shownEvents([chatAt(1), chatAt(4)]).events.map(({ atMicros }) => atMicros)).toEqual([T0 + SECOND])
  expect(video.last).toEqual({ kind: 'hold', positionMicros: T0 + 1 * SECOND })

  // Act
  advanceSeconds(2.5)

  // Assert: past the video's end, short of the last event
  expect(group.state).toMatchObject({ ended: false, paused: false })

  // Act
  advanceSeconds(0.75)

  // Assert
  expect(group.state).toMatchObject({ ended: true, paused: true })
})

test('events alone make a group playable, and it refuses to go live', () => {
  // Arrange
  const group = new PlaybackGroup()

  // Act
  group.addEvents([chatAt(1), chatAt(2)])
  group.goLive()

  // Assert
  expect(group.state).toMatchObject({ mode: 'review', positionMicros: T0 + 1 * SECOND })

  // Act
  advanceSeconds(1.25)

  // Assert
  expect(group.state).toMatchObject({ ended: true, paused: true })
})

test('events added beside a live player leave the group live, and it still goes live from a rewind', () => {
  // Arrange
  const camera = new FakeMember(live(0, 60))
  const group = groupOf(camera)

  // Act
  group.addEvents([chatAt(1)])

  // Assert
  expect(group.state.mode).toBe('live')

  // Act
  group.seek(T0 + 1 * SECOND)
  group.seek(T0 + 60 * SECOND)

  // Assert
  expect(group.state.mode).toBe('live')
  expect(camera.last).toEqual({ kind: 'live' })
})

test('a group that ended before a newly added event is no longer ended', () => {
  // Arrange
  const group = groupOf(new FakeMember(vod(0, 1)))
  advanceSeconds(1.5)

  // Act
  group.addEvents([chatAt(3)])
  group.play()
  advanceSeconds(1)

  // Assert: it plays on from where it stopped
  expect(group.state).toMatchObject({ ended: false, paused: false })
  expect(group.state.positionMicros).toBeGreaterThan(T0 + 2 * SECOND)
})

test('a member whose range failed does not block the group from ending', () => {
  // Arrange: one VOD member has a range and another failed to receive its media timeline
  const healthy = new FakeMember(vod(0, 1))
  const failed = new FakeMember(undefined)
  failed.failed = true
  const group = groupOf(healthy, failed)

  // Act
  advanceSeconds(1.5)

  // Assert
  expect(group.state).toMatchObject({ ended: true, paused: true })
})

test('an older longer range of a member whose range failed does not clear the end', () => {
  // Arrange
  const failed = new FakeMember(vod(0, 60))
  failed.failed = true
  const group = groupOf(new FakeMember(vod(0, 1)), failed)

  // Act
  advanceSeconds(1.5)
  advanceSeconds(1)
  const ended = group.state
  group.play()

  // Assert: still ended a second later, so play starts over
  expect(ended).toMatchObject({ ended: true, paused: true })
  expect(group.state.positionMicros).toBe(T0)
})

test('a member whose range is still loading blocks the end until it fails', () => {
  // Arrange: one VOD member has a range and another's media timeline is still pending
  const healthy = new FakeMember(vod(0, 1))
  const loading = new FakeMember(undefined)
  const group = groupOf(healthy, loading)
  advanceSeconds(1.5)

  // Assert: still loading blocks the end
  expect(group.state).toMatchObject({ ended: false, paused: false })

  // Act
  loading.failed = true
  advanceSeconds(0.5)

  // Assert
  expect(group.state).toMatchObject({ ended: true, paused: true })
})

test('a longer VOD player added to an ended group is no longer ended and play goes on from the position', () => {
  // Arrange
  const short = new FakeMember(vod(0, 1))
  const group = groupOf(short)
  advanceSeconds(1.5)
  const endedAt = group.state.positionMicros!
  const longer = new FakeMember(vod(0, 60))

  // Act
  group.add(fakePlayer(longer))

  // Assert: the group stays paused where it ended
  expect(group.state).toMatchObject({ ended: false, paused: true, positionMicros: endedAt })
  expect(longer.last).toEqual({ kind: 'align', positionMicros: endedAt })

  // Act
  group.play()
  advanceSeconds(0.5)

  // Assert
  expect(group.state).toMatchObject({ ended: false, paused: false })
  expect(group.state.positionMicros).toBeCloseTo(endedAt + 0.5 * SECOND)
})

test('a live player added to an ended group is no longer ended', () => {
  // Arrange
  const group = groupOf(new FakeMember(vod(0, 1)))
  advanceSeconds(1.5)

  // Act
  group.add(fakePlayer(new FakeMember(live(0, 60))))

  // Assert
  expect(group.state.ended).toBe(false)
})

test('an ended group a loading player joins is restarted by one play when that range turns out to be over', () => {
  // Arrange
  const first = new FakeMember(vod(0, 1))
  const group = groupOf(first)
  advanceSeconds(1.5)
  const joining = new FakeMember(undefined)
  group.add(fakePlayer(joining))

  // Act
  joining.playable = vod(0, 0.5)
  advanceSeconds(0.5)
  group.play()
  advanceSeconds(0.5)

  // Assert: from the start, 500 ms less the clock's 150 ms lead
  expect(group.state).toMatchObject({ ended: false, paused: false })
  expect(group.state.positionMicros).toBeCloseTo(T0 + 0.35 * SECOND)
})

test('an ended group is no longer ended once a joining player’s range turns out to reach further', () => {
  // Arrange
  let stateChanges = 0
  const group = new PlaybackGroup({ onStateChange: () => (stateChanges += 1) })
  group.add(fakePlayer(new FakeMember(vod(0, 1))))
  advanceSeconds(1.5)
  const joining = new FakeMember(undefined)
  group.add(fakePlayer(joining))
  const whileLoading = group.state
  const changesBefore = stateChanges

  // Act
  joining.playable = vod(0, 60)
  advanceSeconds(0.5)

  // Assert: the group stays paused where it ended, and reports the change
  expect(whileLoading).toMatchObject({ ended: true, paused: true })
  expect(group.state).toMatchObject({ ended: false, paused: true })
  expect(stateChanges).toBeGreaterThan(changesBefore)
})

test('a player already past its end added to an ended group leaves it ended', () => {
  // Arrange
  const group = groupOf(new FakeMember(vod(0, 1)))
  advanceSeconds(1.5)

  // Act
  group.add(fakePlayer(new FakeMember(vod(0, 0.5))))

  // Assert
  expect(group.state).toMatchObject({ ended: true, paused: true })
})

test('playing an ended group emptied of its players resumes, and a later player ends it past its range', () => {
  // Arrange
  let stateChanges = 0
  const member = new FakeMember(vod(0, 1))
  const player = fakePlayer(member)
  const group = new PlaybackGroup({
    onStateChange: () => {
      stateChanges += 1
    }
  })
  group.add(player)
  advanceSeconds(1.5)
  group.remove(player)
  const beforePlay = stateChanges

  // Act
  group.play()

  // Assert
  expect(group.state).toMatchObject({ ended: false, paused: false })
  expect(stateChanges).toBe(beforePlay + 1)

  // Act
  const longer = new FakeMember(vod(0, 3))
  group.add(fakePlayer(longer))
  advanceSeconds(2)

  // Assert
  expect(group.state).toMatchObject({ ended: true, paused: true })
  expect(longer.paused).toBe(true)
})

test('a group whose members all failed to load a range never ends', () => {
  // Arrange: a VOD member starts the group in review, then its media timeline fails
  const member = new FakeMember(vod(0, 1))
  const group = groupOf(member)
  member.playable = undefined
  member.failed = true

  // Act
  advanceSeconds(1.5)

  // Assert
  expect(group.state).toMatchObject({ ended: false, paused: false })
})

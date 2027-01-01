// PlaybackGroup with two players that join, leave, and learn their range while it plays.
// `choose` picks the players once, so one run covers every scenario. One action is one
// synchronous call; `tick` lets 1 s pass and then runs the group's poll.
import {
  type GroupLink,
  type GroupMember,
  type PlayableRange,
  registerGroupMember
} from '../../../../sdk/js/src/media/player/groupMember'
import { PlaybackGroup } from '../../../../sdk/js/src/media/player/playbackGroup'

type Name = 'a' | 'b'
type Scenario = 'vod' | 'live' | 'mixed'

const TICK_MS = 1000
const LAST_MS = 3000
const second = 1_000_000

const RANGES: Record<Scenario, Record<Name, PlayableRange>> = {
  vod: {
    a: { startMicros: 0, endMicros: 1 * second, live: false },
    b: { startMicros: 1 * second, endMicros: 2 * second, live: false }
  },
  live: {
    a: { startMicros: 0, endMicros: 2 * second, live: true },
    b: { startMicros: 1 * second, endMicros: 3 * second, live: true }
  },
  mixed: {
    a: { startMicros: 0, endMicros: 2 * second, live: true },
    b: { startMicros: 0, endMicros: 1 * second, live: false }
  }
}

let now = 0
let timer: (() => void) | undefined
performance.now = () => now
globalThis.setTimeout = ((run: () => void) => {
  timer = run
  return 1
}) as unknown as typeof setTimeout

class Member implements GroupMember {
  readonly audioContext = undefined
  link: GroupLink | undefined
  playable: PlayableRange | undefined
  place: 'live' | 'align' | 'hold' | undefined
  paused = false

  range() {
    return this.playable
  }
  rangeFailed() {
    return false
  }
  livePositionMicros() {
    return this.place === 'live' && this.playable?.live ? this.playable.endMicros : undefined
  }
  join(link: GroupLink) {
    this.link = link
  }
  leave() {
    this.link = undefined
    this.place = undefined
  }
  goLive() {
    this.place = 'live'
  }
  skipBackFromLiveMicros(captureMicros: number) {
    return captureMicros
  }
  align() {
    this.place = 'align'
  }
  hold() {
    this.place = 'hold'
  }
  setPaused(paused: boolean) {
    this.paused = paused
  }
}

// tla-ts starts a `let` without a value at every value of its type.
let scenario: Scenario | undefined = undefined
let members = { a: new Member(), b: new Member() }
const players = { a: {}, b: {} }
registerGroupMember(players.a, members.a)
registerGroupMember(players.b, members.b)
let group = new PlaybackGroup()
// True right after the poll, when every player must be placed by the current position.
let settled = false
// True from the arrival of a range until the poll that reads it.
let rangeUnpolled = false

const joined = () => [members.a, members.b].filter((member) => member.link !== undefined)

export const choose = (next: Scenario) => {
  if (scenario) return
  scenario = next
  members.a.playable = RANGES[next].a
  if (next === 'live') members.b.playable = RANGES[next].b
}

export const tick = () => {
  if (!scenario || now >= LAST_MS) return
  now += TICK_MS
  const poll = timer
  timer = undefined
  poll?.()
  settled = true
  rangeUnpolled = false
}

export const add = (name: Name) => {
  if (!scenario) return
  settled = false
  group.add(players[name])
}

export const remove = (name: Name) => {
  if (!scenario) return
  settled = false
  group.remove(players[name])
}

export const seek = (toSeconds: 0 | 1 | 9) => {
  if (!scenario) return
  settled = false
  group.seek(toSeconds * second)
}

export const play = () => {
  if (!scenario) return
  settled = false
  group.play()
}

export const pause = () => {
  if (!scenario) return
  settled = false
  group.pause()
}

export const goLive = () => {
  if (!scenario) return
  settled = false
  group.goLive()
}

// LivePlayer.subscribeMediaTimeline: a loaded VOD seeks to its start unless a review is on.
export const loadTimeline = () => {
  if (!scenario || members.b.playable) return
  settled = false
  rangeUnpolled = true
  members.b.playable = RANGES[scenario].b
  if (members.b.place !== 'align' && members.b.place !== 'hold') members.b.link?.seek(0)
}

export const playersShareThePause = () => joined().every((member) => member.paused === group.state.paused)

export const endedIsPaused = () => !group.state.ended || group.state.paused

// A range still loading does not clear the end; one that arrived does at the next poll.
export const endedMeansPastEveryKnownRange = () => {
  const { ended, positionMicros } = group.state
  return (
    !ended ||
    rangeUnpolled ||
    joined().every(({ playable }) => !playable || (!playable.live && positionMicros! >= playable.endMicros))
  )
}

export const reviewKeepsPolling = () =>
  group.state.mode === 'live' || joined().length === 0 || timer !== undefined

export const liveGroupPlaysLive = () =>
  group.state.mode === 'review' || joined().every((member) => member.place === 'live')

export const liveGroupHasNoLoadedVod = () =>
  group.state.mode === 'review' || joined().every((member) => member.playable?.live !== false)

export const placedByRange = () => {
  const { mode, positionMicros } = group.state
  if (!settled || mode === 'live' || positionMicros === undefined) return true
  return joined().every(({ playable, place }) => {
    const inside =
      playable !== undefined &&
      positionMicros >= playable.startMicros &&
      (playable.live || positionMicros <= playable.endMicros)
    return place === (inside ? 'align' : 'hold')
  })
}

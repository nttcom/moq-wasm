// ReviewClock shared by two ReviewPlayouts: hold, release, pause, and anchor in every order.
// One action is one synchronous call; `tick` lets 150 ms pass, the clock's lead.
import { type ClockFollower, ReviewClock } from '../../../../sdk/js/src/media/player/reviewClock'

type Name = 'a' | 'b'

const TICK_MS = 150
const LAST_MS = 750

let now = 0
// How long the content could play since the last anchor.
let playedMs = 0
let started = { a: false, b: false }
// Whether the holders let the clock start since the last anchor.
let clockStarted = false
performance.now = () => now

const idleFollower = (): ClockFollower => ({
  followPause() {},
  followStart() {
    clockStarted = true
  }
})
const followers = { a: idleFollower(), b: idleFollower() }
let clock = new ReviewClock()

const anchored = () => clock.positionMicros() !== undefined

export const tick = () => {
  if (now >= LAST_MS) return
  now += TICK_MS
  if (anchored() && !clock.paused && !clock.held) playedMs += TICK_MS
}

export const anchor = () => {
  if (anchored() && now === 0) return
  playedMs = 0
  clockStarted = false
  clock.anchor(0, clock.paused)
}

// ReviewPlayout.start
export const start = (name: Name) => {
  if (!anchored() || started[name]) return
  started[name] = true
  clock.unfollow(followers[name])
  clock.follow(followers[name])
  if (!clock.paused) clock.hold(followers[name])
}

// ReviewPlayout.releaseClock, on the first shown frame
export const showFrame = (name: Name) => {
  if (started[name]) clock.release(followers[name])
}

export const stop = (name: Name) => {
  if (!started[name]) return
  started[name] = false
  clock.unfollow(followers[name])
}

export const pause = () => {
  if (anchored()) clock.setPaused(true)
}

export const resume = () => {
  if (anchored()) clock.setPaused(false)
}

export const heldPositionIsTheAnchor = () => !clock.held || clock.positionMicros() === 0

export const positionNeverPassesWhatPlayed = () =>
  clock.held || !anchored() || clock.positionMicros()! <= playedMs * 1000

export const startedClockIsNeverHeld = () => !clockStarted || !clock.held

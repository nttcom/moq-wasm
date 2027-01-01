import { expect, test } from '@playwright/test'
import { type ClockFollower, ReviewClock } from './reviewClock'
import { type FakeAudioContext, FakeMediaEnvironment } from './testing/fakeMediaEnvironment'

const CAPTURE_MICROS = 1_759_924_100_000_000
const PAUSE_MS = 3_000

let environment: FakeMediaEnvironment

function idleFollower(): ClockFollower {
  return { followPause: () => {}, followStart: () => {} }
}

test.beforeEach(() => {
  environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
})

test.afterEach(() => {
  environment.uninstall()
})

test('resuming a paused clock moves the times it gives, and the frames its followers hold, by the pause', () => {
  const clock = new ReviewClock()
  const resumedAfterMs: number[] = []
  clock.follow({
    followPause: (paused, pausedForMs) => {
      if (!paused) {
        resumedAfterMs.push(pausedForMs)
      }
    },
    followStart: () => {}
  })
  clock.anchor(CAPTURE_MICROS, false)
  const dueMs = clock.dueAt(CAPTURE_MICROS)
  clock.setPaused(true)

  environment.advanceTo(environment.nowMs + PAUSE_MS)
  clock.setPaused(false)

  expect(resumedAfterMs).toEqual([PAUSE_MS])
  expect(clock.dueAt(CAPTURE_MICROS)).toBe(dueMs + PAUSE_MS)
})

test('the position starts at the anchor before the first frame is due, and stands still while paused', () => {
  const clock = new ReviewClock()
  clock.anchor(CAPTURE_MICROS, false)
  const atAnchor = clock.positionMicros()
  environment.advanceTo(environment.nowMs + 1_150)
  clock.setPaused(true)

  environment.advanceTo(environment.nowMs + PAUSE_MS)

  // Assert: the first frame was due 150 ms after the anchor
  expect(atAnchor).toBe(CAPTURE_MICROS)
  expect(clock.positionMicros()).toBe(CAPTURE_MICROS + 1_000_000)
})

test('only the first follower to report drift since the anchor moves the clock, until it stops following', () => {
  const first = idleFollower()
  const second = idleFollower()
  const clock = new ReviewClock()
  clock.follow(first)
  clock.follow(second)
  clock.anchor(CAPTURE_MICROS, false)
  const dueMs = clock.dueAt(CAPTURE_MICROS)

  clock.drift(first, 10)
  clock.drift(second, 100)
  clock.unfollow(first)
  clock.drift(second, 1)

  expect(clock.dueAt(CAPTURE_MICROS)).toBe(dueMs + 11)
})

test('while no follower has reported drift, late audio of several followers moves the clock only until the anchor falls due', () => {
  const first = idleFollower()
  const second = idleFollower()
  const clock = new ReviewClock()
  clock.follow(first)
  clock.follow(second)
  clock.anchor(CAPTURE_MICROS, false)
  const movedBeforeDue = clock.movedBy(second)

  environment.advanceTo(clock.dueAt(CAPTURE_MICROS))
  const movedOnceDue = clock.movedBy(second)
  clock.unfollow(first)

  expect(movedBeforeDue).toBe(true)
  expect(movedOnceDue).toBe(false)
  expect(clock.movedBy(second)).toBe(true)
})

test('a clock given the page context plays through it at any rate and leaves it running while paused', () => {
  const pageContext = new AudioContext({ sampleRate: 48_000 }) as FakeAudioContext
  const clock = new ReviewClock()
  clock.usePageContext(pageContext)
  clock.anchor(CAPTURE_MICROS, false)

  const context = clock.audioContext(44_100)
  clock.setPaused(true)
  clock.setPaused(false)
  clock.close()

  expect(context).toBe(pageContext)
  expect(pageContext.lifecycleCalls).toEqual([])
})

test('a held clock stays at its anchor until the last holder releases it, then falls due the lead after', () => {
  const startedBy: number[] = []
  const first = { ...idleFollower(), followStart: (shiftedMs: number) => startedBy.push(shiftedMs) }
  const second = idleFollower()
  const clock = new ReviewClock()
  clock.follow(first)
  clock.follow(second)
  clock.anchor(CAPTURE_MICROS, false)
  const held = [clock.hold(first), clock.hold(second)]

  environment.advanceTo(environment.nowMs + 1_000)
  clock.release(first)
  const dueWhileSecondHolds = clock.dueAt(CAPTURE_MICROS)
  environment.advanceTo(environment.nowMs + 500)
  clock.release(second)

  // Assert: the anchor was due 150 ms after it was set, 1.5 s before the last release
  expect(held).toEqual([true, true])
  expect(dueWhileSecondHolds).toBeLessThan(environment.nowMs)
  expect(clock.dueAt(CAPTURE_MICROS)).toBe(environment.nowMs + 150)
  expect(startedBy).toEqual([1_500])
  expect(clock.held).toBe(false)
})

test('a clock that is running or paused cannot be held', () => {
  const follower = idleFollower()
  const running = new ReviewClock()
  running.anchor(CAPTURE_MICROS, false)
  environment.advanceTo(environment.nowMs + 150)
  const paused = new ReviewClock()
  paused.anchor(CAPTURE_MICROS, true)

  expect([running.hold(follower), paused.hold(follower)]).toEqual([false, false])
})

test('a held clock reports its anchor as the position however long it is held', () => {
  const follower = idleFollower()
  const clock = new ReviewClock()
  clock.anchor(CAPTURE_MICROS, false)
  clock.hold(follower)

  environment.advanceTo(environment.nowMs + 3_000)

  expect(clock.held).toBe(true)
  expect(clock.positionMicros()).toBe(CAPTURE_MICROS)
})

test('a clock paused while held and released during the pause resumes from its anchor', () => {
  const follower = idleFollower()
  const clock = new ReviewClock()
  clock.anchor(CAPTURE_MICROS, false)
  clock.hold(follower)
  environment.advanceTo(environment.nowMs + 1_000)
  clock.setPaused(true)
  environment.advanceTo(environment.nowMs + 2_000)

  // Act: the pause lifts right after the release
  clock.release(follower)
  clock.setPaused(false)

  expect(clock.positionMicros()).toBe(CAPTURE_MICROS)
  expect(clock.dueAt(CAPTURE_MICROS)).toBe(environment.nowMs + 150)
})

test('a holder that stops following releases the clock', () => {
  const follower = idleFollower()
  const clock = new ReviewClock()
  clock.follow(follower)
  clock.anchor(CAPTURE_MICROS, false)
  clock.hold(follower)
  environment.advanceTo(environment.nowMs + 1_000)

  clock.unfollow(follower)

  expect(clock.dueAt(CAPTURE_MICROS)).toBe(environment.nowMs + 150)
})

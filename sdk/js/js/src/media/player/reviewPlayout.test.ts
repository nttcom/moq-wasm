import { expect, test } from '@playwright/test'
import { ReviewClock } from './reviewClock'
import { ReviewPlayout } from './reviewPlayout'
import { FakeMediaEnvironment, fakeVideoFrame } from './testing/fakeMediaEnvironment'

const CAPTURE_MICROS = 1_759_924_100_000_000
const FRAME_MICROS = 33_000

let environment: FakeMediaEnvironment

test.beforeEach(() => {
  environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
})

test.afterEach(() => {
  environment.uninstall()
})

function recordingPlayout(clock: ReviewClock): { playout: ReviewPlayout; shown: number[] } {
  const shown: number[] = []
  const playout = new ReviewPlayout(
    (frame) => shown.push(frame.timestamp),
    () => {},
    clock
  )
  return { playout, shown }
}

test('on a shared clock, a review shows the frame at the position at once and plays on once every review has released the clock', () => {
  // Arrange: both reviews start on the clock just anchored at the position
  const clock = new ReviewClock()
  clock.anchor(CAPTURE_MICROS, false)
  const first = recordingPlayout(clock)
  const second = recordingPlayout(clock)
  first.playout.start(clock, CAPTURE_MICROS)
  second.playout.start(clock, CAPTURE_MICROS)

  // Act: the first review decodes up to the position and past it; the second takes 1 s longer
  first.playout.presentVideo(fakeVideoFrame(CAPTURE_MICROS - FRAME_MICROS))
  first.playout.presentVideo(fakeVideoFrame(CAPTURE_MICROS))
  first.playout.presentVideo(fakeVideoFrame(CAPTURE_MICROS + FRAME_MICROS))
  environment.advanceTo(environment.nowMs + 1_000)
  const shownWhileHeld = [...first.shown]
  second.playout.presentVideo(fakeVideoFrame(CAPTURE_MICROS))
  const releasedAtMs = environment.nowMs
  environment.advanceTo(releasedAtMs + 150 + 33)

  // Assert: the frame before the position is never shown, and the next frame is due a frame after the lead
  expect(shownWhileHeld).toEqual([CAPTURE_MICROS])
  expect(first.shown).toEqual([CAPTURE_MICROS, CAPTURE_MICROS + FRAME_MICROS])
  expect(clock.dueAt(CAPTURE_MICROS)).toBe(releasedAtMs + 150)
})

test('a review joining a running clock does not hold it', () => {
  // Arrange
  const clock = new ReviewClock()
  clock.anchor(CAPTURE_MICROS, false)
  environment.advanceTo(environment.nowMs + 1_000)
  const dueMs = clock.dueAt(CAPTURE_MICROS)
  const { playout, shown } = recordingPlayout(clock)

  // Act
  playout.start(clock, CAPTURE_MICROS + 1_000_000)
  playout.presentVideo(fakeVideoFrame(CAPTURE_MICROS + 1_000_000))
  environment.advanceTo(dueMs + 1_000)

  // Assert: the frame is shown when the running clock says it is due
  expect(clock.held).toBe(false)
  expect(clock.dueAt(CAPTURE_MICROS)).toBe(dueMs)
  expect(shown).toEqual([CAPTURE_MICROS + 1_000_000])
})

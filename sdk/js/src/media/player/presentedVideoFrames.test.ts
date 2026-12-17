import { expect, test } from '@playwright/test'
import { PresentedVideoFrames } from './presentedVideoFrames'

function presentFrames(frames: PresentedVideoFrames, toMs: number): void {
  for (let index = 0; index * 1_000 <= toMs * 30; index += 1) {
    frames.present((index * 1_000) / 30)
  }
}

test('frames presented in the last second are reported per second', () => {
  // Arrange: a 30 fps picture runs for two seconds
  const frames = new PresentedVideoFrames()
  presentFrames(frames, 2_000)

  // Act
  const fps = frames.framesPerSecond(2_000)

  // Assert
  expect(fps).toBe(30)
})

test('no presented frame reports undefined until one is shown since reset', () => {
  // Arrange
  const frames = new PresentedVideoFrames()

  // Act / Assert
  expect(frames.framesPerSecond(0)).toBeUndefined()
  frames.present(0)
  expect(frames.framesPerSecond(0)).toBe(1)
  frames.reset()
  expect(frames.framesPerSecond(0)).toBeUndefined()
})

test('a picture whose frames stop reports 0 once the window leaves them behind', () => {
  // Arrange: 30 fps for one second, then frames stop
  const frames = new PresentedVideoFrames()
  presentFrames(frames, 1_000)

  // Act / Assert
  expect(frames.framesPerSecond(1_500)).toBe(15)
  expect(frames.framesPerSecond(2_000)).toBe(0)
})

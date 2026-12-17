import { expect, test } from '@playwright/test'
import { stallTimeoutMs } from './stallWatch'

test('a track at 4 fps or more, or without a catalog frame rate, stalls after 500 ms', () => {
  // Act / Assert
  expect(stallTimeoutMs({ framerate: 30 })).toBe(500)
  expect(stallTimeoutMs({ framerate: 4 })).toBe(500)
  expect(stallTimeoutMs({})).toBe(500)
  expect(stallTimeoutMs(undefined)).toBe(500)
})

test('a 2 fps track stalls only after two frame intervals', () => {
  // Act / Assert
  expect(stallTimeoutMs({ framerate: 2 })).toBe(1_000)
})

test('a track whose still picture is repeated stalls only after three repeats are missed', () => {
  // Act / Assert
  expect(stallTimeoutMs({ framerate: 30, stillFrameRepeat: 1_000 })).toBe(3_000)
  expect(stallTimeoutMs({ framerate: 0.25, stillFrameRepeat: 1_000 })).toBe(8_000)
})

import { expect, test } from '@playwright/test'
import { fallbackBounds, fitEncodeSize, fitWithinBounds } from './encodeSize'

test('a 16:10 screen keeps its aspect ratio within a 16:9 request', () => {
  const requested = { width: 1920, height: 1080 }
  const screen = { width: 3024, height: 1890 }

  const size = fitEncodeSize(requested, screen)

  expect(size).toEqual({ width: 1728, height: 1080 })
})

test('a frame that already matches the request is encoded at the request', () => {
  expect(fitEncodeSize({ width: 1280, height: 720 }, { width: 1280, height: 720 })).toEqual({
    width: 1280,
    height: 720
  })
})

test('a frame smaller than the request is encoded at its own size', () => {
  expect(fitEncodeSize({ width: 1920, height: 1080 }, { width: 1280, height: 720 })).toEqual({
    width: 1280,
    height: 720
  })
})

test('an odd scaled size is rounded down to even', () => {
  // Arrange: a 1000x999 window scaled by 0.5 is 500x499.5
  const requested = { width: 500, height: 1000 }
  const window = { width: 1000, height: 999 }

  const size = fitEncodeSize(requested, window)

  expect(size).toEqual({ width: 500, height: 498 })
})

test('a frame is encoded at its own size when no size is requested', () => {
  expect(fitEncodeSize({}, { width: 2560, height: 1440 })).toEqual({ width: 2560, height: 1440 })
})

test('a requested height alone bounds the size', () => {
  expect(fitEncodeSize({ height: 720 }, { width: 2560, height: 1440 })).toEqual({ width: 1280, height: 720 })
})

test('a scale divides the frame size, whatever its aspect ratio', () => {
  expect(fitEncodeSize({ scaleResolutionDownBy: 4 }, { width: 1280, height: 720 })).toEqual({ width: 320, height: 180 })
  expect(fitEncodeSize({ scaleResolutionDownBy: 4 }, { width: 3024, height: 1890 })).toEqual({
    width: 756,
    height: 472
  })
})

test('a scale below 1 does not scale the frame up', () => {
  expect(fitEncodeSize({ scaleResolutionDownBy: 0.5 }, { width: 640, height: 360 })).toEqual({
    width: 640,
    height: 360
  })
})

test('a 5K screen fits 4K bounds at its own aspect ratio', () => {
  expect(fitWithinBounds({ width: 5120, height: 2880 }, { width: 3840, height: 2160 })).toEqual({
    width: 3840,
    height: 2160
  })
})

test('a portrait frame fits the bounds turned on their side', () => {
  expect(fitWithinBounds({ width: 2880, height: 5120 }, { width: 3840, height: 2160 })).toEqual({
    width: 2160,
    height: 3840
  })
})

test('a 5K screen is tried at its own size, then 4K, then full HD', () => {
  const attempts = fallbackBounds({ width: 5120, height: 2880 })

  expect(attempts).toEqual([undefined, { width: 3840, height: 2160 }, { width: 1920, height: 1080 }])
})

test('bounds that do not make the size smaller are not tried', () => {
  const attempts = fallbackBounds({ width: 2560, height: 1440 })

  // Assert: 2560x1440 already fits 3840x2160
  expect(attempts).toEqual([undefined, { width: 1920, height: 1080 }])
})

test('a full HD frame has no smaller bounds to fall back to', () => {
  expect(fallbackBounds({ width: 1920, height: 1080 })).toEqual([undefined])
})

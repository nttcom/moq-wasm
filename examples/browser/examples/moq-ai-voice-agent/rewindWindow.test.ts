import { expect, test } from '@playwright/test'
import {
  TURN_PREROLL_SECONDS,
  behindLiveSeconds,
  formatBehind,
  isTurnReplayable,
  projectCaptureSeconds,
  replayWindow,
  scrubAction,
  scrubAxis,
  turnSeekSeconds
} from './rewindWindow'

const windowAt = (startSeconds: number, endSeconds: number, seekable = true) => ({
  startSeconds,
  endSeconds,
  seekable
})

test('the replay window takes the player seek axis values', () => {
  // Arrange
  const seek = { replayableStartSeconds: 1_700_000_000.25, liveEdgeSeconds: 1_700_000_045.5, seekable: true }

  // Act
  const window = replayWindow(seek)

  // Assert
  expect(window).toEqual({ startSeconds: 1_700_000_000.25, endSeconds: 1_700_000_045.5, seekable: true })
})

test('an answer inside the replayable window is replayable at both ends', () => {
  // Arrange
  const window = windowAt(1_700_000_000, 1_700_000_060)

  // Act / Assert
  expect(isTurnReplayable(1_700_000_000_000, window)).toBe(true)
  expect(isTurnReplayable(1_700_000_030_000, window)).toBe(true)
  expect(isTurnReplayable(1_700_000_060_000, window)).toBe(true)
})

test('an answer whose retention aged out is not replayable', () => {
  // Arrange: the live edge slid past the answer, leaving it before the oldest buffered group
  const window = windowAt(1_700_000_020, 1_700_000_080)

  // Act / Assert
  expect(isTurnReplayable(1_700_000_019_999, window)).toBe(false)
  expect(isTurnReplayable(1_700_000_010_000, window)).toBe(false)
})

test('an answer after the live edge, or outside an unseekable window, is not replayable', () => {
  // Arrange / Act / Assert
  const window = windowAt(1_700_000_000, 1_700_000_060)
  expect(isTurnReplayable(1_700_000_060_200, window)).toBe(true)
  expect(isTurnReplayable(1_700_000_060_261, window)).toBe(false)
  expect(isTurnReplayable(1_700_000_030_000, windowAt(1_700_000_000, 1_700_000_060, false))).toBe(false)
  expect(isTurnReplayable(1_700_000_030_000, windowAt(1_700_000_060, 1_700_000_060))).toBe(false)
  expect(isTurnReplayable(1_700_000_030_000, undefined)).toBe(false)
})

test("an answer of the previous bot is outside the reconnected bot's replayable window", () => {
  // Arrange: the previous bot answered at t=100 s; the new bot's first buffered group is at t=130 s
  const oldTurn = 1_700_000_100_000
  const reconnected = windowAt(1_700_000_130, 1_700_000_190)

  // Act / Assert
  expect(isTurnReplayable(oldTurn, reconnected)).toBe(false)
})

test('the scrubbing axis is absolute capture seconds of the replayable window', () => {
  // Arrange
  const window = windowAt(1_700_000_000.5, 1_700_000_060.9)

  // Act
  const axis = scrubAxis(window)

  // Assert
  expect(axis).toEqual({ min: 1_700_000_000.5, max: 1_700_000_060.9, disabled: false })
  expect(scrubAxis(undefined)).toEqual({ min: 0, max: 0, disabled: true })
  expect(scrubAxis(windowAt(1_700_000_000, 1_700_000_060, false)).disabled).toBe(true)
  expect(scrubAxis(windowAt(1_700_000_060, 1_700_000_060)).disabled).toBe(true)
})

test('a scrubber value at or past the right end goes live', () => {
  // Arrange: a fractional right end that a 0.1 s step from the left end never lands on
  const window = windowAt(1_700_000_000.5, 1_700_000_060.7)

  // Act / Assert
  expect(scrubAction(1_700_000_060.7, window)).toEqual({ kind: 'live' })
  expect(scrubAction(1_700_000_061, window)).toEqual({ kind: 'live' })
})

test('a scrubber value inside the window seeks to that absolute capture time', () => {
  // Arrange
  const window = windowAt(1_700_000_000.5, 1_700_000_060.7)

  // Act / Assert
  expect(scrubAction(1_700_000_012.3, window)).toEqual({ kind: 'seek', captureSeconds: 1_700_000_012.3 })
  expect(scrubAction(1_700_000_000.1, window)).toEqual({ kind: 'seek', captureSeconds: 1_700_000_000.5 })
  expect(scrubAction(Number.NaN, window)).toEqual({ kind: 'seek', captureSeconds: 1_700_000_000.5 })
})

test('seeking to an answer starts a short pre-roll before its first record', () => {
  // Arrange
  const window = windowAt(1_700_000_000, 1_700_000_060)

  // Act / Assert: the opening syllable captured before the turn stamp stays audible
  expect(turnSeekSeconds(1_700_000_030_000, window)).toBeCloseTo(1_700_000_029.75, 5)
  expect(turnSeekSeconds(1_700_000_030_000, window)).toBeCloseTo(1_700_000_030 - TURN_PREROLL_SECONDS, 5)
})

test('the pre-roll clamps to the start of the replayable window', () => {
  // Arrange
  const window = windowAt(1_700_000_000.1, 1_700_000_060)

  // Act / Assert
  expect(turnSeekSeconds(1_700_000_000_200, window)).toBe(1_700_000_000.1)
})

test('the behind-live offset follows the current live edge', () => {
  // Arrange
  const window = windowAt(1_700_000_000, 1_700_000_060)

  // Act / Assert
  expect(behindLiveSeconds(1_700_000_047.7, window)).toBeCloseTo(12.3, 6)
  expect(behindLiveSeconds(1_700_000_060, window)).toBe(0)
  expect(behindLiveSeconds(1_700_000_065, window)).toBe(0)
})

test('formatBehind words the offset with a true minus sign and keeps live at zero', () => {
  // Arrange / Act / Assert
  expect(formatBehind(12.34)).toBe('−12.3 s')
  expect(formatBehind(0)).toBe('0.0 s')
  expect(formatBehind(0.04)).toBe('0.0 s')
  expect(formatBehind(-1)).toBe('0.0 s')
})

test('capture time projects from the window start to the live edge and clamps outside it', () => {
  // Arrange
  const window = windowAt(1_700_000_000, 1_700_000_060)

  // Act / Assert
  expect(projectCaptureSeconds(1_700_000_000, window)).toBe(0)
  expect(projectCaptureSeconds(1_700_000_015, window)).toBeCloseTo(0.25, 6)
  expect(projectCaptureSeconds(1_700_000_060, window)).toBe(1)
  expect(projectCaptureSeconds(1_699_999_990, window)).toBe(0)
  expect(projectCaptureSeconds(1_700_000_075, window)).toBe(1)
  expect(projectCaptureSeconds(1_700_000_030, windowAt(1_700_000_030, 1_700_000_030))).toBe(1)
})

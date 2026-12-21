import { expect, test } from '@playwright/test'
import {
  TURN_PREROLL_SECONDS,
  behindLiveSeconds,
  formatBehind,
  isTurnReplayable,
  projectCaptureSeconds,
  replayWindow,
  rulerTicks,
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

test('the ruler hides without a positive span and labels offsets from the projected live edge', () => {
  // Arrange
  const window = windowAt(90, 120)

  // Act / Assert: no span hides the ruler
  expect(rulerTicks(undefined, 400)).toEqual([])
  expect(rulerTicks(windowAt(100, 100), 400)).toEqual([])
  expect(rulerTicks(windowAt(100, 90), 400)).toEqual([])

  // Act / Assert: wide plots use six intervals, medium plots two, and narrow plots one
  expect(rulerTicks(window, 400)).toEqual([
    { fraction: 0, label: '−30 s' },
    { fraction: 1 / 6, label: '−25 s' },
    { fraction: 2 / 6, label: '−20 s' },
    { fraction: 3 / 6, label: '−15 s' },
    { fraction: 4 / 6, label: '−10 s' },
    { fraction: 5 / 6, label: '−5 s' },
    { fraction: 1, label: '0 s' }
  ])
  expect(rulerTicks(window, 160).map(({ label }) => label)).toEqual(['−30 s', '−15 s', '0 s'])
  expect(rulerTicks(window, 159).map(({ label }) => label)).toEqual(['−30 s', '0 s'])
})

test('the ruler rounds to tenths, drops trailing .0, and keeps only 0 s when cramped or sub-0.1 s', () => {
  // Arrange / Act / Assert: tenths drop .0
  expect(rulerTicks(windowAt(90, 102.5), 600).map(({ label }) => label)).toEqual([
    '−12.5 s',
    '−10.4 s',
    '−8.3 s',
    '−6.3 s',
    '−4.2 s',
    '−2.1 s',
    '0 s'
  ])

  // Act / Assert: a sub-0.1 s span and a cramped plot show only 0 s
  expect(rulerTicks(windowAt(90, 90.09), 400)).toEqual([{ fraction: 1, label: '0 s' }])
  expect(rulerTicks(windowAt(90, 120), 40)).toEqual([{ fraction: 1, label: '0 s' }])
})

test('the ruler removes interior labels whose rounded values repeat or whose text overlaps', () => {
  // Arrange / Act: a 0.14 s span rounds every interior label onto the endpoint values
  const repeated = rulerTicks(windowAt(90, 90.14), 400)

  // Assert
  expect(repeated).toHaveLength(7)
  expect(repeated.filter(({ label }) => label !== '').map(({ label }) => label)).toEqual(['−0.1 s', '0 s'])

  // Arrange / Act: a long label leaves too little room for the interior label
  const overlapping = rulerTicks(windowAt(0, 1234.5), 160)

  // Assert
  expect(overlapping.map(({ label }) => label)).toEqual(['−1234.5 s', '', '0 s'])
})

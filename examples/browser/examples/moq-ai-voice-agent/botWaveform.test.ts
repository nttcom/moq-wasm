import { expect, test } from '@playwright/test'
import { locLevelToDbfs, meterPercent } from './acousticLevels'
import {
  AudioLevelHistory,
  BotAudioLevels,
  MAX_AUDIO_BINS,
  waveformBarHeight,
  waveformColumnCount,
  waveformColumns
} from './botWaveform'

const windowAt = (startSeconds: number, endSeconds: number, seekable = true) => ({
  startSeconds,
  endSeconds,
  seekable
})

test('missing columns stay blank while a measured quiet bin keeps a two-pixel tick', () => {
  // Arrange
  const levels = new BotAudioLevels()
  const window = windowAt(90, 100)

  // Act: one level is loud, the next is digital silence, and the other columns are unobserved
  levels.observe({ level: 20, voiceActivity: true }, 94.05, window)
  levels.observe({ level: 127, voiceActivity: false }, 99.95, window)
  const columns = waveformColumns(levels.entries(), window, 10)

  // Assert
  expect(columns[4]).toBeCloseTo(meterPercent(locLevelToDbfs(20)), 6)
  expect(columns[9]).toBe(0)
  expect(columns[0]).toBeUndefined()
  expect(columns[5]).toBeUndefined()
  expect(waveformBarHeight(columns[9]!)).toBe(2)
  expect(waveformBarHeight(columns[4]!)).toBeGreaterThan(2)
})

test('an absolute 100 ms bin keeps its loudest level and ignores an uninitialized edge', () => {
  // Arrange
  const levels = new BotAudioLevels()
  const window = windowAt(90, 100)
  const loud = meterPercent(locLevelToDbfs(10))
  const soft = meterPercent(locLevelToDbfs(20))

  // Act / Assert: an edge of zero is ignored
  expect(levels.observe({ level: 10, voiceActivity: true }, 0, window)).toBe(false)
  expect(levels.size).toBe(0)

  // Act / Assert: both orders keep the louder value of the same bin
  levels.observe({ level: 20, voiceActivity: true }, 94.05, window)
  levels.observe({ level: 10, voiceActivity: true }, 94.09, window)
  expect(levels.entries()).toEqual([{ index: 940, percent: loud }])
  levels.clear()
  levels.observe({ level: 10, voiceActivity: true }, 94.01, window)
  levels.observe({ level: 20, voiceActivity: true }, 94.08, window)
  expect(levels.entries()).toEqual([{ index: 940, percent: loud }])
  expect(loud).toBeGreaterThan(soft)
})

test('bins are retained only while they overlap the SDK window and capped at the latest 600', () => {
  // Arrange
  const levels = new BotAudioLevels()
  const window = windowAt(95, 100)
  levels.observe({ level: 20, voiceActivity: true }, 85.05, window)
  levels.observe({ level: 20, voiceActivity: true }, 95.05, window)
  levels.observe({ level: 20, voiceActivity: true }, 99.95, window)
  levels.observe({ level: 20, voiceActivity: true }, 105.05, window)

  // Act / Assert: only the bins overlapping [95, 100] survive
  expect(levels.entries().map(({ index }) => index)).toEqual([950, 999])

  // Act: record more than the retention cap without a window to prune them
  levels.clear()
  for (let index = 0; index < MAX_AUDIO_BINS + 1; index += 1) {
    levels.observe({ level: 20, voiceActivity: true }, 1_000 + index * 0.1, undefined)
  }

  // Assert: the oldest bin is dropped and the latest is kept
  expect(levels.size).toBe(MAX_AUDIO_BINS)
  expect(levels.entries()[0]?.index).toBe(10_001)
  expect(levels.entries().at(-1)?.index).toBe(10_000 + MAX_AUDIO_BINS)

  // Act: a bin far behind the latest one falls outside the last minute even without gaps filled
  levels.clear()
  levels.observe({ level: 20, voiceActivity: true }, 100, undefined)
  levels.observe({ level: 20, voiceActivity: true }, 200, undefined)

  // Assert
  expect(levels.entries().map(({ index }) => index)).toEqual([2_000])
})

test('rendered columns group bins and take the loudest one', () => {
  // Arrange
  const window = windowAt(90, 100)
  const columns = waveformColumnCount(48)
  const loud = meterPercent(locLevelToDbfs(10))
  const soft = meterPercent(locLevelToDbfs(20))

  // Act: two bins land in the same rendered column
  const grouped = waveformColumns(
    [
      { index: 940, percent: soft },
      { index: 941, percent: loud }
    ],
    window,
    columns
  )

  // Assert
  const column = Math.floor(((94 - 90) / 10) * columns)
  expect(grouped[column]).toBe(loud)
  expect(grouped.filter((value) => value !== undefined)).toHaveLength(1)
  expect(waveformColumnCount(0)).toBe(1)
})

test('a measured zero percent bin keeps a two-pixel mark while an unobserved column stays blank', () => {
  // Arrange
  const levels = new AudioLevelHistory()
  const window = windowAt(90, 100)

  // Act: one bin is a real zero measurement and the rest are missing
  expect(levels.observePercent(0, 99.95, window)).toBe(true)
  const columns = waveformColumns(levels.entries(), window, 10)

  // Assert
  expect(levels.entries()).toEqual([{ index: 999, percent: 0 }])
  expect(columns[9]).toBe(0)
  expect(waveformBarHeight(columns[9]!)).toBe(2)
  expect(columns[0]).toBeUndefined()
  expect(columns[8]).toBeUndefined()
})

test('microphone history keeps bins overlapping the window including the bin at B and caps at 600', () => {
  // Arrange
  const levels = new AudioLevelHistory()
  const window = windowAt(95, 100)

  // Act: record before, at the start, at B, and past the window
  levels.observePercent(20, 85.05, window)
  levels.observePercent(20, 95.05, window)
  levels.observePercent(20, 100, window)
  levels.observePercent(20, 105.05, window)

  // Assert: only bins overlapping [95, 100], including the bin starting at B, survive
  expect(levels.entries().map(({ index }) => index)).toEqual([950, 1000])

  // Act: record more than the retention cap without a window
  levels.clear()
  for (let index = 0; index < MAX_AUDIO_BINS + 1; index += 1) {
    levels.observePercent(30, 1_000 + index * 0.1, undefined)
  }

  // Assert: the oldest bin is dropped and the latest is kept
  expect(levels.size).toBe(MAX_AUDIO_BINS)
  expect(levels.entries()[0]?.index).toBe(10_001)
  expect(levels.entries().at(-1)?.index).toBe(10_000 + MAX_AUDIO_BINS)
})

test('projected columns drop bins beyond the projected window so frozen drags cannot pile bars at the edge', () => {
  // Arrange
  const window = windowAt(90, 100)
  const columns = 96
  const inside = meterPercent(locLevelToDbfs(20))
  const beyond = meterPercent(locLevelToDbfs(10))

  // Act: one bin overlaps the frozen window and one arrived past its live edge
  const projected = waveformColumns(
    [
      { index: 940, percent: inside },
      { index: 1099, percent: beyond }
    ],
    window,
    columns
  )

  // Assert
  expect(projected.filter((value) => value !== undefined)).toHaveLength(1)
  expect(projected[Math.floor(((94 - 90) / 10) * columns)]).toBe(inside)
  expect(projected[columns - 1]).toBeUndefined()
})

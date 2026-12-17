import { expect, test } from '@playwright/test'
import {
  FLOOR_DB,
  SPECTRUM_FALL_PER_SECOND,
  type LevelSample,
  dbfs,
  formatDb,
  levelSampleAt,
  locLevelToDbfs,
  meterPercent,
  nextRms,
  nextSpectrumBar,
  spectrumLevel
} from './acousticLevels'

test('decibels clamp full scale at 0 dBFS and the meter floor at -60 dBFS', () => {
  // Arrange / Act / Assert
  expect(dbfs(0.1)).toBeCloseTo(-20)
  expect(dbfs(1)).toBe(0)
  expect(dbfs(1.5)).toBe(0)
  expect(dbfs(0)).toBe(FLOOR_DB)
  expect(dbfs(10 ** -4)).toBe(FLOOR_DB)
})

test('a quiet signal just above the floor shows a finite level, while digital silence shows −∞', () => {
  // Arrange
  const justAboveFloor = 10 ** (-59.96 / 20)

  // Act / Assert
  expect(formatDb(dbfs(justAboveFloor))).toBe('−60.0 dBFS')
  expect(formatDb(dbfs(0), true)).toBe('−∞ dBFS')
  expect(formatDb(-40)).toBe('−40.0 dBFS')
})

test('numeric dBFS readings use the same minus sign as −∞', () => {
  // Arrange / Act
  const silent = formatDb(FLOOR_DB, true)
  const numeric = formatDb(-40)

  // Assert
  expect(numeric).toBe('−40.0 dBFS')
  expect(numeric[0]).toBe(silent[0])
})

test('the LOC Audio Level becomes attenuation below full scale within the meter range', () => {
  // Arrange / Act / Assert
  expect(locLevelToDbfs(0)).toBe(0)
  expect(locLevelToDbfs(20)).toBe(-20)
  expect(locLevelToDbfs(60)).toBe(FLOOR_DB)
  expect(locLevelToDbfs(127)).toBe(FLOOR_DB)
  expect(locLevelToDbfs(-3)).toBe(0)
})

test('meterPercent maps the floor to 0% and full scale to 100%', () => {
  // Arrange / Act / Assert
  expect(meterPercent(FLOOR_DB)).toBe(0)
  expect(meterPercent(-30)).toBe(50)
  expect(meterPercent(0)).toBe(100)
  expect(meterPercent(-70)).toBe(0)
  expect(meterPercent(3)).toBe(100)
})

test('RMS smoothing gives the same level for the same elapsed time at any frame rate', () => {
  // Arrange
  const target = -20

  // Act: one frame of a second against sixty frames of 1/60 s
  const coarse = nextRms(FLOOR_DB, target, 1)
  let fine = FLOOR_DB
  for (let frame = 0; frame < 60; frame += 1) {
    fine = nextRms(fine, target, 1 / 60)
  }

  // Assert
  expect(fine).toBeCloseTo(coarse, 8)
  expect(nextRms(-30, target, 0)).toBe(-30)
})

test('the meter rises faster than it falls', () => {
  // Arrange / Act
  const rise = nextRms(-40, -10, 0.05) - -40
  const fall = -10 - nextRms(-10, -40, 0.05)

  // Assert
  expect(fall).toBeGreaterThan(0)
  expect(rise).toBeGreaterThan(fall)
})

test('the meter settles exactly on the floor after a fall', () => {
  // Arrange
  let rms = -20
  let frames = 0

  // Act
  while (rms !== FLOOR_DB && frames < 10_000) {
    rms = nextRms(rms, FLOOR_DB, 1 / 144)
    frames += 1
  }

  // Assert
  expect(rms).toBe(FLOOR_DB)
})

test('spectrum bars span their floor to ceiling and hold their height before falling', () => {
  // Arrange / Act / Assert
  expect(spectrumLevel(-120)).toBe(0)
  expect(spectrumLevel(-110)).toBe(0)
  expect(spectrumLevel(-60)).toBe(0.5)
  expect(spectrumLevel(-10)).toBe(1)
  expect(spectrumLevel(0)).toBe(1)
  expect(nextSpectrumBar(0.2, 0.6, 0.016)).toBe(0.6)
  expect(nextSpectrumBar(0.6, 0, 0.1)).toBeCloseTo(0.6 - SPECTRUM_FALL_PER_SECOND * 0.1)
  expect(nextSpectrumBar(0.1, 0, 1)).toBe(0)
})

test('the recorded bot level nearest the review playhead is found within tolerance', () => {
  // Arrange
  const quiet: LevelSample = { atSeconds: 100, db: -50, voiceActivity: false, silent: false }
  const loud: LevelSample = { atSeconds: 100.2, db: -20, voiceActivity: true, silent: false }
  const samples = [quiet, loud]

  // Act / Assert
  expect(levelSampleAt(samples, 100.15, 0.25)).toBe(loud)
  expect(levelSampleAt(samples, 99.9, 0.25)).toBe(quiet)
  expect(levelSampleAt(samples, 100.2, 0.25)).toBe(loud)
  expect(levelSampleAt(samples, 100.5, 0.25)).toBeUndefined()
  expect(levelSampleAt([], 100, 0.25)).toBeUndefined()
})

export const FLOOR_DB = -60
export const SPEAKING_DB = -45
export const RMS_ATTACK_SECONDS = 0.05
export const RMS_RELEASE_SECONDS = 0.2
export const SPECTRUM_FLOOR_DB = -110
export const SPECTRUM_CEILING_DB = -10
export const SPECTRUM_FALL_PER_SECOND = 1.2
/// Below the readout's 0.1 dB resolution, so snapping never shows.
const RMS_SNAP_DB = 0.01

/// Decibels relative to full scale, clamped to the meter's range. Digital silence reports the
/// floor; `formatDb` renders it as −∞ only when the caller passes `silent`.
export function dbfs(amplitude: number): number {
  if (!(amplitude > 0)) {
    return FLOOR_DB
  }
  return Math.min(0, Math.max(FLOOR_DB, 20 * Math.log10(amplitude)))
}

/// The LOC Audio Level is in -dBov (draft-ietf-moq-loc-04 §2.3.3.2), 0 the loudest and 127 the
/// quietest.
export function locLevelToDbfs(level: number): number {
  const db = Math.min(0, Math.max(FLOOR_DB, -level))
  return db === 0 ? 0 : db
}

export function meterPercent(db: number): number {
  return Math.min(100, Math.max(0, ((db - FLOOR_DB) / -FLOOR_DB) * 100))
}

/// A real signal just above the floor keeps a finite reading; only digital silence shows −∞.
export function formatDb(db: number, silent = false): string {
  return silent ? '−∞ dBFS' : `${db.toFixed(1).replace('-', '−')} dBFS`
}

/// Exponential smoothing in seconds, so the meter rises and falls at the same speed whatever the
/// frame rate. It snaps to the target once close, since the decay alone never reaches it.
export function nextRms(current: number, target: number, dtSeconds: number): number {
  if (dtSeconds <= 0 || current === target) {
    return current
  }
  const seconds = target > current ? RMS_ATTACK_SECONDS : RMS_RELEASE_SECONDS
  const factor = 1 - Math.exp(-dtSeconds / seconds)
  const next = current + (target - current) * factor
  return Math.abs(target - next) < RMS_SNAP_DB ? target : next
}

export function spectrumLevel(db: number): number {
  return Math.min(1, Math.max(0, (db - SPECTRUM_FLOOR_DB) / (SPECTRUM_CEILING_DB - SPECTRUM_FLOOR_DB)))
}

export function nextSpectrumBar(previous: number, level: number, dtSeconds: number): number {
  if (level >= previous) {
    return level
  }
  return Math.max(level, previous - SPECTRUM_FALL_PER_SECOND * Math.max(0, dtSeconds))
}

export type LevelSample = { atSeconds: number; db: number; voiceActivity: boolean; silent: boolean }

/// The LOC level sample nearest to `atSeconds`, within `toleranceSeconds`. Samples are in
/// ascending time order.
export function levelSampleAt(
  samples: readonly LevelSample[],
  atSeconds: number,
  toleranceSeconds: number
): LevelSample | undefined {
  let low = 0
  let high = samples.length - 1
  while (low <= high) {
    const middle = (low + high) >> 1
    const sample = samples[middle]!
    if (sample.atSeconds === atSeconds) {
      return sample
    }
    if (sample.atSeconds < atSeconds) {
      low = middle + 1
    } else {
      high = middle - 1
    }
  }
  const before = high >= 0 ? samples[high] : undefined
  const after = low < samples.length ? samples[low] : undefined
  const nearest =
    before && after ? (atSeconds - before.atSeconds <= after.atSeconds - atSeconds ? before : after) : (before ?? after)
  if (!nearest || Math.abs(nearest.atSeconds - atSeconds) > toleranceSeconds) {
    return undefined
  }
  return nearest
}

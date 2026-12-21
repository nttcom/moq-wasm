import type { AudioLevel } from 'moq-wasm/media'
import { locLevelToDbfs, meterPercent } from './acousticLevels'
import { type ReplayWindow, projectCaptureSeconds } from './rewindWindow'

export const AUDIO_BIN_SECONDS = 0.1
const BINS_PER_SECOND = 10
export const MAX_AUDIO_BINS = 600
export const WAVEFORM_BAR_WIDTH = 3
export const WAVEFORM_BAR_GAP = 2
export const WAVEFORM_MIN_BAR_HEIGHT = 2
export const WAVEFORM_MAX_BAR_HEIGHT = 28

export type AudioLevelBin = { index: number; percent: number }

/// Keeps the loudest percentage of each absolute 100 ms bin, placed at the SDK's live edge when it
/// arrived.
export class AudioLevelHistory {
  private readonly bins = new Map<number, number>()

  observePercent(percent: number, edgeSeconds: number, window: ReplayWindow | undefined): boolean {
    if (!Number.isFinite(edgeSeconds) || edgeSeconds <= 0) {
      return false
    }
    const index = Math.floor(edgeSeconds * BINS_PER_SECOND)
    const previous = this.bins.get(index)
    const changed = previous === undefined || percent > previous
    if (changed) {
      this.bins.set(index, percent)
    }
    const size = this.bins.size
    this.retain(window)
    return changed || this.bins.size !== size
  }

  retain(window: ReplayWindow | undefined): void {
    if (window && Number.isFinite(window.endSeconds) && window.endSeconds > 0) {
      for (const index of this.bins.keys()) {
        const binStart = index * AUDIO_BIN_SECONDS
        const binEnd = binStart + AUDIO_BIN_SECONDS
        if (binEnd <= window.startSeconds || binStart > window.endSeconds) {
          this.bins.delete(index)
        }
      }
    }
    if (this.bins.size > 0) {
      let latest = -Infinity
      for (const index of this.bins.keys()) {
        if (index > latest) {
          latest = index
        }
      }
      const oldest = latest - MAX_AUDIO_BINS
      for (const index of this.bins.keys()) {
        if (index <= oldest) {
          this.bins.delete(index)
        }
      }
    }
  }

  clear(): void {
    this.bins.clear()
  }

  get size(): number {
    return this.bins.size
  }

  entries(): AudioLevelBin[] {
    return [...this.bins.entries()].sort(([a], [b]) => a - b).map(([index, percent]) => ({ index, percent }))
  }
}

/// Keeps the loudest incoming LOC Audio Level of each absolute 100 ms bin.
export class BotAudioLevels extends AudioLevelHistory {
  observe(level: AudioLevel, edgeSeconds: number, window: ReplayWindow | undefined): boolean {
    return this.observePercent(meterPercent(locLevelToDbfs(level.level)), edgeSeconds, window)
  }
}

export function waveformColumnCount(plotWidth: number): number {
  return Math.max(1, Math.floor((plotWidth + WAVEFORM_BAR_GAP) / (WAVEFORM_BAR_WIDTH + WAVEFORM_BAR_GAP)))
}

export function waveformColumns(
  bins: readonly AudioLevelBin[],
  window: ReplayWindow,
  columns: number
): (number | undefined)[] {
  const result = new Array<number | undefined>(columns).fill(undefined)
  if (columns <= 0) {
    return result
  }
  for (const bin of bins) {
    const binStart = bin.index * AUDIO_BIN_SECONDS
    const binEnd = binStart + AUDIO_BIN_SECONDS
    if (binEnd <= window.startSeconds || binStart > window.endSeconds) {
      continue
    }
    const column = Math.min(columns - 1, Math.floor(projectCaptureSeconds(binStart, window) * columns))
    const previous = result[column]
    if (previous === undefined || bin.percent > previous) {
      result[column] = bin.percent
    }
  }
  return result
}

export function waveformBarHeight(percent: number): number {
  const clamped = Math.min(100, Math.max(0, percent))
  return WAVEFORM_MIN_BAR_HEIGHT + Math.round((clamped / 100) * (WAVEFORM_MAX_BAR_HEIGHT - WAVEFORM_MIN_BAR_HEIGHT))
}

export type WaveformColors = { accent: string; subtle: string; muted: string; rail: string }

export function drawWaveform(
  ctx: CanvasRenderingContext2D,
  width: number,
  height: number,
  columns: readonly (number | undefined)[],
  cursorFraction: number | undefined,
  colors: WaveformColors,
  row: 'bot' | 'mic' = 'bot'
): void {
  const centerY = height / 2
  ctx.fillStyle = colors.rail
  ctx.fillRect(0, centerY - 0.5, width, 1)
  if (columns.length === 0) {
    return
  }
  const pitch = WAVEFORM_BAR_WIDTH + WAVEFORM_BAR_GAP
  const totalWidth = columns.length * pitch - WAVEFORM_BAR_GAP
  const offset = Math.max(0, (width - totalWidth) / 2)
  const cursorX = cursorFraction === undefined ? undefined : cursorFraction * width
  for (let column = 0; column < columns.length; column += 1) {
    const percent = columns[column]
    if (percent === undefined) {
      continue
    }
    const barHeight = waveformBarHeight(percent)
    const x = offset + column * pitch
    const y = centerY - barHeight / 2
    const barCenter = x + WAVEFORM_BAR_WIDTH / 2
    ctx.fillStyle =
      row === 'mic' ? colors.muted : cursorX !== undefined && barCenter <= cursorX ? colors.accent : colors.subtle
    ctx.beginPath()
    ctx.roundRect(x, y, WAVEFORM_BAR_WIDTH, barHeight, Math.min(WAVEFORM_BAR_WIDTH / 2, barHeight / 2))
    ctx.fill()
  }
}

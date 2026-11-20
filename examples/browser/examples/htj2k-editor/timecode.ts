import { FRAME_MS } from './camera'

const pad = (value: number) => String(value).padStart(2, '0')

/// A wallclock as broadcast timecode, `HH:MM:SS:FF` at 30 frames per second.
export function timecode(wallclock: number | undefined): string {
  if (wallclock === undefined) {
    return '--:--:--:--'
  }
  const date = new Date(wallclock)
  const frames = Math.floor(date.getMilliseconds() / FRAME_MS)
  return `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}:${pad(frames)}`
}

/// A length as seconds and frames, `3.0s (90f)`.
export function duration(ms: number): string {
  return `${(ms / 1000).toFixed(1)}s (${Math.round(ms / FRAME_MS)}f)`
}

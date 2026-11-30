import type { MediaCatalogTrack } from '../catalog'

const STALL_MS = 500
/// So one late frame of a slow track does not count as a stall.
const STALL_FRAME_INTERVALS = 2
/// So a repeat of a still picture held up by the path's jitter, or lost, does
/// not count as a stall.
const STALL_STILL_REPEATS = 3

/// How long a picture may stand still before it counts as stalled: 500 ms, two
/// frame intervals of a track the catalog lists below 4 fps, or three
/// `stillFrameRepeat` intervals of a track whose still picture is repeated.
export function stallTimeoutMs(track: Pick<MediaCatalogTrack, 'framerate' | 'stillFrameRepeat'> | undefined): number {
  const framerate = track?.framerate
  const frameMs = framerate && framerate > 0 ? (STALL_FRAME_INTERVALS * 1000) / framerate : 0
  return Math.max(STALL_MS, frameMs, STALL_STILL_REPEATS * (track?.stillFrameRepeat ?? 0))
}

export class StallWatch {
  private timer: ReturnType<typeof setTimeout> | undefined
  stalled = false

  constructor(private readonly onChange: () => void) {}

  framePresented(track: Pick<MediaCatalogTrack, 'framerate' | 'stillFrameRepeat'> | undefined): void {
    this.clear()
    this.timer = setTimeout(() => {
      this.timer = undefined
      this.setStalled(true)
    }, stallTimeoutMs(track))
  }

  clear(): void {
    if (this.timer !== undefined) {
      clearTimeout(this.timer)
      this.timer = undefined
    }
    this.setStalled(false)
  }

  private setStalled(stalled: boolean): void {
    if (this.stalled !== stalled) {
      this.stalled = stalled
      this.onChange()
    }
  }
}

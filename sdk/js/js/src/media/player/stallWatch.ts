import type { MediaCatalogTrack } from '../catalog'

const STALL_MS = 500
const STALL_FRAME_INTERVALS = 2
const STALL_STILL_REPEATS = 3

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

import { positionMicrosFrom } from './playoutClock'

const LATE_MS = 33

type PendingFrame = {
  frame: VideoFrame
  atMs: number
}

type Presented = {
  captureMicros: number
  atMs: number
}

export class VideoPlayout {
  private pending: PendingFrame[] = []
  private timer: ReturnType<typeof setTimeout> | undefined
  private last: Presented | undefined
  private paused = false
  private showingNextWhilePaused = false
  dropped = 0
  late = 0

  constructor(private readonly show: (frame: VideoFrame) => void) {}

  present(frame: VideoFrame, atMs: number): void {
    if (this.last && frame.timestamp && frame.timestamp <= this.last.captureMicros) {
      frame.close()
      this.dropped += 1
      return
    }
    this.pending.push({ frame, atMs })
    this.keepCaptureOrder()
    this.schedule()
  }

  get queued(): number {
    return this.pending.length
  }

  flush(): void {
    for (const { frame } of this.pending) {
      frame.close()
    }
    this.pending = []
    this.clearTimer()
    this.last = undefined
  }

  setPaused(paused: boolean): void {
    this.paused = paused
    if (!paused) {
      this.showingNextWhilePaused = false
    }
    this.schedule()
  }

  showNextWhilePaused(): void {
    this.showingNextWhilePaused = true
    this.schedule()
  }

  shift(deltaMs: number, fromCaptureMicros = Number.NEGATIVE_INFINITY): void {
    for (const pending of this.pending) {
      if (pending.frame.timestamp >= fromCaptureMicros) {
        pending.atMs += deltaMs
      }
    }
    if (this.last && this.last.captureMicros >= fromCaptureMicros) {
      this.last = { ...this.last, atMs: this.last.atMs + deltaMs }
    }
    this.keepCaptureOrder()
    this.schedule()
  }

  positionMicrosAt(nowMs: number): number | undefined {
    return positionMicrosFrom(this.last, nowMs)
  }

  private keepCaptureOrder(): void {
    this.pending.sort((left, right) => left.frame.timestamp - right.frame.timestamp)
    let earliestMs = Number.NEGATIVE_INFINITY
    for (const pending of this.pending) {
      pending.atMs = Math.max(pending.atMs, earliestMs)
      earliestMs = pending.atMs
    }
  }

  private schedule(): void {
    this.clearTimer()
    const head = this.pending[0]
    if (!head || (this.paused && !this.showingNextWhilePaused)) {
      return
    }
    this.timer = setTimeout(
      () => {
        this.timer = undefined
        if (this.paused) {
          this.presentHead()
        } else {
          this.presentDue()
        }
      },
      this.paused ? 0 : Math.max(0, head.atMs - performance.now())
    )
  }

  private clearTimer(): void {
    if (this.timer !== undefined) {
      clearTimeout(this.timer)
      this.timer = undefined
    }
  }

  private presentHead(): void {
    const head = this.pending.shift()
    this.showingNextWhilePaused = false
    if (head) {
      this.last = head.frame.timestamp ? { captureMicros: head.frame.timestamp, atMs: performance.now() } : undefined
      this.show(head.frame)
    }
  }

  private presentDue(): void {
    const nowMs = performance.now()
    const firstNotDue = this.pending.findIndex((pending) => pending.atMs > nowMs)
    const due = this.pending.splice(0, firstNotDue === -1 ? this.pending.length : firstNotDue)
    const shown = due.pop()
    for (const { frame } of due) {
      frame.close()
    }
    this.dropped += due.length
    if (shown) {
      if (nowMs - shown.atMs > LATE_MS) {
        this.late += 1
      }
      this.last = shown.frame.timestamp ? { captureMicros: shown.frame.timestamp, atMs: nowMs } : undefined
      this.show(shown.frame)
    }
    this.schedule()
  }
}

import { MseSink, type MseSources } from '../internal/mseSink'
import type { ReviewFrame } from './rewind'

const REVIEW_BUFFER_AHEAD_SECONDS = 8
const REVIEW_DRAINED_SECONDS = 0.5
const APPEND_POLL_MS = 200

export class CmafReview {
  sink: MseSink | undefined
  needsOpen = true
  private positionListener = new AbortController()

  async open(
    element: HTMLVideoElement,
    sources: MseSources,
    onPosition: (secondsFromStart: number) => void
  ): Promise<MseSink | undefined> {
    const previous = this.sink
    this.positionListener.abort()
    const listener = (this.positionListener = new AbortController())
    const sink = await MseSink.open(element, sources)
    this.sink = sink
    this.needsOpen = false
    element.addEventListener('timeupdate', () => onPosition(sink.secondsFromStart()), { signal: listener.signal })
    return previous
  }

  async append(frames: ReviewFrame[], audio: ReviewFrame[], isCurrent: () => boolean): Promise<boolean> {
    const sink = this.sink
    if (!isCurrent() || !sink) {
      return false
    }
    for (const frame of frames) {
      sink.appendVideo(frame.data)
    }
    for (const chunk of audio) {
      sink.appendAudio(chunk.data)
    }
    while (isCurrent()) {
      const ahead = (sink.bufferedEnd() ?? 0) - sink.element.currentTime
      if (ahead < REVIEW_BUFFER_AHEAD_SECONDS) {
        break
      }
      await new Promise((resolve) => setTimeout(resolve, APPEND_POLL_MS))
    }
    return isCurrent()
  }

  drained(): boolean {
    return (
      this.sink !== undefined && (this.sink.bufferedEnd() ?? 0) - this.sink.element.currentTime < REVIEW_DRAINED_SECONDS
    )
  }

  close(): void {
    this.positionListener.abort()
    this.sink?.close()
    this.sink = undefined
    this.needsOpen = true
  }
}

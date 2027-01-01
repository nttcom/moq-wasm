import { MseSink, type MseSources } from '../internal/mseSink'
import type { ReviewFrame } from './rewind'

const REVIEW_BUFFER_AHEAD_SECONDS = 8
const REVIEW_DRAINED_SECONDS = 0.5
const APPEND_POLL_MS = 200
/// An element whose audio does not reach the position shows no frame, and reports no failure.
const FIRST_FRAME_DEADLINE_MS = 2_000

export type CmafReviewCallbacks = {
  onPosition(secondsFromStart: number): void
  /// The element shows its first frame, failed and never will, or has taken too long.
  onFirstFrame(): void
  /// False while the review is paused or its clock is held for a player still loading.
  mayPlay(): boolean
}

async function waitWhile(condition: () => boolean): Promise<void> {
  while (condition()) {
    await new Promise((resolve) => setTimeout(resolve, APPEND_POLL_MS))
  }
}

export class CmafReview {
  sink: MseSink | undefined
  needsOpen = true
  private positionListener = new AbortController()

  /// `previous` is the sink the opened one replaces. Resolves with `undefined`,
  /// leaving `element` free, when `isCurrent` says the review ended while it opened.
  async open(
    element: HTMLVideoElement,
    sources: MseSources,
    isCurrent: () => boolean,
    { onPosition, onFirstFrame, mayPlay }: CmafReviewCallbacks
  ): Promise<{ sink: MseSink; previous: MseSink | undefined } | undefined> {
    const previous = this.sink
    this.positionListener.abort()
    const listener = (this.positionListener = new AbortController())
    // Before the wait: a seek during it asks for another open.
    this.needsOpen = false
    const sink = await MseSink.open(element, sources)
    if (!isCurrent()) {
      sink.close()
      return undefined
    }
    this.sink = sink
    element.addEventListener('timeupdate', () => onPosition(sink.secondsFromStart()), { signal: listener.signal })
    this.stopAtFirstFrame(element, listener.signal, onFirstFrame, mayPlay)
    return { sink, previous }
  }

  /// MSE starts the element by itself once enough is buffered, so it is paused
  /// again while it may not play. Not before its first frame: a player holds the
  /// clock until then.
  private stopAtFirstFrame(
    element: HTMLVideoElement,
    signal: AbortSignal,
    onFirstFrame: () => void,
    mayPlay: () => boolean
  ): void {
    let shown = false
    const pauseUnlessWanted = () => {
      if (shown && !signal.aborted && !mayPlay()) {
        element.pause()
      }
    }
    const show = () => {
      if (!shown && !signal.aborted) {
        shown = true
        onFirstFrame()
        pauseUnlessWanted()
      }
    }
    const deadline = setTimeout(show, FIRST_FRAME_DEADLINE_MS)
    signal.addEventListener('abort', () => clearTimeout(deadline))
    element.requestVideoFrameCallback(show)
    element.addEventListener('error', show, { signal })
    element.addEventListener(
      'playing',
      () => {
        // A hidden tab presents no frame, so no frame callback runs there.
        if (document.hidden) {
          show()
        }
        pauseUnlessWanted()
      },
      { signal }
    )
  }

  async append(frames: ReviewFrame[], audio: ReviewFrame[], isCurrent: () => boolean): Promise<boolean> {
    const sink = this.sink
    if (!isCurrent() || !sink) {
      return false
    }
    // Until the element starts, nothing it holds drains and this window may be
    // the one that starts it, so the sink is paced on what it held before.
    const heldSeconds = sink.aheadSeconds
    for (const frame of frames) {
      sink.appendVideo(frame.data)
    }
    for (const chunk of audio) {
      sink.appendAudio(chunk.data)
    }
    await waitWhile(() => {
      if (!isCurrent() || sink.appending) {
        return isCurrent()
      }
      const full = (sink.started ? sink.aheadSeconds : heldSeconds) >= REVIEW_BUFFER_AHEAD_SECONDS
      if (full) {
        sink.endIfStalled()
      }
      return full
    })
    return isCurrent()
  }

  /// Resolves once the element has played everything appended, or `isCurrent` says the review ended.
  async playOut(isCurrent: () => boolean): Promise<void> {
    const sink = this.sink
    // Until this review opens its own, the sink is the one of the review before.
    if (!sink || this.needsOpen) {
      return
    }
    sink.finish()
    await waitWhile(() => isCurrent() && !sink.playedOut)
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

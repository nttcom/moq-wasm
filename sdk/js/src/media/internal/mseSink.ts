const PLAYBACK_BUFFER_THRESHOLD_SECONDS = 1
const RETAINED_BEHIND_PLAYHEAD_SECONDS = 30
const EVICT_WHEN_BEHIND_SECONDS = 60
/// `HTMLMediaElement.HAVE_FUTURE_DATA`: below it the element cannot play on.
const HAVE_FUTURE_DATA = 3
/// An element stalls short of a track's end, further short the faster it plays
/// (0.4 s at 4x in Chromium).
const RAN_OUT_SECONDS = 1

export type MseTrackSource = {
  mimeType: string
  initSegment: Uint8Array
}

export type MseSources = {
  video: MseTrackSource
  audio?: MseTrackSource
  startAtSeconds?: number
}

type Buffered = {
  sourceBuffer: SourceBuffer
  queue: Uint8Array[]
  /// The last `appendBuffer` threw, so no `updateend` takes the queue further.
  refused?: boolean
}

function covers(ranges: TimeRanges, seconds: number): boolean {
  for (let index = 0; index < ranges.length; index += 1) {
    if (ranges.start(index) <= seconds && seconds <= ranges.end(index)) {
      return true
    }
  }
  return false
}

export class MseSink {
  private readonly mediaSource = new MediaSource()
  private readonly objectUrl: string
  private video: Buffered | undefined
  private audio: Buffered | undefined
  private startedAtSeconds: number | undefined
  private seekingToNewestRange = false
  private finishing = false
  private resumesAfterAppend = false

  private constructor(
    readonly element: HTMLVideoElement,
    private readonly startAtSeconds: number
  ) {
    this.objectUrl = URL.createObjectURL(this.mediaSource)
  }

  static async open(element: HTMLVideoElement, { video, audio, startAtSeconds = 0 }: MseSources): Promise<MseSink> {
    const sink = new MseSink(element, startAtSeconds)
    await new Promise<void>((resolve, reject) => {
      sink.mediaSource.addEventListener('sourceopen', () => resolve(), { once: true })
      sink.mediaSource.addEventListener('error', () => reject(new Error('MediaSource failed to open')), {
        once: true
      })
      element.srcObject = null
      element.muted = audio === undefined
      element.src = sink.objectUrl
    })
    sink.video = sink.attach(video)
    sink.audio = audio ? sink.attach(audio) : undefined
    sink.appendVideo(video.initSegment)
    if (audio) {
      sink.appendAudio(audio.initSegment)
    }
    return sink
  }

  appendVideo(data: Uint8Array): void {
    this.enqueue(this.video, data)
  }

  appendAudio(data: Uint8Array): void {
    this.enqueue(this.audio, data)
  }

  resumeAtNewestRange(): void {
    this.seekingToNewestRange = true
  }

  bufferedEnd(): number | undefined {
    if (this.closed) {
      return undefined
    }
    const buffered = this.video?.sourceBuffer.buffered
    return buffered && buffered.length > 0 ? buffered.end(buffered.length - 1) : undefined
  }

  /// True while a buffer takes a fragment or has one still to take: `updating`
  /// drops before the `updateend` that starts the next. A buffer that refused
  /// one takes no more until another is given to it.
  get appending(): boolean {
    return (
      !this.element.error &&
      [this.video, this.audio].some(
        (each) => each !== undefined && (each.sourceBuffer.updating || (each.queue.length > 0 && !each.refused))
      )
    )
  }

  get started(): boolean {
    return this.startedAtSeconds !== undefined
  }

  /// How far the video reaches past the position, or, until the element starts,
  /// all the video it holds.
  get aheadSeconds(): number {
    const end = this.bufferedEnd()
    if (end === undefined) {
      return 0
    }
    return end - (this.started ? this.element.currentTime : this.video!.sourceBuffer.buffered.start(0))
  }

  /// A started element stalls where one buffer runs out, such as audio that
  /// stops before the video. Ending the stream lets it play what the other
  /// holds; the next append opens the stream again. Not while `appending`.
  endIfStalled(): void {
    // `readyState` is also low during a seek, such as the one that starts playback.
    if (!this.started || this.element.readyState >= HAVE_FUTURE_DATA || this.mediaSource.readyState !== 'open') {
      return
    }
    const position = this.element.currentTime + RAN_OUT_SECONDS
    if ([this.video, this.audio].some((each) => each !== undefined && !covers(each.sourceBuffer.buffered, position))) {
      this.mediaSource.endOfStream()
    }
  }

  /// Ends the stream once the fragments given to the sink are appended, so that
  /// the element plays to the end of what it holds, however little that is.
  finish(): void {
    this.finishing = true
    this.endWhenAppended()
  }

  /// After `finish`: the element has played everything, has failed, or holds
  /// nothing it can play.
  get playedOut(): boolean {
    return (
      this.element.ended ||
      Boolean(this.element.error) ||
      (this.mediaSource.readyState === 'ended' && this.startedAtSeconds === undefined)
    )
  }

  /// The element then starts only once audio is buffered too.
  get waitsForAudio(): boolean {
    return this.audio !== undefined
  }

  secondsFromStart(): number {
    return this.startedAtSeconds === undefined ? 0 : this.element.currentTime - this.startedAtSeconds
  }

  close(): void {
    this.element.muted = true
    this.element.removeAttribute('src')
    this.element.load()
    URL.revokeObjectURL(this.objectUrl)
  }

  /// Detaching the MediaSource removes its SourceBuffers, whose `buffered`
  /// then throws.
  private get closed(): boolean {
    return this.mediaSource.readyState === 'closed'
  }

  private attach(source: MseTrackSource): Buffered {
    const sourceBuffer = this.mediaSource.addSourceBuffer(source.mimeType)
    const buffered: Buffered = { sourceBuffer, queue: [] }
    // A close aborts the append in progress, which still ends with `updateend`.
    sourceBuffer.addEventListener('updateend', () => {
      if (this.closed) {
        return
      }
      this.startWhenBuffered()
      this.seekToNewestRangeWhenBuffered()
      this.evictBehindPlayhead(buffered)
      this.flush(buffered)
      this.endWhenAppended()
      this.resumeAfterAppend()
    })
    return buffered
  }

  private endWhenAppended(): void {
    if (!this.finishing || this.mediaSource.readyState !== 'open' || this.appending) {
      return
    }
    this.mediaSource.endOfStream()
    this.startWhenBuffered()
  }

  private enqueue(buffered: Buffered | undefined, data: Uint8Array): void {
    // An element that failed to decode a fragment takes no more.
    if (!buffered || this.closed || this.element.error) {
      return
    }
    // An element that played an ended stream to its end paused there.
    this.resumesAfterAppend ||= this.element.ended
    buffered.queue.push(data)
    this.flush(buffered)
  }

  private resumeAfterAppend(): void {
    const position = this.element.currentTime
    if (this.resumesAfterAppend && (this.bufferedEnd() ?? 0) > position) {
      this.resumesAfterAppend = false
      // The element says `ended` until a seek, and `play` would then start over.
      this.element.currentTime = position
      void this.element.play().catch(() => undefined)
    }
  }

  private flush(buffered: Buffered): void {
    if (buffered.sourceBuffer.updating || buffered.queue.length === 0) {
      return
    }
    const data = buffered.queue.shift()!.slice()
    buffered.refused = true
    buffered.sourceBuffer.appendBuffer(data)
    buffered.refused = false
  }

  private startWhenBuffered(): void {
    const end = this.bufferedEnd()
    if (this.startedAtSeconds !== undefined || end === undefined) {
      return
    }
    const bufferStart = this.video!.sourceBuffer.buffered.start(0)
    let start = Math.min(bufferStart + this.startAtSeconds, end)
    const audioRanges = this.audio?.sourceBuffer.buffered
    if (audioRanges) {
      if (audioRanges.length === 0) {
        return
      }
      start = Math.max(start, audioRanges.start(0))
      if (!covers(audioRanges, start)) {
        return
      }
    }
    // An ended stream gets no more to wait for.
    if (end - start < PLAYBACK_BUFFER_THRESHOLD_SECONDS && this.mediaSource.readyState !== 'ended') {
      return
    }
    this.startedAtSeconds = bufferStart
    this.element.currentTime = start
    void this.element.play().catch(() => undefined)
  }

  private seekToNewestRangeWhenBuffered(): void {
    const ranges = this.video?.sourceBuffer.buffered
    if (!this.seekingToNewestRange || !ranges || ranges.length < 2) {
      return
    }
    const newest = ranges.length - 1
    const audioRanges = this.audio?.sourceBuffer.buffered
    const start = Math.max(
      ranges.start(newest),
      audioRanges && audioRanges.length > 0 ? audioRanges.start(audioRanges.length - 1) : 0
    )
    if (ranges.end(newest) - start < PLAYBACK_BUFFER_THRESHOLD_SECONDS) {
      return
    }
    this.seekingToNewestRange = false
    this.element.currentTime = start
  }

  private evictBehindPlayhead(buffered: Buffered): void {
    const ranges = buffered.sourceBuffer.buffered
    if (ranges.length === 0 || buffered.sourceBuffer.updating) {
      return
    }
    const behind = this.element.currentTime - ranges.start(0)
    if (behind > EVICT_WHEN_BEHIND_SECONDS) {
      buffered.sourceBuffer.remove(0, this.element.currentTime - RETAINED_BEHIND_PLAYHEAD_SECONDS)
    }
  }
}

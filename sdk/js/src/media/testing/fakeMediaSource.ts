export class FakeSourceBuffer {
  updating = false
  removed = false
  /// Refuses further appends, as a buffer at the browser's size limit does.
  full = false
  private readonly listeners: (() => void)[] = []
  private endSeconds: number | undefined

  get buffered(): TimeRanges {
    if (this.removed) {
      throw new DOMException('This SourceBuffer has been removed from the parent media source.', 'InvalidStateError')
    }
    const end = this.endSeconds ?? 0
    return { length: this.endSeconds === undefined ? 0 : 1, start: () => 0, end: () => end } as TimeRanges
  }

  addEventListener(_type: 'updateend', listener: () => void): void {
    this.listeners.push(listener)
  }

  constructor(private readonly reopen: () => void = () => undefined) {}

  appendBuffer(): void {
    // Appending to an ended stream opens it again.
    this.reopen()
    if (this.full) {
      throw new DOMException('The SourceBuffer is full.', 'QuotaExceededError')
    }
    this.updating = true
  }

  /// Buffers from 0 to `endSeconds` once the append in progress ends.
  finishAppend(endSeconds: number): void {
    this.endSeconds = endSeconds
    this.updating = false
    for (const listener of this.listeners) {
      listener()
    }
  }

  remove(): void {
    this.removed = true
    if (this.updating) {
      this.updating = false
      for (const listener of this.listeners) {
        listener()
      }
    }
  }
}

export class FakeMediaSource extends EventTarget {
  static opened: FakeMediaSource | undefined
  readyState: ReadyState = 'closed'
  readonly sourceBuffers: FakeSourceBuffer[] = []

  constructor() {
    super()
    FakeMediaSource.opened = this
  }

  addSourceBuffer(): FakeSourceBuffer {
    const sourceBuffer = new FakeSourceBuffer(() => (this.readyState = 'open'))
    this.sourceBuffers.push(sourceBuffer)
    return sourceBuffer
  }

  open(): void {
    this.readyState = 'open'
    this.dispatchEvent(new Event('sourceopen'))
  }

  endOfStream(): void {
    this.readyState = 'ended'
  }

  detach(): void {
    this.readyState = 'closed'
    for (const sourceBuffer of this.sourceBuffers) {
      sourceBuffer.remove()
    }
  }
}

const sourcesByUrl: FakeMediaSource[] = []

/// The source `URL.createObjectURL` gave `url` to.
export function fakeMediaSourceAt(url: string): FakeMediaSource | undefined {
  return sourcesByUrl[Number(url.split('/').at(-1))]
}

export function installFakeMediaSource(): void {
  Object.assign(globalThis, { MediaSource: FakeMediaSource })
  URL.createObjectURL = (source) => `blob:media-source/${sourcesByUrl.push(source as unknown as FakeMediaSource) - 1}`
  URL.revokeObjectURL = () => undefined
}

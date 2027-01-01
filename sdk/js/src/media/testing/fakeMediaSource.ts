export class FakeSourceBuffer {
  updating = false
  removed = false
  private readonly listeners: (() => void)[] = []

  get buffered(): TimeRanges {
    if (this.removed) {
      throw new DOMException('This SourceBuffer has been removed from the parent media source.', 'InvalidStateError')
    }
    return { length: 0, start: () => 0, end: () => 0 } as TimeRanges
  }

  addEventListener(_type: 'updateend', listener: () => void): void {
    this.listeners.push(listener)
  }

  appendBuffer(): void {
    this.updating = true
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
    const sourceBuffer = new FakeSourceBuffer()
    this.sourceBuffers.push(sourceBuffer)
    return sourceBuffer
  }

  open(): void {
    this.readyState = 'open'
    this.dispatchEvent(new Event('sourceopen'))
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

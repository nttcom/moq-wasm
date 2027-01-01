import { fakeMediaSourceAt } from '../../testing/fakeMediaSource'

export class FakePictureElement extends EventTarget {
  readonly dataset: Record<string, string> = {}
  playCalls = 0
  paused = true
  currentTime = 0
  muted = false
  ended = false
  error: MediaError | null = null
  srcObject: unknown = null
  private sourceUrl: string | undefined
  private frameCallbacks: (() => void)[] = []

  setAttribute(): void {}

  remove(): void {}

  set src(url: string) {
    this.sourceUrl = url
    queueMicrotask(() => fakeMediaSourceAt(url)?.open())
  }

  getAttribute(): string | null {
    return this.sourceUrl ?? null
  }

  removeAttribute(): void {
    this.sourceUrl = undefined
  }

  load(): void {}

  play(): Promise<void> {
    this.playCalls += 1
    this.paused = false
    return Promise.resolve()
  }

  pause(): void {
    this.paused = true
  }

  getContext(): { drawImage(): void; clearRect(): void } | null {
    return { drawImage() {}, clearRect() {} }
  }

  requestVideoFrameCallback(callback: () => void): number {
    this.frameCallbacks.push(callback)
    return this.frameCallbacks.length
  }

  presentFrame(): void {
    const callbacks = this.frameCallbacks
    this.frameCallbacks = []
    for (const callback of callbacks) {
      callback()
    }
  }
}

export class FakePictureContainer {
  readonly clientHeight = 360
  readonly prepended: FakePictureElement[] = []

  prepend(...elements: FakePictureElement[]): void {
    this.prepended.unshift(...elements)
  }
}

export function installFakePictureDocument(): () => void {
  const globals = globalThis as Record<string, unknown>
  globals.document = { createElement: () => new FakePictureElement() }
  globals.HTMLVideoElement = FakePictureElement
  return () => {
    delete globals.document
    delete globals.HTMLVideoElement
  }
}

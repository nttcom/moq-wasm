export class FakePictureElement extends EventTarget {
  readonly dataset: Record<string, string> = {}
  playCalls = 0
  private frameCallbacks: (() => void)[] = []

  setAttribute(): void {}

  remove(): void {}

  play(): Promise<void> {
    this.playCalls += 1
    return Promise.resolve()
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
  return () => {
    delete globals.document
  }
}

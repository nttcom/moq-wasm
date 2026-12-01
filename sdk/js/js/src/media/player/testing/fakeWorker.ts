import { test } from '@playwright/test'

export class FakeWorker {
  onmessage: ((event: MessageEvent) => void) | null = null
  private terminated = false

  postMessage(): void {}

  terminate(): void {
    this.terminated = true
  }

  post(data: unknown): void {
    if (!this.terminated) {
      this.onmessage?.({ data } as MessageEvent)
    }
  }
}

/// Installs `FakeWorker` as `Worker` for each test of the calling file and
/// returns the workers started in each test, emptied before each test.
export function collectFakeWorkers(): FakeWorker[] {
  const started: FakeWorker[] = []
  let original: PropertyDescriptor | undefined
  test.beforeEach(() => {
    started.length = 0
    original = Object.getOwnPropertyDescriptor(globalThis, 'Worker')
    const Worker = class extends FakeWorker {
      constructor() {
        super()
        started.push(this)
      }
    }
    Object.defineProperty(globalThis, 'Worker', { value: Worker, configurable: true, writable: true })
  })
  test.afterEach(() => {
    if (original) {
      Object.defineProperty(globalThis, 'Worker', original)
    } else {
      Reflect.deleteProperty(globalThis, 'Worker')
    }
  })
  return started
}

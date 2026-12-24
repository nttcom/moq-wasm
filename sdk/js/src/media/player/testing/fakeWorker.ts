import { test } from '@playwright/test'

export class FakeWorker {
  onmessage: ((event: MessageEvent) => void) | null = null
  readonly messages: unknown[] = []
  private terminated = false

  postMessage(message: unknown): void {
    this.messages.push(message)
  }

  terminate(): void {
    this.terminated = true
  }

  post(data: unknown): void {
    if (!this.terminated) {
      this.onmessage?.({ data } as MessageEvent)
    }
  }
}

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

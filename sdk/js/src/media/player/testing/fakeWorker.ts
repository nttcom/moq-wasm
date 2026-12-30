import { test } from '@playwright/test'
import { replaceGlobals } from '../../../testing/replaceGlobals'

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
  let restoreGlobals = () => {}
  test.beforeEach(() => {
    started.length = 0
    const Worker = class extends FakeWorker {
      constructor() {
        super()
        started.push(this)
      }
    }
    restoreGlobals = replaceGlobals({ Worker })
  })
  test.afterEach(() => {
    restoreGlobals()
  })
  return started
}

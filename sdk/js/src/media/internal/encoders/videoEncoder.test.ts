import { expect, test } from '@playwright/test'
import { settle } from '../../../testing/settle'
import { replaceGlobals } from '../../../testing/replaceGlobals'

let restoreGlobals = () => {}
const processed: unknown[] = []
let closes = 0
let onmessage: (event: MessageEvent) => void

test.beforeAll(async () => {
  const worker = {
    postMessage: () => {},
    close: () => (closes += 1),
    onmessage: undefined as ((event: MessageEvent) => void) | undefined
  }
  restoreGlobals = replaceGlobals({
    self: worker,
    MediaStreamTrackProcessor: class {
      readonly readable = new ReadableStream({ start: (controller) => controller.close() })

      constructor({ track }: { track: unknown }) {
        processed.push(track)
      }
    }
  })
  await import('./videoEncoder')
  onmessage = worker.onmessage!
})

test.afterAll(() => {
  restoreGlobals()
})

test('a transferred track is read in the worker and stopped at stop', async () => {
  // Arrange: what a page without MediaStreamTrackProcessor posts
  let stopped = false
  const track = { stop: () => (stopped = true) }

  // Act
  const start = { type: 'start', keyframeIntervalMicros: 1_000_000, configs: [{}], resendStillFrames: false, track }
  onmessage({ data: start } as unknown as MessageEvent)
  await settle()
  onmessage({ data: { type: 'stop' } } as unknown as MessageEvent)

  // Assert
  expect(processed).toEqual([track])
  expect(stopped).toBe(true)
  expect(closes).toBe(1)
})

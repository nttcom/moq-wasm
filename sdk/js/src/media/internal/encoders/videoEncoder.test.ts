import { expect, test } from '@playwright/test'
import { settle } from '../../../testing/settle'

const GLOBALS = ['self', 'MediaStreamTrackProcessor'] as const

const originals = new Map<string, PropertyDescriptor | undefined>()
const processed: unknown[] = []
let closes = 0
let onmessage: (event: MessageEvent) => void

test.beforeAll(async () => {
  for (const name of GLOBALS) {
    originals.set(name, Object.getOwnPropertyDescriptor(globalThis, name))
  }
  const scope = globalThis as Record<string, unknown>
  const worker = {
    postMessage: () => {},
    close: () => (closes += 1),
    onmessage: undefined as ((event: MessageEvent) => void) | undefined
  }
  scope.self = worker
  scope.MediaStreamTrackProcessor = class {
    readonly readable = new ReadableStream({ start: (controller) => controller.close() })

    constructor({ track }: { track: unknown }) {
      processed.push(track)
    }
  }
  await import('./videoEncoder')
  onmessage = worker.onmessage!
})

test.afterAll(() => {
  for (const [name, descriptor] of originals) {
    if (descriptor) {
      Object.defineProperty(globalThis, name, descriptor)
    } else {
      Reflect.deleteProperty(globalThis, name)
    }
  }
})

test('a transferred track is read in the worker and stopped at stop', async () => {
  // Arrange: what a page without MediaStreamTrackProcessor posts
  let stopped = false
  const track = { stop: () => (stopped = true) }

  // Act
  onmessage({ data: { type: 'videoTrack', track } } as unknown as MessageEvent)
  await settle()
  onmessage({ data: { type: 'stop' } } as unknown as MessageEvent)

  // Assert
  expect(processed).toEqual([track])
  expect(stopped).toBe(true)
  expect(closes).toBe(1)
})

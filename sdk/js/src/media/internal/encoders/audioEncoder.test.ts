import { expect, test } from '@playwright/test'
import { settle } from '../../../testing/settle'
import type { PcmBatch } from './pcmCapture'

const GLOBALS = ['self', 'AudioData', 'AudioEncoder'] as const

const originals = new Map<string, PropertyDescriptor | undefined>()
const posted: { type: string; input?: unknown }[] = []
const encoded: AudioDataInit[] = []
let onmessage: (event: MessageEvent) => void

test.beforeAll(async () => {
  for (const name of GLOBALS) {
    originals.set(name, Object.getOwnPropertyDescriptor(globalThis, name))
  }
  const scope = globalThis as Record<string, unknown>
  const worker = {
    postMessage: (message: { type: string }) => posted.push(message),
    onmessage: undefined as ((event: MessageEvent) => void) | undefined
  }
  scope.self = worker
  scope.AudioData = class {
    constructor(init: AudioDataInit) {
      Object.assign(this, init)
    }

    copyTo(destination: Float32Array): void {
      destination.set((this as unknown as AudioDataInit).data as Float32Array)
    }

    close(): void {}
  }
  scope.AudioEncoder = class {
    static async isConfigSupported() {
      return { supported: true }
    }

    state = 'unconfigured'

    configure(): void {
      this.state = 'configured'
    }

    encode(audio: AudioDataInit): void {
      encoded.push(audio)
    }
  }
  await import('./audioEncoder')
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

test('the PCM of a capture port is encoded when no audio stream is sent', async () => {
  // Arrange: what a page without MediaStreamTrackProcessor posts
  const port = { onmessage: null as ((event: { data: PcmBatch }) => void) | null }
  onmessage({ data: { audioPort: port, skipSilence: false } } as unknown as MessageEvent)

  // Act
  port.onmessage!({
    data: {
      timestampMicros: 10_000,
      sampleRate: 44_100,
      numberOfChannels: 1,
      numberOfFrames: 2,
      data: new Float32Array([0.5, -0.5])
    }
  })
  await settle()

  // Assert
  expect(encoded).toMatchObject([
    { format: 'f32-planar', sampleRate: 44_100, numberOfChannels: 1, numberOfFrames: 2, timestamp: 10_000 }
  ])
  expect(posted).toContainEqual(expect.objectContaining({ type: 'input' }))
})

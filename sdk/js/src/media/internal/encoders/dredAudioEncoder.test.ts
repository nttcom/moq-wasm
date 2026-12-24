import { expect, test } from '@playwright/test'
import { readTestFile } from '../../../testing/readTestFile'
import { instantiateOpus, OPUS_SAMPLE_RATE } from '../opusDred'
import type { PcmBatch } from './pcmCapture'

type Posted = { type: string; captureTimestampMicros?: number }
type Handler = (event: MessageEvent<PcmBatch>) => void

class FakePort {
  private handler: Handler | null = null
  private readonly queued: PcmBatch[] = []
  closes = 0

  get onmessage(): Handler | null {
    return this.handler
  }

  set onmessage(handler: Handler | null) {
    this.handler = handler
    if (handler) {
      for (const batch of this.queued.splice(0)) {
        handler({ data: batch } as unknown as MessageEvent<PcmBatch>)
      }
    }
  }

  close(): void {
    this.closes += 1
  }

  post(batch: PcmBatch): void {
    if (this.handler) {
      this.handler({ data: batch } as unknown as MessageEvent<PcmBatch>)
    } else {
      this.queued.push(batch)
    }
  }
}

const scope = globalThis as Record<string, unknown>
const originals = new Map<string, PropertyDescriptor | undefined>()
let posted: Posted[] = []
let worker: typeof import('./dredAudioEncoder') | undefined

test.beforeAll(async () => {
  for (const name of ['self', 'EncodedAudioChunk']) {
    originals.set(name, Object.getOwnPropertyDescriptor(globalThis, name))
  }
  scope.self = {
    postMessage: (message: Posted) => posted.push(message)
  }
  scope.EncodedAudioChunk = class {
    readonly timestamp: number

    constructor(init: EncodedAudioChunkInit) {
      this.timestamp = init.timestamp
    }
  }
  worker = await import('./dredAudioEncoder')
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

test.beforeEach(() => {
  posted = []
})

async function loadOpusEncoder() {
  return instantiateOpus<never>(await readTestFile(new URL('../../../../opus/opus_dred_encoder.wasm', import.meta.url)))
}

function pcmBatch(timestampMicros: number, frames = 960): PcmBatch {
  return {
    timestampMicros,
    sampleRate: OPUS_SAMPLE_RATE,
    numberOfChannels: 1,
    numberOfFrames: frames,
    data: Float32Array.from({ length: frames }, (_, index) => 0.1 * Math.sin(index / 10))
  }
}

test('batches during the module load are dropped, so the first frame is captured from a live batch', async () => {
  // Arrange: a worker whose libopus module has not loaded yet
  const port = new FakePort()
  const loading = Promise.withResolvers<never>()
  let nowMicros = 1_000_000
  const started = worker!.encodeDredAudioPort(
    port as unknown as MessagePort,
    () => loading.promise,
    () => nowMicros
  )

  // Act: a batch arrives while loading; then the load finishes and a live batch arrives
  port.post(pcmBatch(1_000_000))
  nowMicros = 2_000_000
  loading.resolve(await loadOpusEncoder())
  await started
  nowMicros = 3_000_000
  port.post(pcmBatch(2_000_000))

  // Assert: only the live batch is encoded, stamped at its arrival
  const chunks = posted.filter((message) => message.type === 'chunk')
  expect(chunks).toHaveLength(1)
  expect(chunks[0].captureTimestampMicros).toBe(3_000_000)
})

test('a failed module load posts configError and closes the port', async () => {
  // Arrange
  const port = new FakePort()

  // Act
  await worker!.encodeDredAudioPort(
    port as unknown as MessagePort,
    () => Promise.reject(new Error('fetch failed')),
    () => 0
  )

  // Assert
  expect(posted.map((message) => message.type)).toContain('configError')
  expect(port.closes).toBe(1)
  expect(port.onmessage).toBeNull()
})

test('a capture at another sample rate posts configError and closes the port', async () => {
  // Arrange
  const port = new FakePort()
  const opus = await loadOpusEncoder()
  await worker!.encodeDredAudioPort(
    port as unknown as MessagePort,
    async () => opus,
    () => 0
  )

  // Act
  port.post({ ...pcmBatch(0, 480), sampleRate: 44_100 })

  // Assert
  expect(posted.map((message) => message.type)).toContain('configError')
  expect(port.closes).toBe(1)
  expect(port.onmessage).toBeNull()
})

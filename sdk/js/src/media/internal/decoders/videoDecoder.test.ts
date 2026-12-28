import { expect, test } from '@playwright/test'
import { loadWorkerModule, type WorkerModule } from '../../../testing/workerModule'
import { FakeMediaEnvironment } from '../../player/testing/fakeMediaEnvironment'

const HOLD_MS = 100
const CAPTURE_MICROS = 1_765_000_000_000_000

async function settled(): Promise<void> {
  for (let turn = 0; turn < 10; turn += 1) {
    await Promise.resolve()
  }
}

async function startVideoDecoder(label: string): Promise<WorkerModule & { decodedTimestamps(): number[] }> {
  const decodedTimestamps: number[] = []
  const VideoDecoder = class {
    readonly state = 'configured'
    readonly decodeQueueSize = 0
    static async isConfigSupported() {
      return { supported: true, config: {} }
    }
    configure() {}
    decode(chunk: { timestamp: number }) {
      decodedTimestamps.push(chunk.timestamp)
    }
    close() {}
  }
  const EncodedVideoChunk = class {
    constructor(init: unknown) {
      Object.assign(this, init)
    }
  }
  const worker = await loadWorkerModule(new URL('./videoDecoder.ts', import.meta.url), label, {
    VideoDecoder,
    EncodedVideoChunk
  })
  return { ...worker, decodedTimestamps: () => decodedTimestamps }
}

test('an idle video decoder leaves no timer pending and decodes an entry pushed later', async () => {
  // Arrange
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  const worker = await startVideoDecoder('idle')
  try {
    // Assert: loading the decoder leaves no timer pending
    expect(environment.pendingTimers).toBe(0)
    worker.send({ type: 'config', holdMs: HOLD_MS, releaseMarginMs: 0 })
    worker.send({ type: 'catalog', codec: 'avc1.42001f' })

    // Act
    worker.send({
      type: 'object',
      groupId: 1n,
      codec: 'avc1.42001f',
      subgroupStreamObject: {
        subgroupId: 0,
        objectId: 0n,
        objectPayloadLength: 1,
        objectPayload: new Uint8Array([1]),
        locHeader: [{ id: 0x10, value: { varint: CAPTURE_MICROS } }]
      }
    })
    environment.advanceTo(environment.nowMs + HOLD_MS)
    await settled()

    // Assert: the later entry is decoded and no timer stays behind
    expect(worker.decodedTimestamps()).toEqual([CAPTURE_MICROS])
    expect(environment.pendingTimers).toBe(0)
  } finally {
    worker.restore()
    environment.uninstall()
  }
})

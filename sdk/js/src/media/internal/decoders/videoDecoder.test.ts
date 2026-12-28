import { expect, test } from '@playwright/test'
import { loadWorkerModule, type WorkerModule } from '../../../testing/workerModule'
import { FakeMediaEnvironment } from '../../player/testing/fakeMediaEnvironment'

const HOLD_MS = 100
const FRAME_INTERVAL_MS = 1_000
const CAPTURE_MICROS = 1_765_000_000_000_000

class FakeVideoDecoder {
  static instance: FakeVideoDecoder
  static async isConfigSupported() {
    return { supported: true, config: {} }
  }
  state = 'unconfigured'
  queue: { timestamp: number }[] = []
  readonly decodedTimestamps: number[] = []
  resets = 0

  constructor(private readonly init: { output(frame: unknown): void }) {
    FakeVideoDecoder.instance = this
  }

  get decodeQueueSize(): number {
    return this.queue.length
  }

  configure(): void {
    this.state = 'configured'
  }

  reset(): void {
    this.state = 'unconfigured'
    this.queue = []
    this.resets += 1
  }

  decode(chunk: { timestamp: number }): void {
    expect(this.state).toBe('configured')
    this.decodedTimestamps.push(chunk.timestamp)
    this.queue.push(chunk)
  }

  outputQueue(): void {
    for (const { timestamp } of this.queue.splice(0)) {
      this.init.output({ timestamp, close() {} })
    }
  }

  close(): void {}
}

async function settled(): Promise<void> {
  for (let turn = 0; turn < 10; turn += 1) {
    await Promise.resolve()
  }
}

function startVideoDecoder(label: string): Promise<WorkerModule> {
  const EncodedVideoChunk = class {
    constructor(init: unknown) {
      Object.assign(this, init)
    }
  }
  return loadWorkerModule(new URL('./videoDecoder.ts', import.meta.url), label, {
    VideoDecoder: FakeVideoDecoder,
    EncodedVideoChunk
  })
}

function sendObject(worker: WorkerModule, groupId: bigint, objectId: bigint, captureMicros: number): void {
  worker.send({
    type: 'object',
    groupId,
    codec: 'avc1.42001f',
    subgroupStreamObject: {
      subgroupId: 0,
      objectId,
      objectPayloadLength: 1,
      objectPayload: new Uint8Array([1]),
      locHeader: [{ id: 0x10, value: { varint: captureMicros } }]
    }
  })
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
    sendObject(worker, 1n, 0n, CAPTURE_MICROS)
    environment.advanceTo(environment.nowMs + HOLD_MS)
    await settled()

    // Assert: the later entry is decoded and no timer stays behind
    expect(FakeVideoDecoder.instance.decodedTimestamps).toEqual([CAPTURE_MICROS])
    expect(environment.pendingTimers).toBe(0)
  } finally {
    worker.restore()
    environment.uninstall()
  }
})

test('held objects released together all reach a decoder whose queue is already long', async () => {
  // Arrange: a decoder that outputs nothing holds 20 objects
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  const worker = await startVideoDecoder('burst')
  const receive = async (firstObjectId: number, objects: number) => {
    for (let objectId = firstObjectId; objectId < firstObjectId + objects; objectId += 1) {
      sendObject(worker, 1n, BigInt(objectId), CAPTURE_MICROS + objectId)
    }
    environment.advanceTo(environment.nowMs + HOLD_MS)
    await settled()
  }
  try {
    worker.send({ type: 'config', holdMs: HOLD_MS, releaseMarginMs: 0 })
    worker.send({ type: 'catalog', codec: 'avc1.42001f' })
    await receive(0, 1)
    await receive(1, 19)

    // Act
    await receive(20, 20)

    // Assert
    expect(FakeVideoDecoder.instance.decodeQueueSize).toBe(40)
  } finally {
    worker.restore()
    environment.uninstall()
  }
})

type StuckDecoder = {
  decoder: FakeVideoDecoder
  /// Receives a whole group, one object every `FRAME_INTERVAL_MS`.
  receiveGroup(groupId: bigint, objects: number): Promise<void>
  posted(type: string): unknown[]
}

/// A worker that already received group 1 of `objects` objects and decoded none of them.
async function withStuckDecoder(
  label: string,
  objects: number,
  run: (stuck: StuckDecoder) => Promise<void>
): Promise<void> {
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  const worker = await startVideoDecoder(label)
  try {
    worker.send({ type: 'catalog', codec: 'avc1.42001f' })
    let received = 0
    const receiveGroup = async (groupId: bigint, objects: number) => {
      for (let objectId = 0; objectId < objects; objectId += 1) {
        environment.advanceTo(environment.nowMs + FRAME_INTERVAL_MS)
        received += 1
        sendObject(worker, groupId, BigInt(objectId), CAPTURE_MICROS + received)
        await settled()
      }
    }
    await receiveGroup(1n, objects)
    await run({
      decoder: FakeVideoDecoder.instance,
      receiveGroup,
      posted: (type) => worker.messages.filter((message) => message.type === type)
    })
  } finally {
    worker.restore()
    environment.uninstall()
  }
}

test('a backlog above 5 s asks for one key frame and keeps decoding until it comes', async () => {
  // Act: 10 s of video queued
  await withStuckDecoder('request', 11, async ({ decoder, posted }) => {
    // Assert
    expect(posted('keyFrameNeeded')).toEqual([{ type: 'keyFrameNeeded', groupId: 1n }])
    expect(decoder.decodeQueueSize).toBe(11)
    expect(decoder.resets).toBe(0)
  })
})

test('the next key frame drops the backlog and is itself shown with its ids', async () => {
  // Arrange
  await withStuckDecoder('cut', 8, async ({ decoder, receiveGroup, posted }) => {
    // Act
    await receiveGroup(2n, 1)
    decoder.outputQueue()

    // Assert
    expect(decoder.resets).toBe(1)
    expect(posted('backlogDropped')).toEqual([{ type: 'backlogDropped', frames: 8 }])
    expect(posted('frame')).toMatchObject([{ groupId: 2n, objectId: 0n }])
  })
})

test('a new backlog after a cut asks again', async () => {
  // Arrange
  await withStuckDecoder('again', 8, async ({ receiveGroup, posted }) => {
    // Act
    await receiveGroup(2n, 8)

    // Assert
    expect(posted('keyFrameNeeded')).toMatchObject([{ groupId: 1n }, { groupId: 2n }])
  })
})

test('a key frame drops nothing once the decoder caught up after the request', async () => {
  // Arrange
  await withStuckDecoder('recovered', 8, async ({ decoder, receiveGroup, posted }) => {
    decoder.outputQueue()

    // Act
    await receiveGroup(2n, 1)

    // Assert
    expect(posted('keyFrameNeeded')).toHaveLength(1)
    expect(decoder.resets).toBe(0)
  })
})

test('a key frame leaves a backlog below 5 s alone', async () => {
  // Arrange
  await withStuckDecoder('small', 4, async ({ decoder, receiveGroup, posted }) => {
    // Act
    await receiveGroup(2n, 1)

    // Assert
    expect(posted('keyFrameNeeded')).toHaveLength(0)
    expect(decoder.resets).toBe(0)
  })
})

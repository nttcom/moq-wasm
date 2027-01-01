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
  for (let turn = 0; turn < 200; turn += 1) {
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
  /// Receives `objects` objects of a group, one every `FRAME_INTERVAL_MS`.
  receiveGroup(groupId: bigint, objects: number, firstObjectId?: number): Promise<void>
  posted(type: string): unknown[]
  selectTrack(): void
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
    const selectTrack = () => worker.send({ type: 'catalog', codec: 'avc1.42001f' })
    selectTrack()
    let received = 0
    const receiveGroup = async (groupId: bigint, objects: number, firstObjectId = 0) => {
      for (let objectId = firstObjectId; objectId < firstObjectId + objects; objectId += 1) {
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
      posted: (type) => worker.messages.filter((message) => message.type === type),
      selectTrack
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

test('the decode lag is posted while the queue grows and one 0 once it clears', async () => {
  // Arrange
  await withStuckDecoder('lag', 3, async ({ decoder, receiveGroup, posted }) => {
    // Act
    for (const groupId of [2n, 3n]) {
      decoder.outputQueue()
      await receiveGroup(groupId, 1)
    }

    // Assert
    expect(posted('decodeLag')).toEqual([
      { type: 'decodeLag', lagMs: 1_000, queued: 2 },
      { type: 'decodeLag', lagMs: 2_000, queued: 3 },
      { type: 'decodeLag', lagMs: 0, queued: 1 }
    ])
  })
})

test('a decoder that keeps up posts no decode lag', async () => {
  // Arrange
  await withStuckDecoder('healthy', 1, async ({ decoder, receiveGroup, posted }) => {
    // Act
    for (const groupId of [2n, 3n]) {
      decoder.outputQueue()
      await receiveGroup(groupId, 1)
    }

    // Assert
    expect(posted('decodeLag')).toEqual([])
  })
})

test('the first key frame after another rendition is selected drops a backlog of 2 s', async () => {
  // Arrange
  await withStuckDecoder('selected', 3, async ({ decoder, receiveGroup, selectTrack }) => {
    selectTrack()

    // Act
    await receiveGroup(2n, 1)

    // Assert
    expect(decoder.resets).toBe(1)
  })
})

test('a catalog update in the middle of a group leaves a backlog above 5 s asking for a key frame', async () => {
  // Arrange
  await withStuckDecoder('updated', 3, async ({ receiveGroup, selectTrack, posted }) => {
    selectTrack()

    // Act: 6 more deltas of the same group
    await receiveGroup(1n, 6, 3)

    // Assert
    expect(posted('keyFrameNeeded')).toEqual([{ type: 'keyFrameNeeded', groupId: 1n }])
  })
})

test('a held object whose decode fails is logged', async () => {
  // Arrange
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  const worker = await startVideoDecoder('held-failure')
  const decode = FakeVideoDecoder.prototype.decode
  FakeVideoDecoder.prototype.decode = () => {
    throw new Error('broken')
  }
  try {
    worker.send({ type: 'config', holdMs: HOLD_MS, releaseMarginMs: 0 })
    worker.send({ type: 'catalog', codec: 'avc1.42001f' })

    // Act
    sendObject(worker, 1n, 0n, CAPTURE_MICROS)
    environment.advanceTo(environment.nowMs + HOLD_MS)
    await settled()

    // Assert
    expect(worker.messages).toContainEqual(expect.objectContaining({ level: 'error', message: 'decode failed' }))
  } finally {
    FakeVideoDecoder.prototype.decode = decode
    worker.restore()
    environment.uninstall()
  }
})

/// Holds every `isConfigSupported` until the returned function is called, as a
/// real decoder does while it looks for a codec.
function delayConfigSupport(): () => void {
  const answers: (() => void)[] = []
  const original = FakeVideoDecoder.isConfigSupported
  FakeVideoDecoder.isConfigSupported = () =>
    new Promise((resolve) => answers.push(() => resolve({ supported: true, config: {} })))
  return () => {
    FakeVideoDecoder.isConfigSupported = original
    answers.splice(0).forEach((answer) => answer())
  }
}

test('delta frames released while the decoder starts are decoded after the key frame', async () => {
  // Arrange
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  const worker = await startVideoDecoder('starting')
  const supportConfig = delayConfigSupport()
  const captures = [0, 1, 2, 3, 4].map((index) => CAPTURE_MICROS + index)
  try {
    worker.send({ type: 'config', holdMs: HOLD_MS, releaseMarginMs: 0 })
    worker.send({ type: 'catalog', codec: 'avc1.42001f' })
    for (const [objectId, capture] of captures.slice(0, 4).entries()) {
      sendObject(worker, 1n, BigInt(objectId), capture)
    }
    environment.advanceTo(environment.nowMs + HOLD_MS + 1)
    await settled()

    // Act
    supportConfig()
    await settled()
    sendObject(worker, 1n, 4n, captures[4])
    environment.advanceTo(environment.nowMs + HOLD_MS + 1)
    await settled()

    // Assert
    expect(FakeVideoDecoder.instance.decodedTimestamps).toEqual(captures)
  } finally {
    supportConfig()
    worker.restore()
    environment.uninstall()
  }
})

test('a held key frame decoded after the hold is dropped leaves the next track playable', async () => {
  // Arrange: the key frame of group 5 is still held when the player stops holding
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  const worker = await startVideoDecoder('drained')
  const supportConfig = delayConfigSupport()
  try {
    worker.send({ type: 'config', holdMs: HOLD_MS, releaseMarginMs: 0 })
    worker.send({ type: 'catalog', codec: 'avc1.42001f' })
    sendObject(worker, 5n, 0n, CAPTURE_MICROS)
    await settled()

    // Act: another track, whose groups start lower
    worker.send({ type: 'config', holdMs: 0, releaseMarginMs: 0 })
    worker.send({ type: 'catalog', codec: 'avc1.42001f' })
    sendObject(worker, 1n, 0n, CAPTURE_MICROS + 1)
    supportConfig()
    await settled()

    // Assert
    expect(FakeVideoDecoder.instance.decodedTimestamps).toEqual([CAPTURE_MICROS, CAPTURE_MICROS + 1])
  } finally {
    supportConfig()
    worker.restore()
    environment.uninstall()
  }
})

import { expect, test } from '@playwright/test'
import { readTestFile } from '../../../testing/readTestFile'
import { loadWorkerModule } from '../../../testing/workerModule'
import { DredEncoder, instantiateOpus, loadDredDecoderModule } from '../opusDred'

const FRAME_SAMPLES = 960
const T0 = 1_766_000_000_000_000

class RecordedAudioData {
  readonly timestamp: number

  constructor(init: AudioDataInit & { timestamp: number }) {
    this.timestamp = init.timestamp
  }
}

const pcm = Float32Array.from({ length: FRAME_SAMPLES }, (_, index) => Math.sin(index / 10) * 0.1)

async function encodedPackets(count: number): Promise<Uint8Array[]> {
  const opus = await instantiateOpus<never>(
    await readTestFile(new URL('../../../../opus/opus_dred_encoder.wasm', import.meta.url))
  )
  const encoder = new DredEncoder(opus, 1, { bitrate: 64_000, dredDurationMs: 100, packetLossPercent: 20 })
  const packets = Array.from({ length: count }, () => encoder.encode(pcm))
  encoder.close()
  return packets
}

async function decoderWasm(): Promise<ArrayBuffer> {
  return (await readTestFile(new URL('../../../../opus/opus_dred_decoder.wasm', import.meta.url))).buffer
}

type AudioWorker = {
  send(message: unknown): void
  audioDataTimestamps(): number[]
  restore(): void
}

async function startAudioWorker(label: string, fetchImpl: (url: URL) => Promise<Response>): Promise<AudioWorker> {
  const worker = await loadWorkerModule(new URL('./audioDecoder.ts', import.meta.url), label, {
    AudioData: RecordedAudioData,
    fetch: async (input: RequestInfo | URL) => fetchImpl(new URL(String(input)))
  })
  return {
    send: worker.send,
    restore: worker.restore,
    audioDataTimestamps: () =>
      worker.messages
        .filter((message) => message.type === 'audioData')
        .map((message) => message.captureTimestampMicros!)
  }
}

const catalogMessage = () => ({
  type: 'catalog' as const,
  codec: 'opus',
  sampleRate: 48_000,
  channels: 1,
  datagram: false,
  dred: true
})

function objectMessage(packet: Uint8Array, captureMicros: number) {
  return {
    type: 'object' as const,
    groupId: 0n,
    codec: 'opus',
    subgroupStreamObject: {
      subgroupId: 0,
      objectId: 0n,
      objectPayloadLength: packet.length,
      objectPayload: packet,
      locHeader: [{ id: 0x10, value: { varint: captureMicros } }]
    }
  }
}

test('a failed DRED decoder load is retried on the next catalog message', async () => {
  // Arrange: the first load fails and the next one succeeds
  const [packet] = await encodedPackets(1)
  const wasm = await decoderWasm()
  let fetchCount = 0
  const worker = await startAudioWorker('retry', async () => {
    fetchCount += 1
    return fetchCount === 1
      ? ({ ok: false, status: 503 } as Response)
      : ({ ok: true, arrayBuffer: async () => wasm } as Response)
  })
  try {
    worker.send(catalogMessage())
    await loadDredDecoderModule().catch(() => {})

    // Act: the same track's catalog arrives again after the failed load
    worker.send(catalogMessage())
    await loadDredDecoderModule()
    worker.send(objectMessage(packet, T0))

    // Assert: the retry loaded libopus and decoded the packet
    expect(fetchCount).toBe(2)
    expect(worker.audioDataTimestamps()).toEqual([T0])
  } finally {
    worker.restore()
  }
})

test('a catalog message resets the DRED playout clock for the next track', async () => {
  // Arrange: a DRED track whose clock is far ahead of the track in the next catalog
  const [first, next] = await encodedPackets(2)
  const wasm = await decoderWasm()
  const worker = await startAudioWorker('reset', async () => ({ ok: true, arrayBuffer: async () => wasm }) as Response)
  try {
    worker.send(catalogMessage())
    await loadDredDecoderModule()
    worker.send(objectMessage(first, T0 + 1_000_000))

    // Act: a catalog for the same channel count starts a track whose clock is behind
    worker.send(catalogMessage())
    await loadDredDecoderModule()
    worker.send(objectMessage(next, T0))

    // Assert: the packet from the new track plays instead of being dropped as late
    expect(worker.audioDataTimestamps()).toEqual([T0 + 1_000_000, T0])
  } finally {
    worker.restore()
  }
})

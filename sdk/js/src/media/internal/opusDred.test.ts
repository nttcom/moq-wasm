import { expect, test } from '@playwright/test'
import { readTestFile } from '../../testing/readTestFile'
import { DredDecoder, DredEncoder, type DredEncoderOptions, OPUS_SAMPLE_RATE, instantiateOpus } from './opusDred'

const FRAME = 960
const OPTIONS: DredEncoderOptions = { bitrate: 64_000, dredDurationMs: 100, packetLossPercent: 20 }

const opusModule = async (kind: 'encoder' | 'decoder') =>
  instantiateOpus<never>(await readTestFile(new URL(`../../../opus/opus_dred_${kind}.wasm`, import.meta.url)))

/// A voiced sound: harmonics of a gliding pitch under a syllable-rate envelope.
function voice(frames: number): Float32Array[] {
  let phase = 0
  return Array.from({ length: frames }, (_, frame) =>
    Float32Array.from({ length: FRAME }, (_, index) => {
      const t = (frame * FRAME + index) / OPUS_SAMPLE_RATE
      phase += (2 * Math.PI * (140 + 30 * Math.sin(2 * Math.PI * 0.7 * t))) / OPUS_SAMPLE_RATE
      const envelope = 0.3 + 0.2 * Math.sin(2 * Math.PI * 4 * t)
      return envelope * (Math.sin(phase) + 0.5 * Math.sin(2 * phase) + 0.25 * Math.sin(3 * phase))
    })
  )
}

async function encoded(options: DredEncoderOptions, frames: number): Promise<Uint8Array[]> {
  const encoder = new DredEncoder(await opusModule('encoder'), 1, options)
  const packets = voice(frames).map((pcm) => encoder.encode(pcm))
  encoder.close()
  return packets
}

test('a packet carries DRED that recovers the frames lost before it', async () => {
  // Arrange: one second of voice; the decoder has decoded up to frame 46 and lost 47 and 48
  const packets = await encoded(OPTIONS, 50)
  const decoder = new DredDecoder(await opusModule('decoder'), 1)
  for (const packet of packets.slice(0, 47)) {
    decoder.decode(packet)
  }

  // Act
  const reach = decoder.parse(packets[49])
  const lost = [decoder.recover(2 * FRAME, FRAME), decoder.recover(FRAME, FRAME)]
  const next = decoder.decode(packets[49])

  // Assert
  expect(reach).toBeGreaterThanOrEqual(2 * FRAME)
  for (const frame of [...lost, next]) {
    expect(frame).toHaveLength(FRAME)
    expect(frame.some((sample) => Math.abs(sample) > 0.01)).toBe(true)
  }
  decoder.close()
})

test('packets carry no DRED when the encoder plans for no loss', async () => {
  // Arrange
  const packets = await encoded({ ...OPTIONS, packetLossPercent: 0 }, 50)
  const decoder = new DredDecoder(await opusModule('decoder'), 1)

  // Act
  const reach = decoder.parse(packets[49])

  // Assert
  expect(reach).toBe(0)
  decoder.close()
})

test('a packet carries LBRR, and decodeFec returns the frame before it', async () => {
  // Arrange: one second of voice, and the decoder primed up to the frame before a packet with LBRR
  const packets = await encoded(OPTIONS, 50)
  const decoder = new DredDecoder(await opusModule('decoder'), 1)
  const withLbrr = packets.findIndex((packet, index) => index > 1 && decoder.hasLbrr(packet))
  expect(withLbrr).toBeGreaterThan(1)
  for (const packet of packets.slice(0, withLbrr - 1)) {
    decoder.decode(packet)
  }

  // Act
  const hasLbrr = decoder.hasLbrr(packets[withLbrr])
  const frame = decoder.decodeFec(packets[withLbrr], FRAME)

  // Assert
  expect(hasLbrr).toBe(true)
  expect(frame).toHaveLength(FRAME)
  expect(frame.some((sample) => Math.abs(sample) > 0.01)).toBe(true)
  decoder.close()
})

test('a packet decodes to its frame size, and concealment fills a frame of any size', async () => {
  // Arrange
  const [packet] = await encoded(OPTIONS, 1)
  const decoder = new DredDecoder(await opusModule('decoder'), 2)

  // Act
  const samples = decoder.packetSamples(packet)
  const decoded = decoder.decode(packet)
  const concealed = decoder.conceal(FRAME / 2)

  // Assert: a mono packet decodes to both channels
  expect(samples).toBe(FRAME)
  expect(decoded).toHaveLength(2 * FRAME)
  expect(concealed).toHaveLength(FRAME)
  decoder.close()
})

test('a malformed packet throws instead of decoding', async () => {
  // Arrange
  const decoder = new DredDecoder(await opusModule('decoder'), 1)

  // Act / Assert
  expect(() => decoder.decode(Uint8Array.of(0xff))).toThrow(/opus_decode_float failed/)
  decoder.close()
})

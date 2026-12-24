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

test('frame sizes outside the PCM buffer are rejected before libopus touches it', async () => {
  // Arrange
  const [packet] = await encoded(OPTIONS, 1)
  const decoder = new DredDecoder(await opusModule('decoder'), 1)
  const calls = [
    () => decoder.decodeFec(packet, 0),
    () => decoder.decodeFec(packet, 5_761),
    () => decoder.conceal(0),
    () => decoder.conceal(5_761),
    () => decoder.recover(0, 0),
    () => decoder.recover(0, 5_761)
  ]

  // Act / Assert
  for (const call of calls) {
    expect(call).toThrow(RangeError)
  }
  decoder.close()
})

test('closing a DredEncoder twice frees it once and later calls throw', () => {
  // Arrange: a fake libopus module that records its calls
  const calls: string[] = []
  let nextPointer = 0
  const opus = {
    memory: new WebAssembly.Memory({ initial: 1 }),
    _initialize() {},
    malloc: () => ++nextPointer,
    free: (pointer: number) => calls.push(`free:${pointer}`),
    dred_encoder_create: () => 7,
    dred_encoder_destroy: (encoder: number) => calls.push(`destroy:${encoder}`),
    dred_encoder_encode: () => {
      calls.push('encode')
      return 0
    }
  }
  const encoder = new DredEncoder(opus as unknown as never, 1, OPTIONS)

  // Act
  encoder.close()
  encoder.close()

  // Assert: destroy and free run once, and encoding after close throws before touching libopus
  expect(calls).toEqual(['destroy:7', 'free:1', 'free:2'])
  expect(() => encoder.encode(new Float32Array(960))).toThrow(/closed/)
  expect(calls).toEqual(['destroy:7', 'free:1', 'free:2'])
})

test('closing a DredDecoder twice frees it once and later calls throw', () => {
  // Arrange: a fake libopus module that records its calls
  const calls: string[] = []
  let nextPointer = 0
  const record = (name: string) => {
    calls.push(name)
    return 0
  }
  const opus = {
    memory: new WebAssembly.Memory({ initial: 1 }),
    _initialize() {},
    malloc: () => ++nextPointer,
    free: (pointer: number) => calls.push(`free:${pointer}`),
    dred_decoder_create: () => 7,
    dred_decoder_destroy: (decoder: number) => calls.push(`destroy:${decoder}`),
    dred_packet_samples: () => record('packetSamples'),
    dred_packet_has_lbrr: () => record('hasLbrr'),
    dred_decoder_decode: () => record('decode'),
    dred_decoder_decode_fec: () => record('decodeFec'),
    dred_decoder_conceal: () => record('conceal'),
    dred_decoder_parse: () => record('parse'),
    dred_decoder_recover: () => record('recover')
  }
  const decoder = new DredDecoder(opus as unknown as never, 1)
  const packet = Uint8Array.of(0)

  // Act
  decoder.close()
  decoder.close()

  // Assert: destroy and free run once, and every decode call after close throws before touching libopus
  expect(calls).toEqual(['destroy:7', 'free:1', 'free:2'])
  expect(() => decoder.packetSamples(packet)).toThrow(/closed/)
  expect(() => decoder.decode(packet)).toThrow(/closed/)
  expect(() => decoder.hasLbrr(packet)).toThrow(/closed/)
  expect(() => decoder.decodeFec(packet, 960)).toThrow(/closed/)
  expect(() => decoder.conceal(960)).toThrow(/closed/)
  expect(() => decoder.parse(packet)).toThrow(/closed/)
  expect(() => decoder.recover(0, 960)).toThrow(/closed/)
  expect(calls).toEqual(['destroy:7', 'free:1', 'free:2'])
})

test('a failed allocation throws instead of using a null pointer', () => {
  // Arrange: fake libopus modules whose malloc fails
  const destroyed: string[] = []
  const encoderOpus = {
    memory: new WebAssembly.Memory({ initial: 1 }),
    _initialize() {},
    malloc: () => 0,
    free: () => {},
    dred_encoder_create: () => 7,
    dred_encoder_destroy: (encoder: number) => destroyed.push(`encoder:${encoder}`)
  }
  const decoderOpus = {
    memory: new WebAssembly.Memory({ initial: 1 }),
    _initialize() {},
    malloc: () => 0,
    free: () => {},
    dred_decoder_create: () => 7,
    dred_decoder_destroy: (decoder: number) => destroyed.push(`decoder:${decoder}`)
  }

  // Act / Assert: the allocation error propagates and the created encoder or decoder is destroyed
  expect(() => new DredEncoder(encoderOpus as unknown as never, 1, OPTIONS)).toThrow(/malloc/)
  expect(() => new DredDecoder(decoderOpus as unknown as never, 1)).toThrow(/malloc/)
  expect(destroyed).toEqual(['encoder:7', 'decoder:7'])
})

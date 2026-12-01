import { expect, test } from '@playwright/test'
import { alawToAudioData, isPcmAlawCodec } from './alaw'

const ALL_CODES = Array.from({ length: 256 }, (_, code) => code)
/// G.711 sends the sign bit (1 for positive), then 3 segment bits and 4 step
/// bits, with the even bits inverted on the line.
const EVEN_BITS = 0x55
const SIGN_BIT = 0x80

class RecordedAudioData {
  constructor(readonly init: AudioDataInit) {}

  get samples(): Int16Array {
    const data = this.init.data as Uint8Array
    return new Int16Array(data.buffer, data.byteOffset, data.byteLength / Int16Array.BYTES_PER_ELEMENT)
  }
}

let originalAudioData: PropertyDescriptor | undefined

test.beforeEach(() => {
  originalAudioData = Object.getOwnPropertyDescriptor(globalThis, 'AudioData')
  Object.defineProperty(globalThis, 'AudioData', { value: RecordedAudioData, configurable: true, writable: true })
})

test.afterEach(() => {
  if (originalAudioData) {
    Object.defineProperty(globalThis, 'AudioData', originalAudioData)
  } else {
    Reflect.deleteProperty(globalThis, 'AudioData')
  }
})

function converted(payload: number[], channels = 1, sampleRate = 8_000, timestamp = 0): RecordedAudioData | undefined {
  return alawToAudioData(new Uint8Array(payload), sampleRate, channels, timestamp) as unknown as
    RecordedAudioData | undefined
}

function decoded(codes: number[]): number[] {
  return [...converted(codes)!.samples]
}

function positiveCode(magnitudeIndex: number): number {
  return (SIGN_BIT | magnitudeIndex) ^ EVEN_BITS
}

test('A-law codes decode to the G.711 levels scaled to 16-bit PCM', () => {
  // Arrange: the smallest and largest positive and negative levels, G.711 decoder outputs 1 and 4032 times 8
  const codes = [0xd5, 0x55, 0xaa, 0x2a]

  // Act
  const samples = decoded(codes)

  // Assert
  expect(samples).toEqual([8, -8, 32_256, -32_256])
})

test('each A-law segment decodes to the G.711 levels of its first and last step', () => {
  // Arrange: 13-bit G.711 decoder outputs
  const levels = [1, 31, 33, 63, 66, 126, 132, 252, 264, 504, 528, 1_008, 1_056, 2_016, 2_112, 4_032]
  const codes = levels.map((_, index) => positiveCode(Math.floor(index / 2) * 16 + (index % 2) * 15))

  // Act
  const samples = decoded(codes)

  // Assert
  expect(samples).toEqual(levels.map((level) => level * 8))
})

test('the 256 A-law codes decode to 256 distinct levels, and flipping the sign bit negates each', () => {
  // Arrange
  const flipped = ALL_CODES.map((code) => code ^ SIGN_BIT)

  // Act
  const samples = decoded(ALL_CODES)
  const flippedSamples = decoded(flipped)

  // Assert: A-law has no zero level, so no code is its own negation
  expect(new Set(samples).size).toBe(256)
  expect(flippedSamples).toEqual(samples.map((sample) => -sample))
})

test('positive A-law levels rise with the magnitude bits', () => {
  // Arrange
  const codes = Array.from({ length: 128 }, (_, magnitudeIndex) => positiveCode(magnitudeIndex))

  // Act
  const samples = decoded(codes)

  // Assert
  expect(samples.every((sample) => sample > 0)).toBe(true)
  expect(samples.slice(1).every((sample, index) => sample > samples[index])).toBe(true)
})

test('an A-law payload becomes interleaved s16 audio of whole frames at the given rate and timestamp', () => {
  // Arrange
  const payload = [0xd5, 0x55, 0xaa, 0x2a, 0xd5]

  // Act
  const audioData = converted(payload, 2, 16_000, 1_234_567)

  // Assert
  expect(audioData?.init).toMatchObject({
    format: 's16',
    sampleRate: 16_000,
    numberOfFrames: 2,
    numberOfChannels: 2,
    timestamp: 1_234_567
  })
  expect([...audioData!.samples]).toEqual([8, -8, 32_256, -32_256])
})

test('an A-law payload with no channel count is read as mono', () => {
  // Arrange
  const payload = [0xd5, 0x55, 0xaa]

  // Act
  const audioData = converted(payload, 0)

  // Assert
  expect(audioData?.init).toMatchObject({ numberOfFrames: 3, numberOfChannels: 1 })
  expect([...audioData!.samples]).toEqual([8, -8, 32_256])
})

test('an A-law payload too short for one frame gives no audio', () => {
  // Act
  const empty = converted([])
  const partial = converted([0xd5], 2)

  // Assert
  expect([empty, partial]).toEqual([undefined, undefined])
})

test('A-law is recognized by each of its codec names, whatever the case and surrounding space', () => {
  // Arrange
  const alaw = ['pcma', ' PCMA ', 'pcm_alaw', 'PCM_ALaw', 'g711-alaw', 'G711-ALAW\n']
  const others = ['pcmu', 'pcm_mulaw', 'g711-ulaw', 'opus', 'pcm-alaw', '']

  // Act
  const recognized = alaw.map(isPcmAlawCodec)
  const rejected = others.map(isPcmAlawCodec)

  // Assert
  expect(recognized.every(Boolean)).toBe(true)
  expect(rejected.some(Boolean)).toBe(false)
})

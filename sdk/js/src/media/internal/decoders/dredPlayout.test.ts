import { expect, test } from '@playwright/test'
import { type DredDecoder } from '../opusDred'
import { DredPlayout, type DredRecovery } from './dredPlayout'

const FRAME_SAMPLES = 960
const FRAME_MICROS = 20_000
const T0 = 1_766_000_000_000_000

class RecordedAudioData {
  constructor(readonly init: AudioDataInit) {}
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

class FakeDredDecoder {
  readonly channels = 1
  readonly calls: string[] = []
  reach = 5_760
  lbrrPresent = true

  packetSamples(): number {
    return FRAME_SAMPLES
  }

  decode(packet: Uint8Array): Float32Array<ArrayBuffer> {
    this.calls.push(`decode ${packet[0]}`)
    return samples(FRAME_SAMPLES)
  }

  decodeFec(packet: Uint8Array, frameSize: number): Float32Array<ArrayBuffer> {
    this.calls.push(`decodeFec ${packet[0]} ${frameSize}`)
    return samples(frameSize)
  }

  recover(offset: number, frameSize: number): Float32Array<ArrayBuffer> {
    this.calls.push(`recover ${offset} ${frameSize}`)
    return samples(frameSize)
  }

  conceal(frameSize: number): Float32Array<ArrayBuffer> {
    this.calls.push(`conceal ${frameSize}`)
    return samples(frameSize)
  }

  parse(packet: Uint8Array): number {
    this.calls.push(`parse ${packet[0]}`)
    return this.reach
  }

  hasLbrr(packet: Uint8Array): boolean {
    this.calls.push(`hasLbrr ${packet[0]}`)
    return this.lbrrPresent
  }

  close(): void {}
}

const samples = (frameSize: number): Float32Array<ArrayBuffer> => Float32Array.from({ length: frameSize }, () => 0.1)
const packet = (id: number): Uint8Array => Uint8Array.of(id)

function arranged(decoder: FakeDredDecoder) {
  const played: { recovery: DredRecovery | undefined; timestamp: number | undefined }[] = []
  const playout = new DredPlayout(decoder as unknown as DredDecoder, (audioData, recovery) => {
    const { timestamp } = (audioData as unknown as RecordedAudioData).init
    played.push({ recovery, timestamp })
  })
  return { played, playout }
}

const decodingCalls = (decoder: FakeDredDecoder) =>
  decoder.calls.filter((call) => /^(decode|decodeFec|recover|conceal)/.test(call))

test('the frame before a packet with LBRR is decoded from LBRR after older DRED frames and before the packet', () => {
  // Arrange: frames 1 to 3 are lost before packet 4
  const decoder = new FakeDredDecoder()
  const { played, playout } = arranged(decoder)
  playout.push(packet(0), T0)

  // Act
  playout.push(packet(4), T0 + 4 * FRAME_MICROS)

  // Assert: frames 1 and 2 come from DRED, frame 3 from LBRR, then packet 4
  expect(played.map(({ recovery }) => recovery)).toEqual([undefined, 'dred', 'dred', 'lbrr', undefined])
  expect(played.map(({ timestamp }) => timestamp)).toEqual([
    T0,
    T0 + FRAME_MICROS,
    T0 + 2 * FRAME_MICROS,
    T0 + 3 * FRAME_MICROS,
    T0 + 4 * FRAME_MICROS
  ])
  expect(decodingCalls(decoder)).toEqual([
    'decode 0',
    'recover 2880 960',
    'recover 1920 960',
    'decodeFec 4 960',
    'decode 4'
  ])
})

test('the frame before a packet is recognised as adjacent within half a frame of timestamp drift', () => {
  for (const driftMicros of [-1, 1]) {
    // Arrange: frames 1 to 3 are lost before packet 4, whose capture time is off by a microsecond
    const decoder = new FakeDredDecoder()
    const { played, playout } = arranged(decoder)
    playout.push(packet(0), T0)

    // Act
    playout.push(packet(4), T0 + 4 * FRAME_MICROS + driftMicros)

    // Assert: the last lost frame is decoded from packet 4's LBRR
    expect(
      played.map(({ recovery }) => recovery),
      `drift ${driftMicros}`
    ).toEqual([undefined, 'dred', 'dred', 'lbrr', undefined])
    expect(played.map(({ timestamp }) => timestamp)).toEqual([
      T0,
      T0 + FRAME_MICROS,
      T0 + 2 * FRAME_MICROS,
      T0 + 3 * FRAME_MICROS,
      T0 + 4 * FRAME_MICROS + driftMicros
    ])
  }
})

test('the frame before a packet without LBRR is rebuilt from DRED', () => {
  // Arrange: frame 1 is lost before packet 2, which carries no LBRR
  const decoder = new FakeDredDecoder()
  decoder.lbrrPresent = false
  const { played, playout } = arranged(decoder)
  playout.push(packet(0), T0)

  // Act
  playout.push(packet(2), T0 + 2 * FRAME_MICROS)

  // Assert
  expect(played.map(({ recovery }) => recovery)).toEqual([undefined, 'dred', undefined])
  expect(decodingCalls(decoder)).toEqual(['decode 0', 'recover 960 960', 'decode 2'])
})

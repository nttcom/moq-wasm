import { expect, test } from '@playwright/test'
import { LocReview } from './locReview'
import { ReviewClock } from './reviewClock'
import type { ReviewFrame } from './rewind'
import { FakeMediaEnvironment } from './testing/fakeMediaEnvironment'

const CAPTURE_MICROS = 1_759_924_100_000_000
const CHUNK_MICROS = 20_000
const CHUNK_COUNT = 100
const AUDIO_CONFIG: AudioDecoderConfig = { codec: 'opus', sampleRate: 48_000, numberOfChannels: 1 }
const VIDEO_CONFIG: VideoDecoderConfig = { codec: 'avc1.42001f' }
const DECODER_GLOBALS = ['AudioDecoder', 'VideoDecoder', 'EncodedAudioChunk', 'EncodedVideoChunk'] as const

let environment: FakeMediaEnvironment
let decodedAudioMicros: number[]
let videoDecoders: number

test.beforeEach(() => {
  environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  decodedAudioMicros = []
  videoDecoders = 0
  const globals = globalThis as Record<string, unknown>
  globals.AudioDecoder = class {
    readonly state = 'configured'
    configure() {}
    decode(chunk: { timestamp: number }) {
      decodedAudioMicros.push(chunk.timestamp)
    }
    close() {}
  }
  globals.VideoDecoder = class {
    constructor() {
      videoDecoders += 1
    }
  }
  globals.EncodedAudioChunk = class {
    constructor(init: { timestamp: number }) {
      Object.assign(this, init)
    }
  }
})

test.afterEach(() => {
  environment.uninstall()
  for (const name of DECODER_GLOBALS) {
    Reflect.deleteProperty(globalThis, name)
  }
})

async function settled(): Promise<void> {
  for (let turn = 0; turn < 5; turn += 1) {
    await Promise.resolve()
  }
}

function audioChunks(): ReviewFrame[] {
  return Array.from({ length: CHUNK_COUNT }, (_, index) => ({
    groupId: 100n,
    objectId: BigInt(index),
    data: new Uint8Array([1]),
    captureMicros: CAPTURE_MICROS + index * CHUNK_MICROS
  }))
}

test('a window without video plays its sound and returns as its last sound comes due', async () => {
  // Arrange
  const clock = new ReviewClock()
  clock.anchor(CAPTURE_MICROS, false)
  const canvas = { getContext: () => null } as unknown as HTMLCanvasElement
  const review = new LocReview(
    canvas,
    { onFrameShown() {}, onSoundPlayed() {}, onClockStarted() {}, onLog() {} },
    clock
  )
  review.playout.start(clock, CAPTURE_MICROS)
  const audio = audioChunks()
  let played: boolean | undefined
  const lastMicros = audio[audio.length - 1].captureMicros ?? 0

  // Act
  void review
    .play([], audio, VIDEO_CONFIG, AUDIO_CONFIG, CAPTURE_MICROS, () => true)
    .then((result) => {
      played = result
    })
  while (played === undefined && environment.nowMs < clock.dueAt(lastMicros)) {
    environment.advanceTo(environment.nowMs + 50)
    await settled()
  }

  // Assert
  expect(played).toBe(true)
  expect(environment.nowMs).toBeLessThan(clock.dueAt(lastMicros))
  expect(videoDecoders).toBe(0)
  expect(decodedAudioMicros).toEqual(audio.map(({ captureMicros }) => captureMicros))
})

test('a window without video reports the position of its sound as it plays', async () => {
  // Arrange
  const clock = new ReviewClock()
  clock.anchor(CAPTURE_MICROS, false)
  const canvas = { getContext: () => null } as unknown as HTMLCanvasElement
  const reported: number[] = []
  const review = new LocReview(
    canvas,
    {
      onFrameShown() {},
      onSoundPlayed: (captureMicros) => reported.push(captureMicros),
      onClockStarted() {},
      onLog() {}
    },
    clock
  )
  review.playout.start(clock, CAPTURE_MICROS)
  const audio = audioChunks()
  let played: boolean | undefined

  // Act
  void review
    .play([], audio, VIDEO_CONFIG, AUDIO_CONFIG, CAPTURE_MICROS, () => true)
    .then((result) => {
      played = result
    })
  while (played === undefined) {
    environment.advanceTo(environment.nowMs + 50)
    await settled()
  }

  // Assert: the reports follow the clock through the window's sound
  expect(reported.length).toBeGreaterThan(1)
  expect(reported).toEqual([...reported].sort((a, b) => a - b))
  expect(reported.at(-1)).toBeGreaterThan(CAPTURE_MICROS + (CHUNK_COUNT * CHUNK_MICROS) / 2)
  expect(reported.at(-1)).toBeLessThanOrEqual(clock.positionMicros() ?? 0)
})

test('a window whose video decoder fails before showing a frame lets the clock go', async () => {
  // Arrange
  const globals = globalThis as Record<string, unknown>
  globals.EncodedVideoChunk = class {}
  globals.VideoDecoder = class {
    state = 'configured'
    readonly decodeQueueSize = 0
    constructor(private readonly init: VideoDecoderInit) {}
    configure() {}
    decode() {
      this.state = 'closed'
      this.init.error(new DOMException('unsupported', 'EncodingError'))
    }
  }
  const clock = new ReviewClock()
  clock.anchor(CAPTURE_MICROS, false)
  const canvas = { getContext: () => null } as unknown as HTMLCanvasElement
  const review = new LocReview(
    canvas,
    { onFrameShown() {}, onSoundPlayed() {}, onClockStarted() {}, onLog() {} },
    clock
  )
  review.playout.start(clock, CAPTURE_MICROS)
  const heldBefore = clock.held

  // Act
  void review.play(audioChunks(), [], VIDEO_CONFIG, undefined, CAPTURE_MICROS, () => true)
  await settled()

  // Assert
  expect(heldBefore).toBe(true)
  expect(clock.held).toBe(false)
})

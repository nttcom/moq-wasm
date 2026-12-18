import { expect, test } from '@playwright/test'
import type { AudioLevel, LocHeader } from '../internal/loc'
import { buildLocHeader } from '../internal/testing/locHeader'
import { LivePlayout } from './livePlayout'
import { AUDIO_LEVEL_HOLD_MICROS, PlayingAudioLevel } from './playingAudioLevel'
import { ReviewClock } from './reviewClock'
import { ReviewPlayout } from './reviewPlayout'
import { type ReviewFrame, toReviewFrame } from './rewind'
import { FakeMediaEnvironment, fakeAudioData } from './testing/fakeMediaEnvironment'

const SAMPLE_RATE = 48_000
const CHUNK_FRAMES = 960
const CHUNK_MICROS = 20_000
const CAPTURE_MICROS = 1_759_924_100_000_000
const OUTPUT_LATENCY_SECONDS = 0.04
const LEVEL_A: AudioLevel = { level: 20, voiceActivity: true }
const LEVEL_B: AudioLevel = { level: 60, voiceActivity: false }
const LEVEL_C: AudioLevel = { level: 100, voiceActivity: false }

test('the level at a position comes from the last object captured at or before it', () => {
  // Arrange: objects recorded out of order
  const history = new PlayingAudioLevel()
  history.record(300, LEVEL_B)
  history.record(100, LEVEL_A)
  history.record(200, LEVEL_C)

  // Act / Assert
  expect(history.levelAt(undefined)).toBeUndefined()
  expect(history.levelAt(99)).toBeUndefined()
  expect(history.levelAt(100)).toEqual(LEVEL_A)
  expect(history.levelAt(150)).toEqual(LEVEL_A)
  expect(history.levelAt(200)).toEqual(LEVEL_C)
  expect(history.levelAt(299)).toEqual(LEVEL_C)
  expect(history.levelAt(300)).toEqual(LEVEL_B)
})

test('an object without a level reports undefined across its span', () => {
  // Arrange
  const history = new PlayingAudioLevel()
  history.record(0, LEVEL_A)
  history.record(20_000, undefined)
  history.record(40_000, LEVEL_B)

  // Act / Assert
  expect(history.levelAt(10_000)).toEqual(LEVEL_A)
  expect(history.levelAt(20_000)).toBeUndefined()
  expect(history.levelAt(30_000)).toBeUndefined()
  expect(history.levelAt(40_000)).toEqual(LEVEL_B)
})

test('recording a capture time again replaces its level', () => {
  // Arrange
  const history = new PlayingAudioLevel()
  history.record(100, LEVEL_A)

  // Act
  history.record(100, LEVEL_B)

  // Assert
  expect(history.levelAt(100)).toEqual(LEVEL_B)
})

test('a position past the newest object by more than the hold bound reports no level', () => {
  // Arrange: a stopped stream and a gap wider than the hold bound
  const stopped = new PlayingAudioLevel()
  stopped.record(CAPTURE_MICROS, LEVEL_A)
  const gapped = new PlayingAudioLevel()
  gapped.record(0, LEVEL_A)
  gapped.record(2 * AUDIO_LEVEL_HOLD_MICROS, LEVEL_B)

  // Act / Assert
  expect(stopped.levelAt(CAPTURE_MICROS + AUDIO_LEVEL_HOLD_MICROS)).toEqual(LEVEL_A)
  expect(stopped.levelAt(CAPTURE_MICROS + AUDIO_LEVEL_HOLD_MICROS + 1)).toBeUndefined()
  expect(gapped.levelAt(AUDIO_LEVEL_HOLD_MICROS / 2)).toEqual(LEVEL_A)
  expect(gapped.levelAt(AUDIO_LEVEL_HOLD_MICROS + 1)).toBeUndefined()
  expect(gapped.levelAt(2 * AUDIO_LEVEL_HOLD_MICROS)).toEqual(LEVEL_B)
})

test('entries older than the retention window behind the newest object are forgotten', () => {
  // Arrange
  const history = new PlayingAudioLevel(1_000)
  history.record(0, LEVEL_A)
  history.record(1_000, LEVEL_B)

  // Act: one more second moves the retention horizon past the first object
  history.record(2_000, LEVEL_C)

  // Assert
  expect(history.levelAt(0)).toBeUndefined()
  expect(history.levelAt(1_000)).toEqual(LEVEL_B)
  expect(history.levelAt(2_000)).toEqual(LEVEL_C)

  // Act: clearing forgets everything
  history.clear()

  // Assert
  expect(history.levelAt(2_000)).toBeUndefined()
})

function seededRandom(seed: number): () => number {
  let state = seed >>> 0
  return () => {
    state = (state + 0x6d2b79f5) >>> 0
    let value = Math.imul(state ^ (state >>> 15), 1 | state)
    value = (value + Math.imul(value ^ (value >>> 7), 61 | value)) ^ value
    return ((value ^ (value >>> 14)) >>> 0) / 4_294_967_296
  }
}

function sameLevel(left: AudioLevel | undefined, right: AudioLevel | undefined): boolean {
  if (left === undefined || right === undefined) {
    return left === right
  }
  return left.level === right.level && left.voiceActivity === right.voiceActivity
}

test('the lookup agrees with a brute-force scan over a shuffled sorted history', () => {
  // Arrange: seeded histories with gaps, missing levels, shuffled insertion and pruning
  const random = seededRandom(0x5eed)
  const RETENTION_MICROS = 500_000
  const violations: string[] = []

  for (let run = 0; run < 200; run += 1) {
    const records: { captureMicros: number; audioLevel: AudioLevel | undefined }[] = []
    let captureMicros = 1_000_000
    const count = 1 + Math.floor(random() * 40)
    for (let index = 0; index < count; index += 1) {
      captureMicros += Math.floor(random() * 80_000) + 1
      records.push({
        captureMicros,
        audioLevel: random() < 0.25 ? undefined : { level: Math.floor(random() * 128), voiceActivity: random() < 0.5 }
      })
    }
    const shuffled = [...records]
    for (let index = shuffled.length - 1; index > 0; index -= 1) {
      const swap = Math.floor(random() * (index + 1))
      ;[shuffled[index], shuffled[swap]] = [shuffled[swap]!, shuffled[index]!]
    }
    const newest = records.at(-1)!.captureMicros
    const horizon = newest - RETENTION_MICROS
    const retained = records.filter((entry) => entry.captureMicros >= horizon)
    const probes = records.flatMap((entry) => [
      entry.captureMicros - 1,
      entry.captureMicros,
      entry.captureMicros + Math.floor(random() * (2 * AUDIO_LEVEL_HOLD_MICROS))
    ])
    probes.push(records[0]!.captureMicros - 10_000, newest + 2 * AUDIO_LEVEL_HOLD_MICROS)

    // Act: record every object in shuffled order and probe positions across the range
    const history = new PlayingAudioLevel(RETENTION_MICROS)
    for (const entry of shuffled) {
      history.record(entry.captureMicros, entry.audioLevel)
    }
    for (const positionMicros of probes) {
      const brute = retained.findLast((entry) => entry.captureMicros <= positionMicros)
      const expected =
        brute && positionMicros - brute.captureMicros <= AUDIO_LEVEL_HOLD_MICROS ? brute.audioLevel : undefined
      const actual = history.levelAt(positionMicros)
      if (!sameLevel(actual, expected)) {
        violations.push(
          `run ${run} at ${positionMicros}: expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`
        )
      }
    }
  }

  // Assert
  expect(violations).toEqual([])
})

test('a live playout reports the level of the audio object at its playout position, and not when paused or stale', () => {
  // Arrange: a live playout with two 20 ms audio objects scheduled on its clock
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: OUTPUT_LATENCY_SECONDS })
  try {
    const playout = new LivePlayout((frame) => frame.close())
    const noAudio = playout.playingAudioLevel()
    playout.recordAudioLevel(CAPTURE_MICROS, LEVEL_A)
    playout.recordAudioLevel(CAPTURE_MICROS + CHUNK_MICROS, LEVEL_B)
    playout.playAudio(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), CAPTURE_MICROS)
    playout.playAudio(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), CAPTURE_MICROS + CHUNK_MICROS)
    const firstDueMs = playout.dueAt(CAPTURE_MICROS)!

    // Act: the playout position is 10 ms into the first object, then 10 ms into the second
    environment.advanceTo(firstDueMs + 10)
    const duringFirst = playout.playingAudioLevel()
    environment.advanceTo(firstDueMs + 30)
    const duringSecond = playout.playingAudioLevel()

    // Assert
    expect(noAudio).toBeUndefined()
    expect(duringFirst).toEqual(LEVEL_A)
    expect(duringSecond).toEqual(LEVEL_B)

    // Act: pause hides the level
    playout.setPaused(true)
    const paused = playout.playingAudioLevel()

    // Assert
    expect(noAudio).toBeUndefined()
    expect(duringFirst).toEqual(LEVEL_A)
    expect(duringSecond).toEqual(LEVEL_B)
    expect(paused).toBeUndefined()
    playout.close()
  } finally {
    environment.uninstall()
  }
})

test('a live playout stops reporting its level once its position passes the last object', () => {
  // Arrange: one 20 ms live audio object on the playout clock
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: OUTPUT_LATENCY_SECONDS })
  try {
    const playout = new LivePlayout((frame) => frame.close())
    playout.recordAudioLevel(CAPTURE_MICROS, LEVEL_A)
    playout.playAudio(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), CAPTURE_MICROS)

    // Act: advance the wall clock past the object's hold bound
    environment.advanceTo(playout.dueAt(CAPTURE_MICROS)! + AUDIO_LEVEL_HOLD_MICROS / 1_000 + 1)
    const position = playout.audioPositionMicros()
    const stale = playout.playingAudioLevel()

    // Assert: the playout position is still defined, but the level is gone
    expect(position).toBeDefined()
    expect(position!).toBeGreaterThan(CAPTURE_MICROS + AUDIO_LEVEL_HOLD_MICROS)
    expect(stale).toBeUndefined()
    playout.close()
  } finally {
    environment.uninstall()
  }
})

function reviewFrame(index: number, audioLevel: AudioLevel): ReviewFrame {
  return toReviewFrame({
    groupId: 1n,
    objectId: BigInt(index),
    objectPayload: new Uint8Array([1]),
    locHeader: buildLocHeader({ timestampMicros: CAPTURE_MICROS + index * CHUNK_MICROS, audioLevel })
  })!
}

test('a fetched LOC audio object keeps its Audio Level on the review frame', () => {
  // Arrange
  const locHeader: LocHeader = buildLocHeader({ timestampMicros: CAPTURE_MICROS, audioLevel: LEVEL_A })

  // Act
  const frame = toReviewFrame({
    groupId: 1n,
    objectId: 2n,
    objectPayload: new Uint8Array([1]),
    locHeader
  })
  const empty = toReviewFrame({
    groupId: 1n,
    objectId: 2n,
    objectPayload: new Uint8Array(0),
    locHeader
  })

  // Assert
  expect(frame).toMatchObject({
    groupId: 1n,
    objectId: 2n,
    captureMicros: CAPTURE_MICROS,
    audioLevel: LEVEL_A
  })
  expect(empty).toBeUndefined()
})

async function settleMicrotasks(): Promise<void> {
  for (let turn = 0; turn < 5; turn += 1) {
    await Promise.resolve()
  }
}

test('a review playout reports the Audio Level of the reviewed frames at its position, and not when paused or stale', async () => {
  // Arrange: decode the fetched frames through a decoder that outputs their captures on microtasks
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: OUTPUT_LATENCY_SECONDS })
  const globals = globalThis as Record<string, unknown>
  globals.AudioDecoder = class {
    state = 'configured'
    private readonly output: (audioData: AudioData) => void

    constructor(init: AudioDecoderInit) {
      this.output = init.output
    }

    configure(): void {}

    decode(): void {
      queueMicrotask(() => this.output(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES)))
    }

    close(): void {
      this.state = 'closed'
    }
  }
  globals.EncodedAudioChunk = class {
    constructor(init: object) {
      Object.assign(this, init)
    }
  }
  try {
    const clock = new ReviewClock()
    clock.anchor(CAPTURE_MICROS, false)
    const playout = new ReviewPlayout(
      () => {},
      () => {},
      clock
    )
    playout.start(clock, CAPTURE_MICROS)
    playout.releaseClock()
    const beforeAudio = playout.playingAudioLevel()

    // Act: decode three fetched audio objects carrying levels and probe their spans
    playout.decodeAudio([reviewFrame(0, LEVEL_A), reviewFrame(1, LEVEL_B), reviewFrame(2, LEVEL_C)], {
      codec: 'opus',
      sampleRate: SAMPLE_RATE,
      numberOfChannels: 1
    })
    await settleMicrotasks()
    const due = clock.dueAt(CAPTURE_MICROS)
    environment.advanceTo(due + 10)
    const duringFirst = playout.playingAudioLevel()
    environment.advanceTo(due + 30)
    const duringSecond = playout.playingAudioLevel()
    environment.advanceTo(due + 50)
    const duringThird = playout.playingAudioLevel()

    // Assert
    expect(beforeAudio).toBeUndefined()
    expect(duringFirst).toEqual(LEVEL_A)
    expect(duringSecond).toEqual(LEVEL_B)
    expect(duringThird).toEqual(LEVEL_C)

    // Act: pause hides the level; a position past the newest object's hold bound reports none
    clock.setPaused(true)
    const paused = playout.playingAudioLevel()
    clock.setPaused(false)
    environment.advanceTo(due + 50 + AUDIO_LEVEL_HOLD_MICROS / 1_000 + 1)
    const stale = playout.playingAudioLevel()

    // Assert
    expect(paused).toBeUndefined()
    expect(stale).toBeUndefined()
    playout.stop()
  } finally {
    environment.uninstall()
    Reflect.deleteProperty(globals, 'AudioDecoder')
    Reflect.deleteProperty(globals, 'EncodedAudioChunk')
  }
})

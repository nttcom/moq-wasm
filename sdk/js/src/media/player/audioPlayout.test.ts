import { expect, test } from '@playwright/test'
import { AudioPlayout } from './audioPlayout'
import { type FakeAudioContext, FakeMediaEnvironment, fakeAudioData } from './testing/fakeMediaEnvironment'

const SAMPLE_RATE = 48_000
const CHUNK_FRAMES = 960
const OUTPUT_LATENCY_SECONDS = 0.04

let environment: FakeMediaEnvironment

test.beforeEach(() => {
  environment = FakeMediaEnvironment.install({ outputLatencySeconds: OUTPUT_LATENCY_SECONDS })
})

test.afterEach(() => {
  environment.uninstall()
})

test('a timed chunk due now reports the output latency it starts late by as drift', () => {
  // Arrange
  const driftsMs: number[] = []
  const playout = new AudioPlayout((driftMs) => driftsMs.push(driftMs))

  // Act
  playout.play(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), 1_000_000, (nowMs) => nowMs)

  // Assert
  expect(driftsMs).toHaveLength(1)
  expect(driftsMs[0]).toBeCloseTo(OUTPUT_LATENCY_SECONDS * 1_000)
})

test('an untimed chunk reports no drift', () => {
  // Arrange
  const driftsMs: number[] = []
  const playout = new AudioPlayout((driftMs) => driftsMs.push(driftMs))

  // Act
  playout.play(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), undefined, (nowMs) => nowMs)

  // Assert
  expect(driftsMs).toEqual([])
})

test('a compression rate below 1 lengthens the chunks and reports the added time as drift', () => {
  // Arrange: chunks due 200 ms after they arrive, every 20 ms
  const driftsMs: number[] = []
  const playout = new AudioPlayout((driftMs) => driftsMs.push(driftMs))
  playout.setCompressionRate(1 / 1.1)
  const startMs = environment.nowMs

  // Act
  for (let index = 0; index < 10; index += 1) {
    environment.advanceTo(startMs + index * 20)
    const dueMs = startMs + 200 + index * 20
    playout.play(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), 1_000_000 + index * 20_000, () => dueMs)
  }

  // Assert
  expect(driftsMs[0]).toBeCloseTo(0)
  expect(Math.max(...driftsMs)).toBeGreaterThan(0)
  expect(driftsMs.every((driftMs) => driftMs >= 0)).toBe(true)
})

test('a chunk that arrives after the sound ran out continues from the repetition that filled the gap', () => {
  // Arrange: a chunk due 100 ms from now, and the next one 150 ms after it has run out
  const driftsMs: number[] = []
  const playout = new AudioPlayout((driftMs) => driftsMs.push(driftMs))
  const startMs = environment.nowMs
  playout.play(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), 1_000_000, () => startMs + 100)

  // Act
  environment.advanceTo(startMs + 270)
  playout.play(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), 1_020_000, (nowMs) => nowMs)

  // Assert: no break; the repetition is heard first and the chunk reports it as drift
  expect(playout.breaks).toBe(0)
  expect(playout.concealedMs).toBeGreaterThan(150)
  expect(driftsMs[1]).toBeGreaterThan(OUTPUT_LATENCY_SECONDS * 1_000)
})

test('a repetition fades out after 300 ms and a chunk arriving after it is a break', () => {
  // Arrange
  const playout = new AudioPlayout(() => {})
  const startMs = environment.nowMs
  playout.play(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), 1_000_000, () => startMs + 100)

  // Act
  environment.advanceTo(startMs + 1_000)
  playout.play(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), 1_020_000, (nowMs) => nowMs)

  // Assert
  expect(playout.concealedMs).toBeCloseTo(300)
  expect(playout.breaks).toBe(1)
})

test('an input opened on a playout plays in its context and leaves its clock alone', () => {
  // Arrange
  const createdContexts: number[] = []
  const FakeAudioContext = globalThis.AudioContext
  globalThis.AudioContext = class extends FakeAudioContext {
    constructor(options: AudioContextOptions) {
      super(options)
      createdContexts.push(options.sampleRate ?? 0)
    }
  } as typeof AudioContext
  const driftsMs: number[] = []
  const host = new AudioPlayout((driftMs) => driftsMs.push(driftMs))
  const input = host.openInput()
  const startMs = environment.nowMs

  // Act: the host plays on its clock and the input is placed at a time of its own
  host.play(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), 1_000_000, (nowMs) => nowMs)
  input.setVolume(0, 0.25)
  input.play(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), 1_000_000, () => startMs + 100)
  const inputPositionMicros = input.positionMicrosAt(startMs + 100)
  input.close()
  host.play(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), 1_020_000, (nowMs) => nowMs)

  // Assert: the host plays on after the input closed
  expect(createdContexts).toEqual([SAMPLE_RATE])
  expect(inputPositionMicros).toBe(1_000_000)
  expect(driftsMs).toHaveLength(2)
  expect(host.positionMicrosAt(environment.nowMs)).toBeDefined()
})

test('a given context is left running and open when the playout pauses and closes', async () => {
  // Arrange
  const context = new AudioContext({ sampleRate: SAMPLE_RATE }) as FakeAudioContext
  const playout = new AudioPlayout(
    () => undefined,
    () => context
  )
  playout.play(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), 1_000_000, (nowMs) => nowMs)

  // Act
  await playout.suspend()
  await playout.resume()
  playout.close()

  // Assert
  expect(context.bufferSampleRates).toEqual([SAMPLE_RATE])
  expect(context.lifecycleCalls).toEqual([])
})

test('a pause stops the sound on a given context and resumes it from where it stopped, then the chunks played meanwhile', () => {
  // Arrange: a 100 ms chunk started 160 ms on and heard from 200 ms, paused 10 ms after it started, and a chunk played while paused
  const context = new AudioContext({ sampleRate: SAMPLE_RATE }) as FakeAudioContext
  const playout = new AudioPlayout(
    () => undefined,
    () => context
  )
  const startMs = environment.nowMs
  let pausedForMs = 0
  playout.play(fakeAudioData(SAMPLE_RATE, 4_800), 1_000_000, () => startMs + 200 + pausedForMs)
  environment.advanceTo(startMs + 170)
  playout.setPaused(true)
  playout.play(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), 1_100_000, () => startMs + 300 + pausedForMs)
  const startsWhilePaused = environment.sourceStarts.length
  environment.advanceTo(startMs + 3_170)

  // Act
  pausedForMs = 3_000
  playout.setPaused(false)
  environment.advanceTo(startMs + 3_190)

  // Assert: the first chunk goes on 10 ms into it, and the second follows it
  const [first, resumed, queued] = environment.sourceStarts
  expect(startsWhilePaused).toBe(1)
  expect(first.stopped).toBe(true)
  expect(resumed.when).toBeCloseTo((startMs + 3_170) / 1_000)
  expect(resumed.offset).toBeCloseTo(0.01)
  expect(queued.when).toBeCloseTo((startMs + 3_260) / 1_000)
  expect(context.lifecycleCalls).toEqual([])
})

test('flush while waiting for a context to render leaves no timer pending and a later chunk plays once it renders', () => {
  // Arrange
  const context = new AudioContext({ sampleRate: SAMPLE_RATE }) as FakeAudioContext
  ;(context as { state: string }).state = 'suspended'
  const playout = new AudioPlayout(
    () => undefined,
    () => context
  )
  const timersBefore = environment.pendingTimers
  playout.play(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), 1_000_000, (nowMs) => nowMs)
  expect(environment.pendingTimers).toBe(timersBefore + 1)

  // Act
  playout.flush()

  // Assert
  expect(environment.pendingTimers).toBe(timersBefore)

  // Act
  playout.play(fakeAudioData(SAMPLE_RATE, 4_800), 1_000_000, (nowMs) => nowMs)
  ;(context as { state: string }).state = 'running'
  environment.advanceTo(environment.nowMs + 10)

  // Assert
  expect(environment.sourceStarts).toHaveLength(1)
})

test('a repetition on a given context at another rate is made at the rate of the stream it repeats', () => {
  // Arrange: a 44.1 kHz context, and a 48 kHz chunk due 100 ms from now that runs out with nothing after it
  const context = new AudioContext({ sampleRate: 44_100 }) as FakeAudioContext
  const playout = new AudioPlayout(
    () => undefined,
    () => context
  )
  const startMs = environment.nowMs
  playout.play(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), 1_000_000, () => startMs + 100)

  // Act
  environment.advanceTo(startMs + 270)
  playout.play(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), 1_020_000, (nowMs) => nowMs)

  // Assert
  expect(playout.concealedMs).toBeGreaterThan(0)
  expect(new Set(context.bufferSampleRates)).toEqual(new Set([SAMPLE_RATE]))
})

const SILENCE_MS = 1_000

/// A chunk, silence from its end on, and `resumed` chunks after `SILENCE_MS` of it.
function playAcrossSilence(playout: AudioPlayout, silenceArrivesAfterMs: number, resumed: { lateMs: number }[]): void {
  const startMs = environment.nowMs
  const dueMs = (offsetMs: number) => () => startMs + 100 + offsetMs
  playout.play(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), 1_000_000, dueMs(0))
  environment.advanceTo(startMs + silenceArrivesAfterMs)
  playout.silence(SAMPLE_RATE, 1_020_000, dueMs(20))
  resumed.forEach(({ lateMs }, index) => {
    const offsetMs = SILENCE_MS + 20 * index
    environment.advanceTo(startMs + 100 + offsetMs - OUTPUT_LATENCY_SECONDS * 1_000 + lateMs)
    const heldBack = index === 0
    playout.play(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), 1_000_000 + offsetMs * 1_000, dueMs(offsetMs), heldBack)
  })
}

test('silence between two chunks is neither concealed nor a break, and the sound resumes at its time', () => {
  // Arrange
  const driftsMs: number[] = []
  const playout = new AudioPlayout((driftMs) => driftsMs.push(driftMs))
  const startMs = environment.nowMs

  // Act
  playAcrossSilence(playout, 20, [{ lateMs: -25 }, { lateMs: -25 }])

  // Assert: three chunks and nothing made up in between
  const latencyMs = OUTPUT_LATENCY_SECONDS * 1_000
  const heardAtMs = environment.sourceStarts.map(({ when }) => when * 1_000 + latencyMs - startMs)
  expect(heardAtMs).toHaveLength(3)
  expect(heardAtMs[1]).toBeCloseTo(100 + SILENCE_MS)
  expect(heardAtMs[2]).toBeCloseTo(100 + SILENCE_MS + 20)
  expect(playout.breaks).toBe(0)
  expect(playout.concealedMs).toBe(0)
  expect(driftsMs.every((driftMs) => Math.abs(driftMs) < 1e-6)).toBe(true)
})

test('the repetition played while the news of a silence was on its way does not count as concealed loss', () => {
  // Arrange
  const playout = new AudioPlayout(() => {})

  // Act: the chunk has run out 20 ms before the silence is announced
  playAcrossSilence(playout, 100, [{ lateMs: -10 }])

  // Assert
  expect(environment.sourceStarts.length).toBeGreaterThan(2)
  expect(playout.breaks).toBe(0)
  expect(playout.concealedMs).toBe(0)
})

test('a chunk late out of a silence loses its passed part and leaves the sound behind it on time', () => {
  // Arrange
  const driftsMs: number[] = []
  const playout = new AudioPlayout((driftMs) => driftsMs.push(driftMs))
  const startMs = environment.nowMs

  // Act: 15 ms of the first chunk have passed when it arrives
  playAcrossSilence(playout, 20, [{ lateMs: 15 }, { lateMs: -5 }])

  // Assert
  const latencyMs = OUTPUT_LATENCY_SECONDS * 1_000
  const heardAtMs = environment.sourceStarts.map(({ when }) => when * 1_000 + latencyMs - startMs)
  expect(heardAtMs[1]).toBeCloseTo(100 + SILENCE_MS + 15)
  expect(heardAtMs[2]).toBeCloseTo(100 + SILENCE_MS + 20)
  expect(driftsMs.every((driftMs) => Math.abs(driftMs) < 1e-6)).toBe(true)
  expect(playout.breaks).toBe(0)
})

test('audio lost after a silence is concealed and counted again', () => {
  // Arrange
  const playout = new AudioPlayout(() => {})
  playAcrossSilence(playout, 20, [{ lateMs: -10 }])

  // Act
  environment.advanceTo(environment.nowMs + 1_000)
  playout.play(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), 3_000_000, (nowMs) => nowMs)

  // Assert
  expect(playout.concealedMs).toBeCloseTo(300)
  expect(playout.breaks).toBe(1)
})

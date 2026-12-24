import { expect, test } from '@playwright/test'
import { ReviewClock } from './reviewClock'
import { ReviewPlayout } from './reviewPlayout'
import type { ReviewFrame } from './rewind'
import { FakeMediaEnvironment, fakeAudioData, fakeVideoFrame } from './testing/fakeMediaEnvironment'

const CAPTURE_MICROS = 1_759_924_100_000_000
const FRAME_MICROS = 33_000
const AUDIO_CONFIG: AudioDecoderConfig = { codec: 'pcma', sampleRate: 8_000, numberOfChannels: 1 }
const AUDIO_CHUNK_MICROS = 20_000

let environment: FakeMediaEnvironment

test.beforeEach(() => {
  environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
})

test.afterEach(() => {
  environment.uninstall()
})

function recordingPlayout(clock: ReviewClock): { playout: ReviewPlayout; shown: number[]; shownAtMs: number[] } {
  const shown: number[] = []
  const shownAtMs: number[] = []
  const playout = new ReviewPlayout(
    (frame) => {
      shown.push(frame.timestamp)
      shownAtMs.push(environment.nowMs)
    },
    () => {},
    clock
  )
  return { playout, shown, shownAtMs }
}

function audioFrom(captureMicros: number, chunks: number): ReviewFrame[] {
  return Array.from({ length: chunks }, (_, index) => ({
    groupId: 0n,
    objectId: BigInt(index),
    captureMicros: captureMicros + index * AUDIO_CHUNK_MICROS,
    data: new Uint8Array(160)
  }))
}

function audioStartsWithin(fromMs: number, durationMs: number): number {
  return environment.sourceStarts.filter(({ when }) => {
    const startMs = when * 1_000
    return startMs > fromMs - 1 && startMs < fromMs + durationMs - 1
  }).length
}

test('on a shared clock, a review shows the frame at the position at once and plays on once every review has released the clock', () => {
  // Arrange: both reviews start on the clock just anchored at the position
  const clock = new ReviewClock()
  clock.anchor(CAPTURE_MICROS, false)
  const first = recordingPlayout(clock)
  const second = recordingPlayout(clock)
  first.playout.start(clock, CAPTURE_MICROS)
  second.playout.start(clock, CAPTURE_MICROS)

  // Act: the first review decodes up to the position and past it; the second takes 1 s longer
  first.playout.presentVideo(fakeVideoFrame(CAPTURE_MICROS - FRAME_MICROS))
  first.playout.presentVideo(fakeVideoFrame(CAPTURE_MICROS))
  first.playout.presentVideo(fakeVideoFrame(CAPTURE_MICROS + FRAME_MICROS))
  environment.advanceTo(environment.nowMs + 1_000)
  const shownWhileHeld = [...first.shown]
  second.playout.presentVideo(fakeVideoFrame(CAPTURE_MICROS))
  const releasedAtMs = environment.nowMs
  environment.advanceTo(releasedAtMs + 150 + 33)

  // Assert: the frame before the position is never shown, and the next frame is due a frame after the lead
  expect(shownWhileHeld).toEqual([CAPTURE_MICROS])
  expect(first.shown).toEqual([CAPTURE_MICROS, CAPTURE_MICROS + FRAME_MICROS])
  expect(clock.dueAt(CAPTURE_MICROS)).toBe(releasedAtMs + 150)
})

test('a review joining a running clock does not hold it', () => {
  // Arrange
  const clock = new ReviewClock()
  clock.anchor(CAPTURE_MICROS, false)
  environment.advanceTo(environment.nowMs + 1_000)
  const dueMs = clock.dueAt(CAPTURE_MICROS)
  const { playout, shown } = recordingPlayout(clock)

  // Act
  playout.start(clock, CAPTURE_MICROS + 1_000_000)
  playout.presentVideo(fakeVideoFrame(CAPTURE_MICROS + 1_000_000))
  environment.advanceTo(dueMs + 1_000)

  // Assert: the frame is shown when the running clock says it is due
  expect(clock.held).toBe(false)
  expect(clock.dueAt(CAPTURE_MICROS)).toBe(dueMs)
  expect(shown).toEqual([CAPTURE_MICROS + 1_000_000])
})

test('a review whose audio arrives late leaves the clock another review is playing on, and is heard from the first chunk still on time', () => {
  // Arrange: the second review's audio sets the pace of the clock, then it leaves and starts again at the position
  const clock = new ReviewClock()
  clock.anchor(CAPTURE_MICROS, false)
  const first = recordingPlayout(clock)
  const second = recordingPlayout(clock)
  first.playout.start(clock, CAPTURE_MICROS)
  second.playout.start(clock, CAPTURE_MICROS)
  first.playout.releaseClock()
  second.playout.releaseClock()
  second.playout.decodeAudio(audioFrom(CAPTURE_MICROS, 1), AUDIO_CONFIG)
  first.playout.decodeAudio(audioFrom(CAPTURE_MICROS, 1), AUDIO_CONFIG)
  environment.advanceTo(environment.nowMs + 1_000)
  second.playout.stop()
  const dueMs = clock.dueAt(CAPTURE_MICROS)
  const joinedAtMicros = clock.positionMicros()!
  second.playout.start(clock, joinedAtMicros)
  const startsBefore = environment.sourceStarts.length

  // Act: 200 ms of audio from the position, 100 ms after it was due
  environment.advanceTo(environment.nowMs + 100)
  second.playout.decodeAudio(audioFrom(joinedAtMicros, 10), AUDIO_CONFIG)

  // Assert
  expect(clock.dueAt(CAPTURE_MICROS)).toBeCloseTo(dueMs)
  expect(environment.sourceStarts.length - startsBefore).toBe(4)
})

test('a review playing alone moves the clock by as much as its audio is late', () => {
  // Arrange
  const clock = new ReviewClock()
  clock.anchor(CAPTURE_MICROS, false)
  const dueMs = clock.dueAt(CAPTURE_MICROS)
  const { playout } = recordingPlayout(clock)
  playout.start(clock, CAPTURE_MICROS)
  playout.releaseClock()

  // Act
  environment.advanceTo(dueMs + 100)
  playout.decodeAudio(audioFrom(CAPTURE_MICROS, 1), AUDIO_CONFIG)

  // Assert
  expect(clock.dueAt(CAPTURE_MICROS)).toBeCloseTo(dueMs + 100)
})

test('two reviews on a clock paused while loading play the audio they decode and show their frames from the lead after the resume', () => {
  // Arrange
  const clock = new ReviewClock()
  clock.anchor(CAPTURE_MICROS, false)
  const first = recordingPlayout(clock)
  const second = recordingPlayout(clock)
  first.playout.start(clock, CAPTURE_MICROS)
  second.playout.start(clock, CAPTURE_MICROS)
  environment.advanceTo(environment.nowMs + 1_000)
  clock.setPaused(true)
  environment.advanceTo(environment.nowMs + 1_000)

  // Act: both decode audio and present three frames while paused, then the clock resumes a second later
  const audio = audioFrom(CAPTURE_MICROS, 10)
  first.playout.decodeAudio(audio, AUDIO_CONFIG)
  second.playout.decodeAudio(audio, AUDIO_CONFIG)
  for (const { playout } of [first, second]) {
    playout.presentVideo(fakeVideoFrame(CAPTURE_MICROS))
    playout.presentVideo(fakeVideoFrame(CAPTURE_MICROS + FRAME_MICROS))
    playout.presentVideo(fakeVideoFrame(CAPTURE_MICROS + 2 * FRAME_MICROS))
  }
  environment.advanceTo(environment.nowMs + 1_000)
  const resumedAtMs = environment.nowMs
  clock.setPaused(false)
  environment.advanceTo(resumedAtMs + 2_000)

  // Assert: frames 2 and 3 follow the lead a frame apart; all 20 chunks of both reviews are scheduled
  expect(first.shown).toEqual([CAPTURE_MICROS, CAPTURE_MICROS + FRAME_MICROS, CAPTURE_MICROS + 2 * FRAME_MICROS])
  expect(first.shownAtMs.slice(1)).toEqual([resumedAtMs + 150 + 33, resumedAtMs + 150 + 66])
  expect(second.shown).toEqual(first.shown)
  expect(second.shownAtMs).toEqual(first.shownAtMs)
  expect(audioStartsWithin(resumedAtMs + 150, 200)).toBe(20)
})

test('two reviews on a clock anchored paused play the audio they decode when it resumes', () => {
  // Arrange: both reviews start on a clock anchored paused, as after a seek while paused
  const clock = new ReviewClock()
  clock.anchor(CAPTURE_MICROS, true)
  const first = recordingPlayout(clock)
  const second = recordingPlayout(clock)
  first.playout.start(clock, CAPTURE_MICROS)
  second.playout.start(clock, CAPTURE_MICROS)
  environment.advanceTo(environment.nowMs + 1_000)

  // Act
  const audio = audioFrom(CAPTURE_MICROS, 10)
  first.playout.decodeAudio(audio, AUDIO_CONFIG)
  second.playout.decodeAudio(audio, AUDIO_CONFIG)
  const resumedAtMs = environment.nowMs
  clock.setPaused(false)
  environment.advanceTo(resumedAtMs + 2_000)

  // Assert
  expect(audioStartsWithin(resumedAtMs + 150, 200)).toBe(20)
})

for (const lateMs of [0, 60]) {
  test(`a review alone plays all of the recorded speech after a silence its microphone skipped, decoded ${lateMs} ms after it was due`, async () => {
    // Arrange: a decoder that outputs 20 ms for each packet, the silent one included
    const AudioDecoderBefore = globalThis.AudioDecoder
    const EncodedAudioChunkBefore = globalThis.EncodedAudioChunk
    globalThis.AudioDecoder = class {
      state = 'configured'
      constructor(private readonly init: AudioDecoderInit) {}
      configure() {}
      close() {}
      decode() {
        queueMicrotask(() => this.init.output(fakeAudioData(48_000, 960)))
      }
    } as unknown as typeof AudioDecoder
    globalThis.EncodedAudioChunk = class {} as unknown as typeof EncodedAudioChunk
    const clock = new ReviewClock()
    clock.anchor(CAPTURE_MICROS, false)
    const { playout } = recordingPlayout(clock)
    playout.start(clock, CAPTURE_MICROS)
    playout.releaseClock()
    const packet = (offsetMs: number, bytes: number) => ({
      groupId: 1n,
      objectId: BigInt(offsetMs),
      captureMicros: CAPTURE_MICROS + offsetMs * 1_000,
      data: new Uint8Array(bytes)
    })

    const config = { codec: 'opus', sampleRate: 48_000, numberOfChannels: 1 }

    // Act: speech, a silent packet at 20 ms, and speech again from 400 ms
    playout.decodeAudio([packet(0, 80), packet(20, 1)], config)
    await Promise.resolve()
    environment.advanceTo(clock.dueAt(CAPTURE_MICROS + 400_000) + lateMs)
    playout.decodeAudio([packet(400, 80)], config)
    await Promise.resolve()
    globalThis.AudioDecoder = AudioDecoderBefore
    globalThis.EncodedAudioChunk = EncodedAudioChunkBefore

    // Assert: only the speech plays, and the clock waits for what is late of it
    const lastDueMs = clock.dueAt(CAPTURE_MICROS + 400_000)
    expect(environment.sourceStarts.map(({ when }) => Math.round(when * 1_000))).toEqual(
      [lastDueMs - 400 - lateMs, lastDueMs].map(Math.round)
    )
    expect(environment.nowMs).toBeCloseTo(lastDueMs)
  })
}

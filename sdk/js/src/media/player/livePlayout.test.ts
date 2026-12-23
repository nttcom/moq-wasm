import { expect, test } from '@playwright/test'
import { LivePlayout } from './livePlayout'
import {
  type FakeAudioContext,
  FakeMediaEnvironment,
  fakeAudioData,
  fakeVideoFrame
} from './testing/fakeMediaEnvironment'

const SAMPLE_RATE = 48_000
const AUDIO_CHUNK_MS = 20
const VIDEO_FRAME_MS = 40
const STREAM_MS = 3_000
const CAPTURE_EPOCH_MS = 1_000_000
const MICROS_PER_MILLI = 1_000
const OUTPUT_LATENCY_MS = 40
const SCHEDULE_AHEAD_MS = OUTPUT_LATENCY_MS + 20
const OPENING_AUDIO_SPREAD_MS = 150

let environment: FakeMediaEnvironment

test.beforeEach(() => {
  environment = FakeMediaEnvironment.install({ outputLatencySeconds: OUTPUT_LATENCY_MS / 1_000 })
})

test.afterEach(() => {
  environment.uninstall()
})

test('audio without capture timestamps leaves the delay of timed video unchanged', () => {
  // Arrange
  const videoDelaysMs: number[] = []
  const playout = new LivePlayout((frame) => {
    videoDelaysMs.push(environment.nowMs - frame.timestamp / MICROS_PER_MILLI)
    frame.close()
  })
  const startMs = environment.nowMs

  // Act
  for (let elapsedMs = 0; elapsedMs < STREAM_MS; elapsedMs += AUDIO_CHUNK_MS) {
    environment.advanceTo(startMs + elapsedMs)
    playout.playAudio(fakeAudioData(SAMPLE_RATE, (SAMPLE_RATE * AUDIO_CHUNK_MS) / 1_000), undefined)
    if (elapsedMs % VIDEO_FRAME_MS === 0) {
      playout.presentVideo(fakeVideoFrame((CAPTURE_EPOCH_MS + elapsedMs) * MICROS_PER_MILLI))
    }
  }
  environment.advanceTo(startMs + STREAM_MS * 4)

  // Assert
  expect(videoDelaysMs.length).toBeGreaterThan(STREAM_MS / VIDEO_FRAME_MS / 2)
  expect(videoDelaysMs.at(-1)! - videoDelaysMs[0]).toBeCloseTo(0)
})

const AUDIO_DELAY_MS = 100
const VIDEO_DELAY_MS = 300
const LIVE_VIDEO_DELAY_MS = 50
const CATCH_UP_EXCESS_MS = 20
const WARMUP_LIMIT_MS = 400
const SETTLE_MS = 12_000

function streamLive(playout: LivePlayout, durationMs: number, videoDelayMs?: number): void {
  const startMs = environment.nowMs
  for (let elapsedMs = 0; elapsedMs < durationMs; elapsedMs += AUDIO_CHUNK_MS) {
    environment.advanceTo(startMs + elapsedMs)
    const nowMs = environment.nowMs
    playout.playAudio(
      fakeAudioData(SAMPLE_RATE, (SAMPLE_RATE * AUDIO_CHUNK_MS) / 1_000),
      (nowMs - AUDIO_DELAY_MS) * MICROS_PER_MILLI
    )
    if (videoDelayMs !== undefined && elapsedMs % VIDEO_FRAME_MS === 0) {
      playout.presentVideo(fakeVideoFrame((nowMs - videoDelayMs) * MICROS_PER_MILLI), nowMs)
    }
  }
}

test('video arriving later than the audio raises the buffer target', () => {
  // Arrange
  const withVideo = new LivePlayout((frame) => frame.close())
  const audioOnly = new LivePlayout((frame) => frame.close())

  // Act: `withVideo` streams last, so its output latency is the one read
  streamLive(audioOnly, SETTLE_MS)
  streamLive(withVideo, SETTLE_MS, VIDEO_DELAY_MS)

  // Assert: one arrival delay leaves no spread, and `audioOnly` adds no output latency once its audio has gone stale
  expect(audioOnly.targetBufferMs()).toBeCloseTo(0)
  expect(withVideo.targetBufferMs()).toBeCloseTo(VIDEO_DELAY_MS - AUDIO_DELAY_MS + SCHEDULE_AHEAD_MS)
})

test('the arrival delay of each kind is the delay of its own samples', () => {
  // Arrange
  const playout = new LivePlayout((frame) => frame.close())

  // Act
  streamLive(playout, SETTLE_MS, VIDEO_DELAY_MS)

  // Assert
  expect(playout.arrivalDelayMs('audio')).toBeCloseTo(AUDIO_DELAY_MS)
  expect(playout.arrivalDelayMs('video')).toBeCloseTo(VIDEO_DELAY_MS)
})

test('without a picture the presented position follows the sound', () => {
  // Arrange
  const playout = new LivePlayout((frame) => frame.close())

  // Act
  streamLive(playout, SETTLE_MS)

  // Assert
  expect(environment.nowMs - playout.positionMicros()! / MICROS_PER_MILLI).toBeCloseTo(
    AUDIO_DELAY_MS + playout.bufferMs()!
  )
})

test('a buffer below its target grows by stretching the audio without a break', () => {
  // Arrange: the picture arrives so much later than the sound that the opening buffer cannot cover it
  const playout = new LivePlayout((frame) => frame.close())
  const lateVideoDelayMs = VIDEO_DELAY_MS + 200

  // Act: read the buffer before it settles, then keep streaming
  streamLive(playout, SETTLE_MS - 3_000, lateVideoDelayMs)
  const openingBufferMs = playout.bufferMs()!
  streamLive(playout, 9_000, lateVideoDelayMs)

  // Assert
  expect(openingBufferMs).toBeLessThan(playout.targetBufferMs() - 2 * AUDIO_CHUNK_MS)
  expect(playout.bufferMs()!).toBeGreaterThanOrEqual(playout.targetBufferMs() - 2 * AUDIO_CHUNK_MS)
  expect(playout.audioBreaks()).toBe(0)
})

test('a maximum below the audio output latency plays the sound without concealing or shedding it', () => {
  // Arrange
  const playout = new LivePlayout((frame) => frame.close())
  playout.setBufferPolicy({ minimumMs: 0, maximumMs: OUTPUT_LATENCY_MS / 2 })

  // Act: stream on after the buffer has settled, which is when one above its target is shed
  streamLive(playout, SETTLE_MS + 10_000, LIVE_VIDEO_DELAY_MS)

  // Assert
  expect(playout.audioConcealedMs()).toBe(0)
  expect(playout.shedMs()).toBe(0)
  expect(playout.audioBreaks()).toBe(0)
})

const OUTPUT_START_UP_MS = 50

test('audio is held until the output reports its latency and then opens the clock on it', () => {
  // Arrange
  environment.outputStartUpMs = OUTPUT_START_UP_MS
  const playout = new LivePlayout((frame) => frame.close())
  const firstCaptureMicros = (environment.nowMs - AUDIO_DELAY_MS) * MICROS_PER_MILLI

  // Act: stop before the buffer settles, so a clock pushed back by a held chunk still shows
  streamLive(playout, OUTPUT_START_UP_MS)
  const dueWhileStartingMs = playout.dueAt(firstCaptureMicros)
  streamLive(playout, 1_000)

  // Assert: no held chunk pushed the clock back
  expect(dueWhileStartingMs).toBeUndefined()
  expect(playout.bufferMs()!).toBeCloseTo(OPENING_AUDIO_SPREAD_MS + SCHEDULE_AHEAD_MS)
  expect(playout.audioBreaks()).toBe(0)
})

test('a stall in the opening second is covered without concealing or breaking the sound', () => {
  // Arrange
  const playout = new LivePlayout((frame) => frame.close())
  const startMs = environment.nowMs
  const stall = { fromMs: 200, untilMs: 340 }

  // Act
  for (let elapsedMs = 0; elapsedMs < 1_000; elapsedMs += AUDIO_CHUNK_MS) {
    const stalled = elapsedMs >= stall.fromMs && elapsedMs < stall.untilMs
    environment.advanceTo(startMs + (stalled ? stall.untilMs : elapsedMs))
    playout.playAudio(
      fakeAudioData(SAMPLE_RATE, (SAMPLE_RATE * AUDIO_CHUNK_MS) / 1_000),
      (startMs + elapsedMs - AUDIO_DELAY_MS) * MICROS_PER_MILLI
    )
  }

  // Assert
  expect(playout.audioConcealedMs()).toBe(0)
  expect(playout.audioBreaks()).toBe(0)
})

test('the opening audio margin is shed without skipping a chunk once the buffer settles', () => {
  // Arrange
  const playout = new LivePlayout((frame) => frame.close())
  const shedStepsMs: number[] = []
  let previousShedMs = playout.shedMs()
  const startMs = environment.nowMs

  // Act
  for (let elapsedMs = 0; elapsedMs < SETTLE_MS + 4_000; elapsedMs += AUDIO_CHUNK_MS) {
    environment.advanceTo(startMs + elapsedMs)
    playout.playAudio(
      fakeAudioData(SAMPLE_RATE, (SAMPLE_RATE * AUDIO_CHUNK_MS) / 1_000),
      (environment.nowMs - AUDIO_DELAY_MS) * MICROS_PER_MILLI
    )
    shedStepsMs.push(playout.shedMs() - previousShedMs)
    previousShedMs = playout.shedMs()
  }

  // Assert
  expect(playout.bufferMs()! - playout.targetBufferMs()).toBeLessThanOrEqual(CATCH_UP_EXCESS_MS + 1e-9)
  expect(Math.max(...shedStepsMs)).toBeLessThan(AUDIO_CHUNK_MS)
  expect(playout.audioBreaks()).toBe(0)
})

test('audio only keeps its one-chunk opening with catch-up off or video ahead, and a finite maximum caps it', () => {
  // Arrange
  const off = new LivePlayout((frame) => frame.close())
  off.setCatchUp('off')
  const videoAhead = new LivePlayout((frame) => frame.close())
  videoAhead.setAudioVideoSync('video-ahead')
  const capped = new LivePlayout((frame) => frame.close())
  const maximumMs = 120
  capped.setBufferPolicy({ minimumMs: 0, maximumMs })

  // Act
  streamLive(off, 1_000)
  streamLive(videoAhead, 1_000)
  streamLive(capped, 1_000)

  // Assert
  expect(off.bufferMs()!).toBeCloseTo(AUDIO_CHUNK_MS + SCHEDULE_AHEAD_MS)
  expect(videoAhead.bufferMs()!).toBeCloseTo(AUDIO_CHUNK_MS + SCHEDULE_AHEAD_MS)
  expect(capped.bufferMs()!).toBeCloseTo(maximumMs)
})

test('a picture without sound opens after the warm-up limit', () => {
  // Arrange
  const playout = new LivePlayout((frame) => frame.close())
  const firstCaptureMicros = (environment.nowMs - LIVE_VIDEO_DELAY_MS) * MICROS_PER_MILLI

  // Act
  streamLiveVideo(playout, WARMUP_LIMIT_MS)
  const dueBeforeLimitMs = playout.dueAt(firstCaptureMicros)
  streamLiveVideo(playout, 2 * VIDEO_FRAME_MS)

  // Assert
  expect(dueBeforeLimitMs).toBeUndefined()
  expect(playout.dueAt(firstCaptureMicros)).toBeDefined()
})

test('a picture without sound resumed from a pause shows the next frame without warming up again', () => {
  // Arrange
  const shownAtMs: number[] = []
  const playout = new LivePlayout((frame) => {
    shownAtMs.push(environment.nowMs)
    frame.close()
  })
  streamLiveVideo(playout, WARMUP_LIMIT_MS + 10 * VIDEO_FRAME_MS)
  playout.setPaused(true)
  streamLiveVideo(playout, 10 * VIDEO_FRAME_MS)
  const shownBefore = shownAtMs.length

  // Act
  playout.setPaused(false)
  const resumedAtMs = environment.nowMs
  streamLiveVideo(playout, WARMUP_LIMIT_MS / 2)

  // Assert
  expect(shownAtMs.length).toBeGreaterThan(shownBefore)
  expect(shownAtMs[shownBefore] - resumedAtMs).toBeLessThan(WARMUP_LIMIT_MS / 2)
})

function streamLiveVideo(playout: LivePlayout, durationMs: number): void {
  const startMs = environment.nowMs
  for (let elapsedMs = 0; elapsedMs < durationMs; elapsedMs += VIDEO_FRAME_MS) {
    environment.advanceTo(startMs + elapsedMs)
    const nowMs = environment.nowMs
    playout.presentVideo(fakeVideoFrame((nowMs - LIVE_VIDEO_DELAY_MS) * MICROS_PER_MILLI), nowMs)
  }
}

test('a picture without sound sheds the frame gap its opening buffer held once the buffer settles', () => {
  // Arrange: the opening buffer covers the gap between frames, which steady arrivals no longer need
  const { playout, shownDelaysMs } = recordingPlayout()

  // Act
  streamLiveVideo(playout, SETTLE_MS)

  // Assert
  expect(shownDelaysMs[0] - LIVE_VIDEO_DELAY_MS).toBeGreaterThanOrEqual(VIDEO_FRAME_MS)
  expect(shownDelaysMs.at(-1)! - LIVE_VIDEO_DELAY_MS).toBeCloseTo(playout.targetBufferMs())
  expect(playout.shedMs()).toBeCloseTo(shownDelaysMs[0] - shownDelaysMs.at(-1)!)
})

test('a picture without sound speeding up sheds its excess a little with each frame', () => {
  // Arrange
  const { playout, shownDelaysMs } = recordingPlayout()
  playout.setCatchUp('speed-up')

  // Act
  streamLiveVideo(playout, SETTLE_MS + 2_000)

  // Assert
  const stepsMs = shownDelaysMs.slice(1).map((delayMs, i) => shownDelaysMs[i] - delayMs)
  expect(Math.max(...stepsMs)).toBeLessThanOrEqual(VIDEO_FRAME_MS * (1 - 1 / 1.1) + 1e-9)
  expect(shownDelaysMs.at(-1)!).toBeLessThan(shownDelaysMs[0])
  expect(shownDelaysMs.at(-1)! - LIVE_VIDEO_DELAY_MS - playout.targetBufferMs()).toBeLessThanOrEqual(
    CATCH_UP_EXCESS_MS + 1e-9
  )
})

test('a cached frame of a still picture is shown at once and the live frames after it are not held back', () => {
  // Arrange: the relay cached the keyframe of a screen that has not changed for two minutes
  const shownDelaysMs: number[] = []
  const playout = new LivePlayout((frame) => {
    shownDelaysMs.push(environment.nowMs - frame.timestamp / MICROS_PER_MILLI)
    frame.close()
  })
  const cachedDelayMs = 120_000

  // Act
  playout.presentCachedVideo(fakeVideoFrame((environment.nowMs - cachedDelayMs) * MICROS_PER_MILLI))
  environment.advanceTo(environment.nowMs + 1)
  const shownBeforeLive = shownDelaysMs.length
  streamLiveVideo(playout, 2_000)
  environment.advanceTo(environment.nowMs + 1_000)

  // Assert
  expect(shownBeforeLive).toBe(1)
  expect(shownDelaysMs.length).toBeGreaterThan(2_000 / VIDEO_FRAME_MS / 2)
  expect(Math.max(...shownDelaysMs.slice(1))).toBeLessThan(1_000)
})

test('cached frames arriving after the live ones leave the buffer target alone', () => {
  // Arrange: the live frames anchor the clock before the joining FETCH delivers the last 4 s
  const playout = new LivePlayout((frame) => frame.close())
  streamLiveVideo(playout, 1_000)

  // Act
  for (let ageMs = 4_000; ageMs > 0; ageMs -= VIDEO_FRAME_MS) {
    playout.presentCachedVideo(fakeVideoFrame((environment.nowMs - ageMs) * MICROS_PER_MILLI))
  }
  streamLiveVideo(playout, 1_000)

  // Assert: the live frames arrive with one delay, and without audio no output latency is added
  expect(playout.targetBufferMs()).toBeCloseTo(0)
})

function recordingPlayout(): { playout: LivePlayout; shownDelaysMs: number[] } {
  const shownDelaysMs: number[] = []
  const playout = new LivePlayout((frame) => {
    shownDelaysMs.push(environment.nowMs - frame.timestamp / MICROS_PER_MILLI)
    frame.close()
  })
  return { playout, shownDelaysMs }
}

const LONG_OUTPUT_LATENCY_MS = 500

function reinstallWithOutputLatency(outputLatencyMs: number): void {
  environment.uninstall()
  environment = FakeMediaEnvironment.install({ outputLatencySeconds: outputLatencyMs / 1_000 })
}

test('with the video ahead, a frame is shown the schedule-ahead before its sound is heard', () => {
  // Arrange
  const { playout, shownDelaysMs } = recordingPlayout()
  playout.setAudioVideoSync('video-ahead')

  // Act
  streamLive(playout, SETTLE_MS, AUDIO_DELAY_MS)

  // Assert
  expect(playout.bufferMs()).toBeCloseTo(AUDIO_CHUNK_MS + SCHEDULE_AHEAD_MS)
  expect(Math.max(...shownDelaysMs)).toBeCloseTo(AUDIO_DELAY_MS + AUDIO_CHUNK_MS)
  expect(playout.syncOffsetMs()).toBeCloseTo(SCHEDULE_AHEAD_MS)
  expect(playout.audioConcealedMs()).toBe(0)
})

test('with the video ahead, the frames held for the audio output open ahead of their sound', () => {
  // Arrange: an output that reports its latency late, and a picture that arrives sooner than the sound
  environment.outputStartUpMs = OUTPUT_START_UP_MS
  const aheadOfSoundMs: number[] = []
  const playout = new LivePlayout((frame) => {
    aheadOfSoundMs.push(playout.dueAt(frame.timestamp)! - environment.nowMs)
    frame.close()
  })
  playout.setAudioVideoSync('video-ahead')

  // Act
  streamLive(playout, 4 * OUTPUT_START_UP_MS, LIVE_VIDEO_DELAY_MS)

  // Assert
  expect(aheadOfSoundMs[0]).toBeCloseTo(SCHEDULE_AHEAD_MS)
})

test('with the video ahead, a picture whose sound has stopped sheds the buffer its sound needed but not the lead', () => {
  // Arrange: the lead is longer than the excess a picture alone sheds at once in any catch-up mode
  reinstallWithOutputLatency(LONG_OUTPUT_LATENCY_MS)
  const { playout, shownDelaysMs } = recordingPlayout()
  playout.setAudioVideoSync('video-ahead')
  streamLive(playout, 2_000, LIVE_VIDEO_DELAY_MS)
  const shownWithSound = shownDelaysMs.length

  // Act
  streamLiveVideo(playout, SETTLE_MS)

  // Assert: what was shed is what the shown delay dropped by, so no clock pushed back after shedding the lead
  const delaysMs = shownDelaysMs.slice(shownWithSound - 1)
  expect(delaysMs.at(-1)! - LIVE_VIDEO_DELAY_MS).toBeCloseTo(playout.targetBufferMs())
  expect(playout.shedMs()).toBeCloseTo(delaysMs[0] - delaysMs.at(-1)!)
})

test('with the video ahead and late samples dropped, a frame past its earlier time is discarded', () => {
  // Arrange: a frame due after now, but by less than the lead
  const { playout } = recordingPlayout()
  playout.setAudioVideoSync('video-ahead')
  playout.setLateSamples('drop')
  streamLive(playout, SETTLE_MS, LIVE_VIDEO_DELAY_MS)
  const newestCaptureMicros = (environment.nowMs - LIVE_VIDEO_DELAY_MS) * MICROS_PER_MILLI
  const untilDueMs = playout.dueAt(newestCaptureMicros)! - environment.nowMs
  const captureMicros = newestCaptureMicros - (untilDueMs - SCHEDULE_AHEAD_MS / 2) * MICROS_PER_MILLI
  const { droppedLateVideo } = playout

  // Act
  playout.presentVideo(fakeVideoFrame(captureMicros), environment.nowMs)

  // Assert
  expect(playout.dueAt(captureMicros)! - environment.nowMs).toBeCloseTo(SCHEDULE_AHEAD_MS / 2)
  expect(playout.droppedLateVideo).toBe(droppedLateVideo + 1)
})

test('with late samples dropped, a sample whose time has passed is discarded and the clock stays', () => {
  // Arrange: a settled playout that then receives nothing for a while
  const shown: number[] = []
  const playout = new LivePlayout((frame) => {
    shown.push(frame.timestamp)
    frame.close()
  })
  playout.setLateSamples('drop')
  streamLive(playout, SETTLE_MS, LIVE_VIDEO_DELAY_MS)
  const lastCaptureMicros = (environment.nowMs - AUDIO_DELAY_MS) * MICROS_PER_MILLI
  const nextCaptureMicros = lastCaptureMicros + AUDIO_CHUNK_MS * MICROS_PER_MILLI
  const dueBeforeMs = playout.dueAt(nextCaptureMicros)
  environment.advanceTo(environment.nowMs + 2_000)
  const shownBefore = shown.length
  const { droppedLateAudio, droppedLateVideo } = playout

  // Act
  playout.playAudio(fakeAudioData(SAMPLE_RATE, (SAMPLE_RATE * AUDIO_CHUNK_MS) / 1_000), nextCaptureMicros)
  playout.presentVideo(fakeVideoFrame(nextCaptureMicros), environment.nowMs)
  environment.advanceTo(environment.nowMs + 1_000)

  // Assert
  expect(playout.droppedLateAudio).toBe(droppedLateAudio + 1)
  expect(playout.droppedLateVideo).toBe(droppedLateVideo + 1)
  expect(shown.length).toBe(shownBefore)
  expect(playout.dueAt(nextCaptureMicros)).toBe(dueBeforeMs)
})

test('live audio plays through the given context, which pausing and closing leave running and open', () => {
  // Arrange
  const context = new AudioContext({ sampleRate: SAMPLE_RATE }) as FakeAudioContext
  const playout = new LivePlayout((frame) => frame.close(), undefined, context)

  // Act
  playout.playAudio(fakeAudioData(SAMPLE_RATE, (SAMPLE_RATE * AUDIO_CHUNK_MS) / 1_000), undefined)
  playout.setPaused(true)
  playout.setPaused(false)
  playout.close()

  // Assert
  expect(context.bufferSampleRates).toEqual([SAMPLE_RATE])
  expect(context.lifecycleCalls).toEqual([])
})

test('with independent sync, each frame is shown as it arrives however late its sound is', () => {
  // Arrange: the picture arrives sooner than the sound, as from a game
  const { playout, shownDelaysMs } = recordingPlayout()
  playout.setAudioVideoSync('independent')

  // Act
  streamLive(playout, SETTLE_MS, LIVE_VIDEO_DELAY_MS)
  environment.advanceTo(environment.nowMs + 1)

  // Assert
  expect(shownDelaysMs).toHaveLength(SETTLE_MS / VIDEO_FRAME_MS)
  expect(Math.max(...shownDelaysMs)).toBeCloseTo(LIVE_VIDEO_DELAY_MS)
  expect(playout.audioConcealedMs()).toBe(0)
})

test('with independent sync, video arriving later than the audio leaves the buffer target alone', () => {
  // Arrange
  const playout = new LivePlayout((frame) => frame.close())
  playout.setAudioVideoSync('independent')

  // Act
  streamLive(playout, SETTLE_MS, VIDEO_DELAY_MS)

  // Assert
  expect(playout.targetBufferMs()).toBeCloseTo(SCHEDULE_AHEAD_MS)
})

test('with independent sync, a clock moved later by stalled audio leaves the frame waiting to be shown', () => {
  // Arrange: the sound stalls for a second, and a frame is queued for the next tick
  const { playout, shownDelaysMs } = recordingPlayout()
  playout.setAudioVideoSync('independent')
  streamLive(playout, SETTLE_MS, LIVE_VIDEO_DELAY_MS)
  const nextAudioCaptureMicros = (environment.nowMs - AUDIO_DELAY_MS + AUDIO_CHUNK_MS) * MICROS_PER_MILLI
  environment.advanceTo(environment.nowMs + 1_000)
  playout.presentVideo(fakeVideoFrame((environment.nowMs - LIVE_VIDEO_DELAY_MS) * MICROS_PER_MILLI), environment.nowMs)
  const shownBefore = shownDelaysMs.length

  // Act
  playout.playAudio(fakeAudioData(SAMPLE_RATE, (SAMPLE_RATE * AUDIO_CHUNK_MS) / 1_000), nextAudioCaptureMicros)
  environment.advanceTo(environment.nowMs + 1)

  // Assert
  expect(shownDelaysMs).toHaveLength(shownBefore + 1)
  expect(shownDelaysMs.at(-1)).toBeCloseTo(LIVE_VIDEO_DELAY_MS)
})

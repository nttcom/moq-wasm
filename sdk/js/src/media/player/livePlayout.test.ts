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

test('with datagram audio, video arriving later than the audio leaves the buffer target alone', () => {
  // Arrange
  const playout = new LivePlayout((frame) => frame.close())
  playout.setVideoArrivalsPaceBuffer(false)

  // Act
  streamLive(playout, SETTLE_MS, VIDEO_DELAY_MS)

  // Assert: only the audio arrival spread and the output schedule-ahead shape the target
  expect(playout.targetBufferMs()).toBeCloseTo(SCHEDULE_AHEAD_MS)
})

test('with datagram audio, video arrivals are still measured in the arrival delay stat', () => {
  // Arrange
  const playout = new LivePlayout((frame) => frame.close())
  playout.setVideoArrivalsPaceBuffer(false)

  // Act
  streamLive(playout, SETTLE_MS, VIDEO_DELAY_MS)

  // Assert: the median delay is reported even though video does not shape the target
  expect(playout.arrivalDelayMs('video')).toBeCloseTo(VIDEO_DELAY_MS)
  expect(playout.targetBufferMs()).toBeCloseTo(SCHEDULE_AHEAD_MS)
})

test('with late samples dropped, datagram audio keeps showing video that arrives 150 ms behind it', () => {
  // Arrange
  const shown: number[] = []
  const playout = new LivePlayout((frame) => {
    shown.push(frame.timestamp)
    frame.close()
  })
  playout.setVideoArrivalsPaceBuffer(false)
  playout.setLateSamples('drop')

  // Act: long enough for the jitter buffer to settle and shed any opening excess
  streamLive(playout, SETTLE_MS, AUDIO_DELAY_MS + 150)
  environment.advanceTo(environment.nowMs + 1_000)

  // Assert: video arrivals pace the buffer so no frame is dropped as late
  expect(shown).toHaveLength(SETTLE_MS / VIDEO_FRAME_MS)
  expect(playout.droppedLateVideo).toBe(0)
})

test('with stream audio, video arriving later than the audio still raises the buffer target', () => {
  // Arrange
  const playout = new LivePlayout((frame) => frame.close())
  playout.setVideoArrivalsPaceBuffer(true)

  // Act
  streamLive(playout, SETTLE_MS, VIDEO_DELAY_MS)

  // Assert
  expect(playout.targetBufferMs()).toBeCloseTo(VIDEO_DELAY_MS - AUDIO_DELAY_MS + SCHEDULE_AHEAD_MS)
})

test('with datagram audio, a late video frame is shown at now without moving the clock', () => {
  // Arrange: audio is master and the picture arrives far after its due time
  const shownDelaysMs: number[] = []
  const playout = new LivePlayout((frame) => {
    shownDelaysMs.push(environment.nowMs - frame.timestamp / MICROS_PER_MILLI)
    frame.close()
  })
  playout.setVideoArrivalsPaceBuffer(false)
  streamLive(playout, SETTLE_MS, VIDEO_DELAY_MS)
  const presentAtMs = environment.nowMs
  const lateCaptureMicros = (presentAtMs - VIDEO_DELAY_MS) * MICROS_PER_MILLI
  const dueBeforeMs = playout.dueAt(lateCaptureMicros)
  const shownBefore = shownDelaysMs.length

  // Act
  playout.presentVideo(fakeVideoFrame(lateCaptureMicros), presentAtMs)
  environment.advanceTo(presentAtMs)

  // Assert: it is shown now and the clock stayed where it was
  expect(shownDelaysMs).toHaveLength(shownBefore + 1)
  expect(shownDelaysMs.at(-1)).toBeCloseTo(VIDEO_DELAY_MS)
  expect(playout.dueAt(lateCaptureMicros)).toBeCloseTo(dueBeforeMs!)
})

test('with datagram audio, video arrivals pace the buffer once no audio plays', () => {
  // Arrange: audio has gone stale, and two live frames arrive with different delays
  const playout = new LivePlayout((frame) => frame.close())
  playout.setVideoArrivalsPaceBuffer(false)
  streamLive(playout, SETTLE_MS, VIDEO_DELAY_MS)
  environment.advanceTo(environment.nowMs + 2_000)

  // Act
  const nowMs = environment.nowMs
  playout.presentVideo(fakeVideoFrame((nowMs - 300) * MICROS_PER_MILLI), nowMs)
  playout.presentVideo(fakeVideoFrame((nowMs - 50) * MICROS_PER_MILLI), nowMs)
  environment.advanceTo(nowMs)

  // Assert
  expect(playout.targetBufferMs()).toBeCloseTo(250)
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

function streamLiveVideo(playout: LivePlayout, durationMs: number, videoDelayMs = LIVE_VIDEO_DELAY_MS): void {
  const startMs = environment.nowMs
  for (let elapsedMs = 0; elapsedMs < durationMs; elapsedMs += VIDEO_FRAME_MS) {
    environment.advanceTo(startMs + elapsedMs)
    const nowMs = environment.nowMs
    playout.presentVideo(fakeVideoFrame((nowMs - videoDelayMs) * MICROS_PER_MILLI), nowMs)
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

const DECODE_LATE_MS = 5_000

/// Frames that arrived on time but left the decoder `DECODE_LATE_MS` later.
function presentLateVideo(playout: LivePlayout, durationMs: number): void {
  const startMs = environment.nowMs
  for (let elapsedMs = 0; elapsedMs < durationMs; elapsedMs += VIDEO_FRAME_MS) {
    environment.advanceTo(startMs + elapsedMs)
    const arrivedAtMs = environment.nowMs - DECODE_LATE_MS
    playout.presentVideo(fakeVideoFrame((arrivedAtMs - LIVE_VIDEO_DELAY_MS) * MICROS_PER_MILLI), arrivedAtMs)
  }
}

for (const catchUp of ['skip', 'off'] as const) {
  test(`dropping the decode backlog brings a picture without sound back to its target, catch-up ${catchUp}`, () => {
    // Arrange: late frames pushed the clock seconds back, before 10 s of arrivals
    const playout = new LivePlayout((frame) => frame.close())
    playout.setCatchUp(catchUp)
    streamLiveVideo(playout, 1_000)
    environment.advanceTo(environment.nowMs + DECODE_LATE_MS)
    presentLateVideo(playout, 1_000)
    const excessMs = playout.bufferMs()! - playout.targetBufferMs()
    const shedBeforeMs = playout.shedMs()
    const droppedBefore = playout.videoDroppedFrames()
    expect(excessMs).toBeGreaterThan(DECODE_LATE_MS / 2)

    // Act
    playout.videoBacklogDropped(150)

    // Assert
    expect(playout.bufferMs()).toBeCloseTo(playout.targetBufferMs())
    expect(playout.shedMs() - shedBeforeMs).toBeCloseTo(excessMs)
    expect(playout.videoDroppedFrames() - droppedBefore).toBe(150)
  })
}

test('dropping the decode backlog leaves the clock alone while audio plays', () => {
  // Arrange: the opening margin is still held, so the buffer is above its target
  const playout = new LivePlayout((frame) => frame.close())
  playout.setCatchUp('off')
  streamLive(playout, 1_000, AUDIO_DELAY_MS)
  const excessMs = playout.bufferMs()! - playout.targetBufferMs()
  const dueBeforeMs = playout.dueAt(0)

  // Act
  playout.videoBacklogDropped(150)

  // Assert
  expect(excessMs).toBeGreaterThan(0)
  expect(playout.dueAt(0)).toBe(dueBeforeMs)
})

test('dropping the decode backlog does nothing when the picture is independent of the sound', () => {
  // Arrange: the audio that held a buffer above its target has stopped
  const playout = new LivePlayout((frame) => frame.close())
  playout.setAudioVideoSync('independent')
  playout.setCatchUp('off')
  streamLive(playout, 1_000)
  environment.advanceTo(environment.nowMs + 2_000)
  const excessMs = playout.bufferMs()! - playout.targetBufferMs()
  const dueBeforeMs = playout.dueAt(0)

  // Act
  playout.videoBacklogDropped(150)

  // Assert
  expect(excessMs).toBeGreaterThan(0)
  expect(playout.dueAt(0)).toBe(dueBeforeMs)
})

test('dropping the decode backlog leaves the fixed delay of dropped late samples alone', () => {
  // Arrange: warm-up frames slower than the later ones leave the buffer above its target
  const playout = new LivePlayout((frame) => frame.close())
  playout.setBufferPolicy({ minimumMs: 1_000, maximumMs: 1_000 })
  playout.setLateSamples('drop')
  playout.setCatchUp('off')
  streamLiveVideo(playout, 500, LIVE_VIDEO_DELAY_MS + 200)
  streamLiveVideo(playout, 1_000)
  const excessMs = playout.bufferMs()! - playout.targetBufferMs()
  const dueBeforeMs = playout.dueAt(0)

  // Act
  playout.videoBacklogDropped(150)

  // Assert
  expect(excessMs).toBeGreaterThan(0)
  expect(playout.dueAt(0)).toBe(dueBeforeMs)
})

test('dropping the decode backlog shows live frames at once, not after the late ones still waiting', () => {
  // Arrange: a decoder that caught up handed over 4 s of late video at once
  const { playout, shownDelaysMs } = recordingPlayout()
  playout.setCatchUp('off')
  streamLiveVideo(playout, 1_000)
  environment.advanceTo(environment.nowMs + DECODE_LATE_MS)
  presentLateVideo(playout, VIDEO_FRAME_MS)
  const lateCaptureMs = environment.nowMs - DECODE_LATE_MS
  for (let elapsedMs = VIDEO_FRAME_MS; elapsedMs < 4_000; elapsedMs += VIDEO_FRAME_MS) {
    playout.presentVideo(fakeVideoFrame((lateCaptureMs + elapsedMs) * MICROS_PER_MILLI), lateCaptureMs + elapsedMs)
  }

  // Act
  playout.videoBacklogDropped(150)
  streamLiveVideo(playout, 500)

  // Assert
  expect(shownDelaysMs.at(-1)).toBeLessThan(500)
})

test('dropping the decode backlog never moves the clock later', () => {
  // Arrange: a slower arrival raised the target above the buffer without moving the clock
  const playout = new LivePlayout((frame) => frame.close())
  streamLiveVideo(playout, 1_000)
  const captureMicros = (environment.nowMs + 1_000) * MICROS_PER_MILLI
  playout.presentVideo(fakeVideoFrame(captureMicros), captureMicros / MICROS_PER_MILLI + 300)
  const excessMs = playout.bufferMs()! - playout.targetBufferMs()
  const dueBeforeMs = playout.dueAt(0)

  // Act
  playout.videoBacklogDropped(150)

  // Assert
  expect(excessMs).toBeLessThan(0)
  expect(playout.dueAt(0)).toBe(dueBeforeMs)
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
  environment.advanceTo(environment.nowMs + 500)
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

for (const sound of [true, false]) {
  test(`with late samples dropped, a picture that stays late is shown once a second ${sound ? 'with' : 'without'} sound`, () => {
    // Arrange: a fixed delay, then every frame comes a second later than before
    const shownAtMs: number[] = []
    const playout = new LivePlayout((frame) => {
      shownAtMs.push(environment.nowMs)
      frame.close()
    })
    playout.setLateSamples('drop')
    playout.setCatchUp('off')
    const stream = sound ? streamLive : streamLiveVideo
    stream(playout, 2_000, LIVE_VIDEO_DELAY_MS)
    const fromMs = environment.nowMs
    const dueBeforeMs = playout.dueAt(0)

    // Act
    stream(playout, 10_000, LIVE_VIDEO_DELAY_MS + 1_000)

    // Assert
    const lateShownAtMs = shownAtMs.filter((atMs) => atMs > fromMs + 500)
    const gapsMs = lateShownAtMs.slice(1).map((atMs, index) => atMs - lateShownAtMs[index])
    expect(gapsMs.length).toBeGreaterThan(5)
    expect(Math.min(...gapsMs)).toBeGreaterThan(1_000)
    expect(Math.max(...gapsMs)).toBeLessThanOrEqual(1_000 + 2 * VIDEO_FRAME_MS)
    expect(playout.dueAt(0)).toBeCloseTo(dueBeforeMs!)
  })
}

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

test('switching to independent sync while playing drops the buffer the video needed at once', () => {
  // Arrange: the picture arrives later than the sound, which waits for it
  const playout = new LivePlayout((frame) => frame.close())
  streamLive(playout, SETTLE_MS, VIDEO_DELAY_MS)

  // Act: too short for the jitter buffer to shed the excess on its own
  playout.setAudioVideoSync('independent')
  streamLive(playout, 1_000, VIDEO_DELAY_MS)
  const independentTargetMs = playout.targetBufferMs()
  playout.setAudioVideoSync('synced')
  streamLive(playout, SETTLE_MS, VIDEO_DELAY_MS)

  // Assert
  expect(independentTargetMs).toBeCloseTo(SCHEDULE_AHEAD_MS)
  expect(playout.targetBufferMs()).toBeCloseTo(VIDEO_DELAY_MS - AUDIO_DELAY_MS + SCHEDULE_AHEAD_MS)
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

const SILENCE_INTERVAL_MS = 400

type Segment = { talks: boolean; forMs: number }

/// The network's delay varies by this much, more than a chunk, as it does on a
/// real path.
const JITTER_MS = 30
const JITTER_PHASES = 13

/// Audio as a publisher with `skipSilence` sends it: a silent frame, and the
/// frame before the sound resumes, leave a frame after they were captured.
/// `jitterPhase` is one of `JITTER_PHASES`.
function arrivalsOf(
  segments: Segment[],
  delayMs: number,
  lost: (index: number) => boolean = () => false,
  jitterPhase = 0
) {
  const startMs = environment.nowMs
  const frames = segments.flatMap(({ talks, forMs }) => Array.from({ length: forMs / AUDIO_CHUNK_MS }, () => talks))
  const sent: { atMs: number; captureMicros: number; silent: boolean; index: number }[] = []
  let sinceSilentMs = Number.POSITIVE_INFINITY
  frames.forEach((talks, index) => {
    const captureMs = startMs + index * AUDIO_CHUNK_MS
    const captureMicros = captureMs * MICROS_PER_MILLI
    const resumes = !talks && frames[index + 1] === true
    if (talks || resumes) {
      sent.push({ atMs: captureMs + (talks ? 0 : AUDIO_CHUNK_MS), captureMicros, silent: false, index })
      sinceSilentMs = Number.POSITIVE_INFINITY
      return
    }
    if (sinceSilentMs >= SILENCE_INTERVAL_MS) {
      sent.push({ atMs: captureMs + AUDIO_CHUNK_MS, captureMicros, silent: true, index })
      sinceSilentMs = 0
    }
    sinceSilentMs += AUDIO_CHUNK_MS
  })
  let arrivedAtMs = 0
  return sent
    .filter(({ index }) => !lost(index))
    .map((frame) => {
      arrivedAtMs = Math.max(
        arrivedAtMs,
        frame.atMs + delayMs + (((frame.index + jitterPhase) * 7) % JITTER_PHASES) * (JITTER_MS / 12)
      )
      return { ...frame, atMs: arrivedAtMs }
    })
}

function playArrivals(
  playout: LivePlayout,
  arrivals: ReturnType<typeof arrivalsOf>,
  untilMs: number,
  video = false,
  onArrival?: () => void,
  videoDelayMs = LIVE_VIDEO_DELAY_MS,
  videoFromMs = 0
) {
  const startMs = environment.nowMs
  const events = arrivals.map(({ atMs, captureMicros, silent }) => ({
    atMs,
    deliver: () =>
      playout.playAudio(fakeAudioData(SAMPLE_RATE, (SAMPLE_RATE * AUDIO_CHUNK_MS) / 1_000), captureMicros, silent)
  }))
  for (let elapsedMs = 0; video && elapsedMs < untilMs; elapsedMs += VIDEO_FRAME_MS) {
    const atMs = startMs + videoFromMs + elapsedMs + videoDelayMs
    const captureMicros = (startMs + videoFromMs + elapsedMs) * MICROS_PER_MILLI
    events.push({ atMs, deliver: () => playout.presentVideo(fakeVideoFrame(captureMicros), atMs) })
  }
  for (const { atMs, deliver } of events.toSorted((left, right) => left.atMs - right.atMs)) {
    environment.advanceTo(atMs)
    onArrival?.()
    deliver()
  }
}

/// Room for the jitter, so that what a player conceals or sheds comes from the
/// silence alone.
const ROOMY_BUFFER = { minimumMs: 250, maximumMs: 250 }

function roomyPlayout(): LivePlayout {
  const playout = new LivePlayout((frame) => frame.close())
  playout.setBufferPolicy(ROOMY_BUFFER)
  return playout
}

for (const silenceMs of [40, 420, 5_000, 15_000]) {
  for (const video of [false, true]) {
    test(`sound resumes on the same clock after ${silenceMs} ms of silence ${video ? 'with' : 'without'} a picture`, () => {
      // Arrange
      const playout = roomyPlayout()
      const segments = [
        { talks: true, forMs: 2_000 },
        { talks: false, forMs: silenceMs },
        { talks: true, forMs: 2_000 }
      ]
      const startMs = environment.nowMs
      const dueMs = () => playout.dueAt(startMs * MICROS_PER_MILLI)

      // Act
      const arrivals = arrivalsOf(segments, AUDIO_DELAY_MS)
      const dueWhileTalking: (number | undefined)[] = []
      playArrivals(playout, arrivals, 4_000 + silenceMs, video, () => dueWhileTalking.push(dueMs()))

      // Assert
      expect(playout.audioBreaks()).toBe(0)
      expect(playout.audioConcealedMs()).toBe(0)
      expect(playout.shedMs()).toBe(0)
      expect(Math.abs(dueMs()! - dueWhileTalking[90]!)).toBeLessThan(0.01)
      expect(environment.sourceStarts).toHaveLength(arrivals.filter(({ silent }) => !silent).length)
    })
  }
}

test('silence leaves the adaptive buffer target no larger than the same capture sent in full', () => {
  // Arrange
  const pauses = Array.from({ length: 20 }, (_, index) => [
    { talks: true, forMs: 1_000 + index * AUDIO_CHUNK_MS },
    { talks: false, forMs: 1_000 }
  ]).flat()
  const highestTargetMs = (segments: Segment[]) => {
    const playout = new LivePlayout((frame) => frame.close())
    let highest = 0
    playArrivals(playout, arrivalsOf(segments, AUDIO_DELAY_MS), 40_000, true, () => {
      highest = Math.max(highest, playout.targetBufferMs())
    })
    return highest
  }

  // Act / Assert: a frame the publisher waited to send would add that wait to the target
  expect(highestTargetMs(pauses) - highestTargetMs([{ talks: true, forMs: 40_000 }])).toBeLessThan(1)
})

test('the picture stays in time with the sound position through a silence', () => {
  // Arrange
  const { playout, shownDelaysMs } = recordingPlayout()
  const segments = [
    { talks: true, forMs: SETTLE_MS },
    { talks: false, forMs: 5_000 }
  ]

  // Act
  playArrivals(playout, arrivalsOf(segments, AUDIO_DELAY_MS), SETTLE_MS + 5_000, true)

  // Assert: the sound still tells the position, and no frame of the silence was shown off the clock
  const inSilence = shownDelaysMs.slice(-100)
  expect(playout.audioPositionMicros()).toBeDefined()
  expect(Math.max(...inSilence) - Math.min(...inSilence)).toBeLessThan(1)
  expect(Math.abs(playout.syncOffsetMs()!)).toBeLessThan(VIDEO_FRAME_MS)
})

for (const outputLatencyMs of [OUTPUT_LATENCY_MS, 0]) {
  test(`a player that joins in a silence plays the sound that ends it on time, without a warm-up, on an output that reports ${outputLatencyMs} ms of latency`, () => {
    // Arrange
    reinstallWithOutputLatency(outputLatencyMs)
    const playout = roomyPlayout()
    playout.setCatchUp('off')
    const segments = [
      { talks: false, forMs: 1_000 },
      { talks: true, forMs: 1_000 }
    ]
    const startMs = environment.nowMs

    // Act
    playArrivals(playout, arrivalsOf(segments, AUDIO_DELAY_MS), 2_000)

    // Assert: every frame of the speech and the one before it started on the clock the silence opened
    const heardAtMs = environment.sourceStarts.map(({ when }) => when * 1_000 + outputLatencyMs)
    expect(heardAtMs).toHaveLength(1_000 / AUDIO_CHUNK_MS + 1)
    expect(heardAtMs[0]).toBeCloseTo(playout.dueAt((startMs + 980) * MICROS_PER_MILLI)!)
    expect(playout.audioBreaks()).toBe(0)
  })
}

for (const videoDelayMs of [50, 120, 160, 300]) {
  test(`a player that joins in a silence keeps showing the picture that arrives ${videoDelayMs} ms after its capture`, () => {
    // Arrange
    const { playout, shownDelaysMs } = recordingPlayout()
    const durationMs = 3_000

    // Act
    playArrivals(
      playout,
      arrivalsOf([{ talks: false, forMs: durationMs }], LIVE_VIDEO_DELAY_MS),
      durationMs,
      true,
      undefined,
      videoDelayMs
    )
    environment.advanceTo(environment.nowMs + 1_000)

    // Assert: every frame once the clock has opened, at the latest at the warm-up limit
    expect(shownDelaysMs.length).toBeGreaterThanOrEqual((durationMs - WARMUP_LIMIT_MS) / VIDEO_FRAME_MS)
  })
}

for (const { cameraOnAtMs, videoDelayMs } of [
  { cameraOnAtMs: 0, videoDelayMs: 90 },
  { cameraOnAtMs: 240, videoDelayMs: 40 },
  { cameraOnAtMs: 800, videoDelayMs: 40 },
  { cameraOnAtMs: 800, videoDelayMs: 160 }
]) {
  test(`with late samples dropped, a camera turned on ${cameraOnAtMs} ms into a silence, ${videoDelayMs} ms behind, leaves the sound after it whole`, () => {
    // Arrange
    const playout = new LivePlayout((frame) => frame.close())
    playout.setLateSamples('drop')
    playout.setBufferPolicy({ minimumMs: 120, maximumMs: 120 })
    playout.setCatchUp('off')
    const talkMs = 600
    const silenceMs = 1_200
    const arrivals = arrivalsOf(
      [
        { talks: false, forMs: silenceMs },
        { talks: true, forMs: talkMs }
      ],
      AUDIO_DELAY_MS
    )
    const startMs = environment.nowMs

    // Act
    playArrivals(playout, arrivals, silenceMs + talkMs - cameraOnAtMs, true, undefined, videoDelayMs, cameraOnAtMs)

    // Assert
    const heardFromMs = environment.sourceStarts[0].when * 1_000 + OUTPUT_LATENCY_MS
    const dueMs = playout.dueAt((startMs + silenceMs - AUDIO_CHUNK_MS) * MICROS_PER_MILLI)!
    expect(playout.droppedLateAudio).toBe(0)
    expect(playout.audioBreaks()).toBe(0)
    expect(Math.abs(heardFromMs - dueMs)).toBeLessThanOrEqual(JITTER_MS)
  })
}

for (const outputStartUpMs of [0, 60, 200, 1_000]) {
  test(`a silence that begins while the output takes ${outputStartUpMs} ms to start leaves the opening buffer as small as sound does`, () => {
    // Arrange
    const largestMs = OPENING_AUDIO_SPREAD_MS + SCHEDULE_AHEAD_MS + JITTER_MS + AUDIO_CHUNK_MS
    const segments = [
      { talks: true, forMs: 3 * AUDIO_CHUNK_MS },
      { talks: false, forMs: 1_000 },
      { talks: true, forMs: 500 }
    ]
    for (let jitterPhase = 0; jitterPhase < JITTER_PHASES; jitterPhase += 1) {
      for (const joinsAt of [0, 3]) {
        reinstallWithOutputLatency(OUTPUT_LATENCY_MS)
        environment.outputStartUpMs = outputStartUpMs
        const playout = new LivePlayout((frame) => frame.close())

        // Act
        playArrivals(playout, arrivalsOf(segments, AUDIO_DELAY_MS, undefined, jitterPhase).slice(joinsAt), 0)

        // Assert
        expect(playout.bufferMs()).toBeLessThanOrEqual(largestMs)
        expect(playout.audioBreaks()).toBe(0)
      }
    }
  })
}

test('with late samples dropped, a picture that opens the clock before the output reports its latency leaves the sound after the silence whole', () => {
  // Arrange
  environment.outputStartUpMs = 500
  const playout = new LivePlayout((frame) => frame.close())
  playout.setLateSamples('drop')
  const segments = [
    { talks: false, forMs: 1_500 },
    { talks: true, forMs: 500 }
  ]

  // Act
  playArrivals(playout, arrivalsOf(segments, AUDIO_DELAY_MS), 2_000, true, undefined, 20)

  // Assert
  expect(playout.droppedLateAudio).toBe(0)
})

test('a clock opened in a silence neither closes nor moves back before the sound resumes', () => {
  // Arrange
  const origins: (number | undefined)[] = []
  const playout = new LivePlayout(
    (frame) => frame.close(),
    (origin) => origins.push(origin && origin.atMs - origin.captureMicros / MICROS_PER_MILLI)
  )

  // Act
  playArrivals(playout, arrivalsOf([{ talks: false, forMs: 3_000 }], AUDIO_DELAY_MS), 3_000, true)

  // Assert: the sound an added audio track has already placed on it would play over the sound that follows
  expect(origins).not.toContain(undefined)
  expect(origins).toEqual(origins.toSorted((left, right) => left! - right!))
})

test('a lost first silent frame leaves the next one to end the repetition, uncounted', () => {
  // Arrange
  const playout = roomyPlayout()
  const segments = [
    { talks: true, forMs: 2_000 },
    { talks: false, forMs: 1_000 },
    { talks: true, forMs: 1_000 }
  ]
  const firstSilent = 2_000 / AUDIO_CHUNK_MS

  // Act
  playArrivals(
    playout,
    arrivalsOf(segments, AUDIO_DELAY_MS, (index) => index === firstSilent),
    4_000
  )

  // Assert
  expect(playout.audioConcealedMs()).toBe(0)
  expect(playout.audioBreaks()).toBe(0)
})

test('a silent frame that arrives after the sound that ended its silence is ignored', () => {
  // Arrange
  const playout = new LivePlayout((frame) => frame.close())
  const arrivals = arrivalsOf([{ talks: true, forMs: 2_000 }], AUDIO_DELAY_MS)
  playArrivals(playout, arrivals.slice(0, 50), 1_000)

  // Act
  playout.playAudio(fakeAudioData(SAMPLE_RATE, 960), arrivals[40].captureMicros, true)
  playArrivals(playout, arrivals.slice(50, 52), 40)
  environment.advanceTo(environment.nowMs + 1_000)
  playArrivals(playout, [{ ...arrivals[53], atMs: environment.nowMs }], 20)

  // Assert: the audio lost after it is still a loss
  expect(playout.audioConcealedMs()).toBeGreaterThan(0)
  expect(playout.audioBreaks()).toBe(1)
})

test('a buffer above its target is shed in the silence instead of from the words after it', () => {
  // Arrange: a delay spike grows the buffer, and leaves the 10 s window during the silence
  const playout = new LivePlayout((frame) => frame.close())
  const segments = [
    { talks: true, forMs: SETTLE_MS },
    { talks: false, forMs: SETTLE_MS },
    { talks: true, forMs: 1_000 }
  ]
  const arrivals = arrivalsOf(segments, AUDIO_DELAY_MS)
  const spikeAt = SETTLE_MS / AUDIO_CHUNK_MS - 20
  const stalledUntilMs = arrivals[spikeAt].captureMicros / MICROS_PER_MILLI + 300
  for (const arrival of arrivals.slice(spikeAt)) {
    arrival.atMs = Math.max(arrival.atMs, stalledUntilMs)
  }
  const silenceAt = SETTLE_MS / AUDIO_CHUNK_MS
  const words = 1_000 / AUDIO_CHUNK_MS + 1

  // Act
  playArrivals(playout, arrivals.slice(0, silenceAt), 0)
  const grownMs = playout.bufferMs()!
  playArrivals(playout, arrivals.slice(silenceAt, -words), 0)

  // Assert
  expect(grownMs - playout.bufferMs()!).toBeGreaterThan(50)
  expect(playout.bufferMs()! - playout.targetBufferMs()).toBeLessThanOrEqual(CATCH_UP_EXCESS_MS)
  expect(playout.audioBreaks()).toBe(0)
})

test('a frame held back past its time by a stalled microphone leaves the clock and the words after it alone', () => {
  // Arrange
  const playout = roomyPlayout()
  const segments = [
    { talks: true, forMs: SETTLE_MS },
    { talks: false, forMs: 1_000 },
    { talks: true, forMs: 1_000 }
  ]
  const arrivals = arrivalsOf(segments, AUDIO_DELAY_MS)
  const words = 1_000 / AUDIO_CHUNK_MS
  playArrivals(playout, arrivals.slice(0, -words - 1), 0)
  const stallMs = 300
  const late = arrivals.slice(-words - 1).map((frame, index) => ({
    ...frame,
    atMs: frame.atMs + stallMs,
    captureMicros: frame.captureMicros + (index === 0 ? 0 : stallMs * MICROS_PER_MILLI)
  }))
  const dueMs = playout.dueAt(late[0].captureMicros)!
  const startsBefore = environment.sourceStarts.length

  // Act
  playArrivals(playout, late, 0)

  // Assert: only the late frame, whose time had passed, is not heard
  expect(playout.dueAt(late[0].captureMicros)).toBeCloseTo(dueMs)
  expect(environment.sourceStarts.length - startsBefore).toBe(words)
  expect(playout.audioBreaks()).toBe(0)
})

test('a buffer that turns out too large as a short silence begins does not play the next words over the last ones', () => {
  // Arrange: the delay spike that grew the buffer leaves the 10 s window between the last word and the silence
  const playout = new LivePlayout((frame) => frame.close())
  const lastArrivalMs = environment.nowMs + SETTLE_MS - AUDIO_CHUNK_MS + AUDIO_DELAY_MS
  const spikeEndsMs = lastArrivalMs - 10_000 + AUDIO_CHUNK_MS / 2
  const arrivals = arrivalsOf(
    [
      { talks: true, forMs: SETTLE_MS },
      { talks: false, forMs: 2 * AUDIO_CHUNK_MS },
      { talks: true, forMs: 1_000 }
    ],
    AUDIO_DELAY_MS
  ).map((frame) => {
    const atMs = frame.captureMicros / MICROS_PER_MILLI + AUDIO_DELAY_MS + (frame.silent ? AUDIO_CHUNK_MS : 0)
    return { ...frame, atMs: atMs < spikeEndsMs && atMs > spikeEndsMs - 300 ? spikeEndsMs : atMs }
  })

  // Act
  playArrivals(playout, arrivals, 0)

  // Assert: from the second before the silence on
  const startsMs = environment.sourceStarts.slice(-2_000 / AUDIO_CHUNK_MS).map(({ when }) => when * 1_000)
  const closest = Math.min(...startsMs.slice(1).map((startMs, index) => startMs - startsMs[index]))
  expect(closest).toBeGreaterThan(AUDIO_CHUNK_MS - 1)
})

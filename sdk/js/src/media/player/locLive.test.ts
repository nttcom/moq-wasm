import { expect, test } from '@playwright/test'
import { type DecodedFrameIds, LocLive } from './locLive'
import { FakeMediaEnvironment, fakeVideoFrame } from './testing/fakeMediaEnvironment'
import { type FakeWorker, collectFakeWorkers } from './testing/fakeWorker'

const CAPTURE_MICROS = 1_000_000
const LATER_CAPTURE_MICROS = 2_000_000
const WARMUP_MS = 400
const HOLD_POLICY = { minimumMs: 400, maximumMs: Number.POSITIVE_INFINITY }

type TimelineMessage = {
  type: 'timeline'
  captureMicros?: number
  dueAtUnixMs?: number
  handOverAtUnixMs?: number
}

let environment: FakeMediaEnvironment
const workers = collectFakeWorkers()

test.beforeEach(() => {
  environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
})

test.afterEach(() => {
  environment.uninstall()
})

function createLocLive(): {
  live: LocLive
  videoWorker: FakeWorker
  audioWorker: FakeWorker
} {
  const live = new LocLive(
    {} as HTMLVideoElement,
    { getContext: () => null } as unknown as HTMLCanvasElement,
    'canvas',
    { onPresented() {}, onFrameShown() {}, onKeyFrameNeeded() {} },
    () => undefined
  )
  return { live, videoWorker: workers[0], audioWorker: workers[1] }
}

function anchorWithVideo(live: LocLive, captureMicros: number): void {
  live.playout.presentVideo(fakeVideoFrame(captureMicros), environment.nowMs)
  environment.advanceTo(environment.nowMs + WARMUP_MS)
}

function timelines(worker: FakeWorker): TimelineMessage[] {
  return worker.messages.filter(
    (message): message is TimelineMessage =>
      typeof message === 'object' && message !== null && (message as { type?: unknown }).type === 'timeline'
  )
}

test('the origin goes only to the audio worker while video hold is zero', () => {
  // Arrange
  const { live, videoWorker, audioWorker } = createLocLive()

  // Act
  anchorWithVideo(live, CAPTURE_MICROS)

  // Assert
  expect(timelines(videoWorker)).toEqual([])
  expect(timelines(audioWorker).at(-1)).toMatchObject({ type: 'timeline', captureMicros: CAPTURE_MICROS })
})

test('a hold turned on mid-playback sends the next origin to the video worker', () => {
  // Arrange
  const { live, videoWorker, audioWorker } = createLocLive()
  anchorWithVideo(live, CAPTURE_MICROS)

  // Act
  live.setBufferPolicy(HOLD_POLICY)
  anchorWithVideo(live, LATER_CAPTURE_MICROS)

  // Assert
  expect(timelines(audioWorker).at(-1)).toMatchObject({ type: 'timeline', captureMicros: LATER_CAPTURE_MICROS })
  expect(timelines(videoWorker).at(-1)).toMatchObject({ type: 'timeline', captureMicros: LATER_CAPTURE_MICROS })
  expect(timelines(videoWorker).some((message) => message.captureMicros === CAPTURE_MICROS)).toBe(false)
})

function postDecodedFrames(live: LocLive, videoWorker: FakeWorker, count: number): void {
  live.playout.setAudioVideoSync('independent')
  live.playout.setPaused(true)
  for (let timestamp = 1; timestamp <= count; timestamp += 1) {
    videoWorker.post({
      type: 'frame',
      frame: fakeVideoFrame(timestamp),
      groupId: 1n,
      objectId: BigInt(timestamp),
      receivedAtUnixMs: 0
    })
  }
}

test('a recent frame still finds its ids after older frames are dropped', () => {
  // Arrange
  const shown: { ids: DecodedFrameIds | undefined; captureMicros: number }[] = []
  const live = new LocLive(
    {} as HTMLVideoElement,
    { getContext: () => null } as unknown as HTMLCanvasElement,
    'canvas',
    {
      onPresented() {},
      onFrameShown: (ids, captureMicros) => shown.push({ ids, captureMicros }),
      onKeyFrameNeeded() {}
    },
    () => undefined
  )
  postDecodedFrames(live, workers[0], 1025)
  live.playout.setPaused(false)

  // Act
  for (const timestamp of [1, 1025]) {
    live.playout.presentVideo(fakeVideoFrame(timestamp), environment.nowMs)
    environment.advanceTo(environment.nowMs)
  }

  // Assert
  expect(shown).toEqual([
    { ids: undefined, captureMicros: 1 },
    { ids: { groupId: 1n, objectId: 1025n }, captureMicros: 1025 }
  ])
})

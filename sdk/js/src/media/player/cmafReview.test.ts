import { expect, test } from '@playwright/test'
import { MseSink } from '../internal/mseSink'
import { FakeMediaSource, installFakeMediaSource } from '../testing/fakeMediaSource'
import { CmafReview } from './cmafReview'
import type { ReviewFrame } from './rewind'
import { FakeMediaEnvironment } from './testing/fakeMediaEnvironment'

const VIDEO = { mimeType: 'video/mp4; codecs="avc1.42C01F"', initSegment: new Uint8Array([0]) }
const AUDIO = { mimeType: 'audio/mp4; codecs="opus"', initSegment: new Uint8Array([0]) }
const FRAME = { data: new Uint8Array([1]) } as ReviewFrame
const HAVE_METADATA = 1
const HAVE_CURRENT_DATA = 2

function fakeElement() {
  return {
    srcObject: null,
    muted: false,
    position: 0,
    seeks: 0,
    get currentTime() {
      return this.position
    },
    set currentTime(seconds: number) {
      this.position = seconds
      this.seeks += 1
    },
    readyState: 4,
    ended: false,
    plays: 0,
    set src(_url: string) {
      queueMicrotask(() => FakeMediaSource.opened!.open())
    },
    removeAttribute: () => undefined,
    load: () => FakeMediaSource.opened!.detach(),
    async play() {
      this.plays += 1
    }
  }
}

async function openReview() {
  const element = fakeElement()
  const review = new CmafReview()
  review.sink = await MseSink.open(element as unknown as HTMLVideoElement, { video: VIDEO, audio: AUDIO })
  const source = FakeMediaSource.opened!
  const [video, audio] = source.sourceBuffers
  return { element, review, source, video, audio }
}

/// Lets the review look at its sink again.
async function poll(environment: FakeMediaEnvironment): Promise<void> {
  environment.advanceTo(environment.nowMs + 200)
  for (let turn = 0; turn < 20; turn += 1) {
    await Promise.resolve()
  }
}

test.beforeAll(() => installFakeMediaSource())

test('a review whose audio never arrives takes no window past the one it may need to start', async () => {
  // Arrange: the audio buffer holds its init segment only, so the element never starts
  const { review, video, audio } = await openReview()
  video.finishAppend(0)
  audio.updating = false
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  let taken = 0
  let current = true

  // Act: windows of 5 s of video and no audio, each appended at once
  const feeding = (async () => {
    while (current && taken < 20) {
      const appended = review.append([FRAME], [], () => current)
      video.finishAppend((taken + 1) * 5)
      if (await appended) {
        taken += 1
      }
    }
  })()
  for (let polls = 0; polls < 20; polls += 1) {
    await poll(environment)
  }

  const takenWhileCurrent = taken
  current = false
  await poll(environment)
  await feeding
  environment.uninstall()

  // Assert
  expect(takenWhileCurrent).toBe(2)
  review.close()
})

test('a review stalled where its audio ran out ends the stream so the rest plays', async () => {
  // Arrange: 10 s of video and 0.65 s of audio, played up to where the audio ends
  const { element, review, source, video, audio } = await openReview()
  video.finishAppend(0)
  audio.finishAppend(0)
  let resolved = false
  const appended = review
    .append([FRAME], [FRAME], () => true)
    .then(() => {
      resolved = true
    })
  video.finishAppend(10)
  audio.finishAppend(0.65)
  element.currentTime = 0.65

  // Act
  element.readyState = HAVE_CURRENT_DATA

  // Assert: the element plays on, and the next window is taken as it does
  await expect.poll(() => source.readyState).toBe('ended')
  expect(resolved).toBe(false)
  element.currentTime = 3
  await appended
  review.close()
})

test('a review keeps its stream open while an element with buffered data seeks', async () => {
  // Arrange: both buffers cover the position, and `readyState` is low as during the seek that starts playback
  const { element, review, source, video, audio } = await openReview()
  video.finishAppend(0)
  audio.finishAppend(0)
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  let current = true
  const appended = review.append([FRAME], [FRAME], () => current)
  video.finishAppend(10)
  audio.finishAppend(10)
  element.readyState = HAVE_METADATA

  // Act
  await poll(environment)
  const streamState = source.readyState
  current = false
  await poll(environment)
  await appended
  environment.uninstall()

  // Assert
  expect(streamState).toBe('open')
  review.close()
})

test('a review resumes an element that played out an early end before the next window came', async () => {
  // Arrange: the stream was ended where the audio ran out, and the element reached its end
  const { element, review, source, video, audio } = await openReview()
  video.finishAppend(10)
  audio.finishAppend(1)
  source.endOfStream()
  element.currentTime = 10
  element.ended = true
  element.plays = 0
  element.seeks = 0

  // Act: Chromium says `ended` until a seek
  const appended = review.append([FRAME], [], () => true)
  video.finishAppend(15)

  // Assert: a seek in place comes before `play`, which would otherwise start over
  await appended
  expect(source.readyState).toBe('open')
  expect([element.currentTime, element.seeks, element.plays]).toEqual([10, 1, 1])
  review.close()
})

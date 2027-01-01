import { expect, test } from '@playwright/test'
import { FakeMediaSource, installFakeMediaSource } from '../testing/fakeMediaSource'
import { MseSink } from './mseSink'

function fakeElement(): HTMLVideoElement {
  return {
    srcObject: null,
    muted: false,
    currentTime: 0,
    set src(_url: string) {
      queueMicrotask(() => FakeMediaSource.opened!.open())
    },
    removeAttribute: () => undefined,
    load: () => FakeMediaSource.opened!.detach(),
    play: async () => undefined
  } as unknown as HTMLVideoElement
}

test.beforeAll(() => installFakeMediaSource())

test('closing a sink while it appends leaves the aborted append alone', async () => {
  // Arrange: the init segment is still being appended
  const sink = await MseSink.open(fakeElement(), {
    video: { mimeType: 'video/mp4; codecs="avc1.42C01F"', initSegment: new Uint8Array([0]) }
  })

  // Act
  const close = () => sink.close()

  // Assert
  expect(close).not.toThrow()
  expect(sink.bufferedEnd()).toBeUndefined()
})

const VIDEO = { mimeType: 'video/mp4; codecs="avc1.42C01F"', initSegment: new Uint8Array([0]) }

test('a sink asked to start past the end of its stream starts at the end', async () => {
  // Arrange: as a seek to Number.POSITIVE_INFINITY in a video-only recording does
  const element = fakeElement()
  const sink = await MseSink.open(element, { video: VIDEO, startAtSeconds: Number.POSITIVE_INFINITY })
  FakeMediaSource.opened!.sourceBuffers[0].finishAppend(4)

  // Act
  sink.finish()

  // Assert: an element refuses a position that is not finite
  expect(element.currentTime).toBe(4)
  sink.close()
})

test('a fragment the buffer refuses does not leave the sink appending', async () => {
  // Arrange: two fragments wait behind the init segment
  const sink = await MseSink.open(fakeElement(), { video: VIDEO })
  const [buffer] = FakeMediaSource.opened!.sourceBuffers
  sink.appendVideo(new Uint8Array([1]))
  sink.appendVideo(new Uint8Array([2]))
  buffer.full = true

  // Act: the first of them is refused once the init segment is in
  expect(() => buffer.finishAppend(4)).toThrow('The SourceBuffer is full.')

  // Assert
  expect(sink.appending).toBe(false)
  sink.close()
})

test('a sink does not end its stream before the updateend that takes the next fragment', async () => {
  // Arrange: a fragment waits behind the init segment
  const sink = await MseSink.open(fakeElement(), { video: VIDEO })
  const [buffer] = FakeMediaSource.opened!.sourceBuffers
  sink.appendVideo(new Uint8Array([1]))

  // Act: the init segment is in, and its updateend is still to come
  buffer.updating = false
  sink.finish()

  // Assert
  expect(sink.appending).toBe(true)
  expect(FakeMediaSource.opened!.readyState).toBe('open')
  sink.close()
})

test('a sink whose element failed takes no more fragments', async () => {
  // Arrange: a fragment the element could not decode
  const element = fakeElement()
  const sink = await MseSink.open(element, { video: VIDEO })
  const [buffer] = FakeMediaSource.opened!.sourceBuffers
  buffer.finishAppend(4)
  Object.assign(element, { error: { code: 3 } })

  // Act: a browser throws on this append
  sink.appendVideo(new Uint8Array([1]))

  // Assert
  expect(buffer.updating).toBe(false)
  sink.close()
})

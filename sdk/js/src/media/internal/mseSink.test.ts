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

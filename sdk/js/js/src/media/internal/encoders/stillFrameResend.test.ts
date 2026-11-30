import { expect, test } from '@playwright/test'
import { RESEND_AFTER_MS, StillFrameResend, capturesOnlyOnChange } from './stillFrameResend'

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

/// A `VideoFrame` that counts its open clones.
class FakeFrame {
  constructor(
    readonly timestamp: number,
    readonly open: { count: number } = { count: 1 }
  ) {}

  clone(): VideoFrame {
    this.open.count++
    return new FakeFrame(this.timestamp, this.open) as unknown as VideoFrame
  }

  close(): void {
    this.open.count--
  }
}

function newResend(nowMs: () => number = () => 0) {
  const resent: { timestamp: number; picture: number }[] = []
  const resend = new StillFrameResend((frame, timestamp) => resent.push({ timestamp, picture: frame.timestamp }), nowMs)
  return { resend, resent }
}

/// Gives `frame` to `resend` as the encoder worker does, and closes it.
function arrive(resend: StillFrameResend, frame: FakeFrame): void {
  resend.arrived(frame as unknown as VideoFrame)
  frame.close()
}

test('a frame stands still past the wait and is resent, stamped by the time since it arrived', async () => {
  // Arrange
  let nowMs = 1_000
  const { resend, resent } = newResend(() => nowMs)
  arrive(resend, new FakeFrame(5_000_000))
  nowMs += RESEND_AFTER_MS

  // Act
  await sleep(RESEND_AFTER_MS + 50)

  // Assert
  expect(resent).toEqual([{ timestamp: 5_000_000 + RESEND_AFTER_MS * 1000, picture: 5_000_000 }])
  resend.stop()
})

test('a source that brings frames faster than the wait gets no resend', async () => {
  // Arrange
  const { resend, resent } = newResend()

  // Act
  for (let index = 0; index < 6; index++) {
    arrive(resend, new FakeFrame(index * 100_000))
    await sleep(RESEND_AFTER_MS / 2)
  }

  // Assert
  expect(resent).toEqual([])
  resend.stop()
})

test('a newer frame restarts the wait and is the picture resent', async () => {
  // Arrange
  const { resend, resent } = newResend()
  arrive(resend, new FakeFrame(1))
  await sleep(RESEND_AFTER_MS / 2)

  // Act
  arrive(resend, new FakeFrame(2))
  await sleep(RESEND_AFTER_MS / 2 + 50)
  const beforeWait = resent.length
  await sleep(RESEND_AFTER_MS)

  // Assert
  expect(beforeWait).toBe(0)
  expect(resent.map(({ picture }) => picture)).toEqual([2])
  resend.stop()
})

test('each frame closes the clone held before it, and stop closes the last and ends the resends', async () => {
  // Arrange
  const { resend, resent } = newResend()
  const first = new FakeFrame(1)
  const second = new FakeFrame(2)
  arrive(resend, first)
  arrive(resend, second)
  const openBeforeStop = [first.open.count, second.open.count]

  // Act
  resend.stop()
  arrive(resend, new FakeFrame(3))
  await sleep(RESEND_AFTER_MS + 50)

  // Assert
  expect(openBeforeStop).toEqual([0, 1])
  expect(second.open.count).toBe(0)
  expect(resent).toEqual([])
})

/// A `MediaStreamTrack` with `settings`, and a `canvas` for a canvas capture.
function fakeTrack(settings: MediaTrackSettings, canvas?: object): MediaStreamTrack {
  return { getSettings: () => settings, ...(canvas && { canvas }) } as unknown as MediaStreamTrack
}

test('a shared screen and a canvas capture only on change, and a camera does not', () => {
  // Arrange
  const screen = fakeTrack({ displaySurface: 'monitor', width: 1920 })
  const canvas = fakeTrack({ width: 320 }, {})
  const camera = fakeTrack({ deviceId: 'camera', width: 1280 })

  // Act / Assert
  expect([screen, canvas, camera].map(capturesOnlyOnChange)).toEqual([true, true, false])
})

import { expect, test } from '@playwright/test'
import { seededRandom } from '../../../testing/seededRandom'
import { type MonoFrame, MonoFrames } from './monoFrames'

const FRAME = 960
const SAMPLE_RATE = 48_000

function pushAll(batches: Float32Array[][], firstTimestampMicros: number): MonoFrame[] {
  const frames = new MonoFrames(FRAME, SAMPLE_RATE)
  let timestampMicros = firstTimestampMicros
  return batches.flatMap((channels) => {
    const made = frames.push(channels, timestampMicros)
    timestampMicros += (channels[0].length * 1_000_000) / SAMPLE_RATE
    return made
  })
}

test('two 10 ms stereo batches make one 20 ms mono frame stamped with the first', () => {
  // Arrange
  const left = Float32Array.from({ length: 480 }, () => 0.5)
  const right = Float32Array.from({ length: 480 }, () => -0.25)

  // Act
  const frames = pushAll(
    [
      [left, right],
      [left, right]
    ],
    1_000
  )

  // Assert
  expect(frames).toHaveLength(1)
  expect(frames[0].timestampMicros).toBe(1_000)
  expect([...new Set(frames[0].pcm)]).toEqual([0.125])
})

test('a frame is not emitted before it fills', () => {
  // Arrange
  const frames = new MonoFrames(FRAME, SAMPLE_RATE)

  // Act
  const made = frames.push([new Float32Array(FRAME - 1)], 0)

  // Assert
  expect(made).toEqual([])
  expect(frames.atFrameStart).toBe(false)
})

test('the frames and their timestamps do not depend on how the samples are batched', () => {
  // Arrange: one mono stream cut at random points, lengths biased to frame edges and to 1 sample
  const random = seededRandom(0xd5ed)
  for (let run = 0; run < 100; run += 1) {
    const total = FRAME * (1 + Math.floor(random() * 6)) + Math.floor(random() * FRAME)
    const samples = Float32Array.from({ length: total }, () => random() * 2 - 1)
    const cuts: Float32Array[][] = []
    for (let start = 0; start < total;) {
      const edge = [1, FRAME - 1, FRAME, FRAME + 1, 480][Math.floor(random() * 5)]
      const length = Math.min(total - start, random() < 0.5 ? edge : 1 + Math.floor(random() * 2 * FRAME))
      cuts.push([samples.subarray(start, start + length)])
      start += length
    }

    // Act
    const batched = pushAll(cuts, 5_000_000)
    const whole = pushAll([[samples]], 5_000_000)

    // Assert: whole frames only, 20 ms apart, the same samples however cut
    expect(batched).toHaveLength(Math.floor(total / FRAME))
    expect(batched).toEqual(whole)
    batched.forEach((frame, index) => {
      expect(frame.timestampMicros).toBe(5_000_000 + index * 20_000)
      expect(frame.pcm).toEqual(samples.subarray(index * FRAME, (index + 1) * FRAME))
    })
  }
})

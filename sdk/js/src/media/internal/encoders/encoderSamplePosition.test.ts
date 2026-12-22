import { expect, test } from '@playwright/test'
import { CaptureTimestamps } from './captureTimestamps'
import { EncoderSamplePosition } from './encoderSamplePosition'

const FRAME_MICROS = 10_000

function input(timestamp: number): { timestamp: number; numberOfFrames: number; sampleRate: number } {
  return { timestamp, numberOfFrames: 480, sampleRate: 48_000 }
}

function encodedChunk(timestamp: number): EncodedAudioChunk {
  return {
    type: 'key',
    timestamp,
    duration: 2 * FRAME_MICROS,
    byteLength: 0,
    copyTo: () => {}
  } as unknown as EncodedAudioChunk
}

test('positions follow the samples, not a jump in the input timestamps', () => {
  // Arrange
  const position = new EncoderSamplePosition()

  // Act
  const positions = [input(5_000_000), input(5_010_000), input(7_020_000)].map(
    (audio) => position.take(audio).positionMicros
  )

  // Assert
  expect(positions).toEqual([5_000_000, 5_010_000, 5_020_000])
})

test('a reset starts the positions from the next input', () => {
  // Arrange
  const position = new EncoderSamplePosition()
  position.take(input(5_000_000))

  // Act
  position.reset()

  // Assert
  expect(position.take(input(9_000_000))).toEqual({ positionMicros: 9_000_000, gapMicros: 0 })
})

test('outputs after input gaps keep their true time and a second gap accumulates', () => {
  // Arrange: inputs every 10 ms of wall clock; their timestamps jump 400 ms after the 10th and 300 ms after the 20th
  let nowMicros = 0
  const captureTimestamps = new CaptureTimestamps(() => nowMicros)
  const position = new EncoderSamplePosition()
  for (let index = 0; index < 30; index++) {
    nowMicros = index * FRAME_MICROS
    const timestamp = index * FRAME_MICROS + (index >= 10 ? 400_000 : 0) + (index >= 20 ? 300_000 : 0)
    const { positionMicros, gapMicros } = position.take(input(timestamp))
    captureTimestamps.recordCapture(positionMicros, gapMicros)
  }

  // Act: the encoder stamps outputs from the sample count, ignoring the timestamp jumps
  const restamped = Array.from({ length: 30 }, (_, index) =>
    captureTimestamps.restamp(encodedChunk(index * FRAME_MICROS))
  )

  // Assert: outputs before the gap are unchanged, and each gap shifts every later output
  expect(restamped[9].init.timestamp).toBe(90_000)
  expect(restamped[10].init.timestamp).toBe(100_000 + 400_000)
  expect(restamped[20].init.timestamp).toBe(200_000 + 400_000 + 300_000)
})

test('timestamp jitter up to 20 ms adds no gap', () => {
  // Arrange
  const position = new EncoderSamplePosition()
  position.take(input(5_000_000))

  // Act
  const gaps = [5_030_000, 5_020_000, 5_050_000, 5_040_000].map(
    (timestamp) => position.take(input(timestamp)).gapMicros
  )

  // Assert
  expect(gaps).toEqual([0, 0, 0, 0])
})

test('gaps are still counted after the input clock restarts near zero', () => {
  // Arrange: as in Chrome, the first two inputs are on the page's clock and the third restarts it
  const position = new EncoderSamplePosition()

  // Act: 400 ms are lost before the fifth input
  const gaps = [5_000_000, 5_010_000, 16_000, 26_000, 436_000, 446_000].map(
    (timestamp) => position.take(input(timestamp)).gapMicros
  )

  // Assert
  expect(gaps).toEqual([0, 0, 0, 0, 400_000, 400_000])
})

test('a reset zeroes the gap', () => {
  // Arrange
  const position = new EncoderSamplePosition()
  position.take(input(5_000_000))
  position.take(input(5_410_000))

  // Act
  position.reset()

  // Assert
  expect(position.take(input(9_000_000))).toEqual({ positionMicros: 9_000_000, gapMicros: 0 })
})

test('an output after a capture gap gets the capture time of its own input', () => {
  // Arrange: inputs every 10 ms of wall clock; their timestamps jump 2 s after the 100th
  let nowMicros = 0
  const captureTimestamps = new CaptureTimestamps(() => nowMicros)
  const position = new EncoderSamplePosition()
  for (let index = 0; index < 300; index++) {
    nowMicros = index * FRAME_MICROS
    const timestamp = index * FRAME_MICROS + (index >= 100 ? 2_000_000 : 0)
    const { positionMicros, gapMicros } = position.take(input(timestamp))
    captureTimestamps.recordCapture(positionMicros, gapMicros)
  }

  // Act: the encoder stamps the output of inputs 298-299 from the samples encoded since the first input, ignoring the 2 s jump
  const { captureTimestampMicros } = captureTimestamps.restamp(encodedChunk(298 * FRAME_MICROS))

  // Assert
  expect(captureTimestampMicros).toBe(298 * FRAME_MICROS)
})

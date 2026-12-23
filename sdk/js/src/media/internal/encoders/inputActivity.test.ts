import { expect, test } from '@playwright/test'
import { InputActivity } from './inputActivity'

const SAMPLE_RATE = 48_000

function input(value: (index: number) => number, numberOfFrames: number, sampleRate = SAMPLE_RATE): AudioData {
  return {
    sampleRate,
    numberOfFrames,
    numberOfChannels: 1,
    copyTo: (plane: Float32Array) => plane.forEach((_, index) => (plane[index] = value(index)))
  } as unknown as AudioData
}

const silence = () => 0
const loud = (index: number) => (index % 2 === 0 ? 0.3 : -0.3)

test('an output is active when the 20 ms it was encoded from are, however the input was cut', () => {
  for (const inputFrames of [128, 480, 960, 2_048]) {
    // Arrange: 200 ms of silence, then sound from 200 ms on
    const activity = new InputActivity()
    const soundFrom = (SAMPLE_RATE * 200) / 1_000
    const originMicros = 5_000_000

    // Act
    for (let at = 0; at < SAMPLE_RATE / 2; at += inputFrames) {
      const audio = input((index) => (at + index < soundFrom ? 0 : loud(index)), inputFrames)
      activity.push(audio, originMicros + (at * 1_000_000) / SAMPLE_RATE)
    }
    const active = Array.from({ length: 20 }, (_, index) =>
      activity.takeActive(originMicros + index * 20_000 + 1 - (index % 3), 20_000)
    )

    // Assert
    expect(active).toEqual(Array.from({ length: 20 }, (_, index) => index >= 10))
  }
})

test('an output with no scored input counts as sound', () => {
  // Arrange: 8 kHz is not scored, and a reset forgets what was
  const narrow = new InputActivity()
  const reset = new InputActivity()

  // Act
  narrow.push(input(silence, 160, 8_000), 0)
  reset.push(input(silence, 960), 0)
  reset.reset()

  // Assert
  expect(narrow.takeActive(0, 20_000)).toBe(true)
  expect(reset.takeActive(0, 20_000)).toBe(true)
})

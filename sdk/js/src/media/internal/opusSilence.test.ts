import { expect, test } from '@playwright/test'
import { isOpusSilence, opusSilenceLike } from './opusSilence'

test('the silent packet of every Opus packet is one frame of its mode and reads as silence', () => {
  for (let toc = 0; toc <= 0xff; toc += 1) {
    // Arrange
    const packet = Uint8Array.of(toc, 1, 2, 3)

    // Act
    const silence = opusSilenceLike(packet)

    // Assert: the configuration and stereo bits stay, and frame count code 0 means one frame
    expect([...silence]).toEqual([toc & 0xfc])
    expect(isOpusSilence('opus', silence.byteLength)).toBe(true)
  }
})

test('audio, an empty object and another codec are not Opus silence', () => {
  // Act / Assert
  expect(isOpusSilence('opus', 3)).toBe(false)
  expect(isOpusSilence('opus', 0)).toBe(false)
  expect(isOpusSilence('pcm-alaw', 1)).toBe(false)
  expect(isOpusSilence(undefined, 1)).toBe(false)
})

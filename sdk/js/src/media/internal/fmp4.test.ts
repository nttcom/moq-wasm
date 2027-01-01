import { expect, test } from '@playwright/test'
import { seededRandom } from '../../testing/seededRandom'
import { fmp4Fragment, fmp4InitSegment } from '../testing/fmp4Fixtures'
import { fragmentCaptureMicros, mediaTimescale } from './fmp4'

const CAPTURE_SECONDS = 1_759_924_100n

for (const version of [0, 1] as const) {
  test(`the timescale of an init segment with a version ${version} mdhd is read`, () => {
    // Act / Assert
    expect(mediaTimescale(fmp4InitSegment(48_000, version))).toBe(48_000)
  })
}

test('a fragment decoding at a wall-clock time gives its capture time', () => {
  // Act
  const captureMicros = fragmentCaptureMicros(fmp4Fragment(CAPTURE_SECONDS * 48_000n + 24_000n), 48_000)

  // Assert
  expect(captureMicros).toBe(1_759_924_100_500_000)
})

test('a fragment decoding from a start of its own has no capture time', () => {
  // Act / Assert
  expect(fragmentCaptureMicros(fmp4Fragment(960n, 0), 48_000)).toBeUndefined()
})

test('bytes that are not boxes have neither', () => {
  // Arrange
  const bytes = new Uint8Array([0, 0, 0, 1, 9, 9, 9, 9, 9])

  // Act / Assert
  expect([mediaTimescale(bytes), fragmentCaptureMicros(bytes, 48_000)]).toEqual([undefined, undefined])
})

test('any wall-clock decode time in any timescale is read back to within a tick, and no bytes throw', () => {
  const random = seededRandom(1)
  for (let round = 0; round < 500; round += 1) {
    // Arrange
    const timescale = 1 + Math.floor(random() * 10_000_000)
    const captureMicros = 1_000_000_000_000_000n + BigInt(Math.floor(random() * 1e15))
    const fragment = fmp4Fragment((captureMicros * BigInt(timescale)) / 1_000_000n)
    const cut = fragment.subarray(0, Math.floor(random() * fragment.length))
    const noise = Uint8Array.from({ length: 64 }, () => Math.floor(random() * 256))

    // Act
    const read = fragmentCaptureMicros(fragment, timescale)

    // Assert: the ticks of a wall-clock time round down, so the start may round below the threshold
    const tickMicros = 1_000_000 / timescale
    if (captureMicros - BigInt(Math.ceil(tickMicros)) >= 1_000_000_000_000_000n) {
      expect(Math.abs(Number(captureMicros) - (read ?? 0))).toBeLessThanOrEqual(tickMicros + 1)
    }
    expect(() => [fragmentCaptureMicros(cut, timescale), fragmentCaptureMicros(noise, timescale)]).not.toThrow()
    expect(() => [mediaTimescale(cut), mediaTimescale(noise)]).not.toThrow()
  }
})

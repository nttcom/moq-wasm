import { expect, test } from '@playwright/test'
import { AUDIO_LEVEL_ID, TIMESCALE_ID, TIMESTAMP_ID, VIDEO_CONFIG_ID, readLocHeader } from './loc'
import { buildLocHeader } from './testing/locHeader'

test('the capture time and video config round-trip as LOC-04 properties', () => {
  const meta = { timestampMicros: 1_700_000_000_000_000, videoConfig: Uint8Array.of(1, 0x42) }

  const header = buildLocHeader(meta)

  expect(header).toEqual([
    { id: TIMESTAMP_ID, value: { varint: meta.timestampMicros } },
    { id: VIDEO_CONFIG_ID, value: { bytes: meta.videoConfig } }
  ])
  expect(readLocHeader(header)).toEqual(meta)
})

test('a Timestamp with a Timescale is read as media time in microseconds', () => {
  const header = [
    { id: TIMESCALE_ID, value: { varint: 48_000 } },
    { id: TIMESTAMP_ID, value: { varint: 96_000 } }
  ]

  const meta = readLocHeader(header)

  expect(meta).toEqual({ timestampMicros: 2_000_000, mediaTime: true })
})

test('a media time between two microseconds is rounded down to a whole one', () => {
  // Arrange: one 29.97 fps frame at the 90 kHz video clock
  const header = [
    { id: TIMESCALE_ID, value: { varint: 90_000 } },
    { id: TIMESTAMP_ID, value: { varint: 3_003 } }
  ]

  expect(readLocHeader(header).timestampMicros).toBe(33_366)
})

test('a Timestamp with a Timescale of 0 is not read', () => {
  const header = [
    { id: TIMESCALE_ID, value: { varint: 0 } },
    { id: TIMESTAMP_ID, value: { varint: 96_000 } }
  ]

  expect(readLocHeader(header).timestampMicros).toBeUndefined()
})

test('an Audio Level without the V bit is read as a level without voice activity', () => {
  const header = [{ id: AUDIO_LEVEL_ID, value: { varint: 90 } }]

  expect(readLocHeader(header).audioLevel).toEqual({ level: 90, voiceActivity: false })
})

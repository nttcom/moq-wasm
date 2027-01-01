import { expect, test } from '@playwright/test'
import { parseTrackerRecord } from './recordWire'

test('parseTrackerRecord returns boxes and movement seconds', () => {
  const body = {
    prompt: [7, 0],
    boxes: [
      [0, [0.1, 0.2, 0.8, 0.9]],
      [1, [0, 0, 1, 1]]
    ],
    pan_seconds: -1.48,
    tilt_seconds: 0,
    sweep: null
  }

  const record = parseTrackerRecord(body)

  expect(record).toEqual({
    boxes: [
      [0, [0.1, 0.2, 0.8, 0.9]],
      [1, [0, 0, 1, 1]]
    ],
    panSeconds: -1.48,
    tiltSeconds: 0
  })
})

test('parseTrackerRecord accepts a not visible answer', () => {
  const body = { boxes: 'not visible', pan_seconds: 0, tilt_seconds: 0 }

  const record = parseTrackerRecord(body)

  expect(record).toEqual({ boxes: 'not visible', panSeconds: 0, tiltSeconds: 0 })
})

test('parseTrackerRecord rejects missing, or wrong fields and non-objects', () => {
  const malformed = [
    null,
    [],
    'record',
    {},
    { pan_seconds: 0, tilt_seconds: 0 },
    { boxes: 'not visible', pan_seconds: 0 },
    { boxes: 'not visible', tilt_seconds: 0 },
    { boxes: 'not visible', pan_seconds: '0', tilt_seconds: 0 },
    { boxes: 'not visible', pan_seconds: 0, tilt_seconds: null },
    { boxes: 'other', pan_seconds: 0, tilt_seconds: 0 },
    { boxes: null, pan_seconds: 0, tilt_seconds: 0 },
    { boxes: {}, pan_seconds: 0, tilt_seconds: 0 },
    { boxes: [0, 0, 1, 1], pan_seconds: 0, tilt_seconds: 0 },
    { boxes: [[0, [0.1, 0.2, 0.8]]], pan_seconds: 0, tilt_seconds: 0 },
    { boxes: [['0', [0.1, 0.2, 0.8, 0.9]]], pan_seconds: 0, tilt_seconds: 0 },
    { boxes: [[-1, [0.1, 0.2, 0.8, 0.9]]], pan_seconds: 0, tilt_seconds: 0 },
    { boxes: [[0.5, [0.1, 0.2, 0.8, 0.9]]], pan_seconds: 0, tilt_seconds: 0 },
    { boxes: [[0, ['0.1', 0.2, 0.8, 0.9]]], pan_seconds: 0, tilt_seconds: 0 },
    { boxes: [[0, [0.1, 0.2, 0.8, 0.9], 1]], pan_seconds: 0, tilt_seconds: 0 }
  ]

  const records = malformed.map((body) => parseTrackerRecord(body))

  expect(records).toEqual(malformed.map(() => undefined))
})

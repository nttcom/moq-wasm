import { expect, test } from '@playwright/test'
import { parseEventTimelineObject } from './eventTimeline'

const encode = (value: unknown) => new TextEncoder().encode(JSON.stringify(value))

test('a timeline object gives its records with their index and data', () => {
  // Arrange
  const timeline = [
    { T: 1_700_000_000_000, data: { role: 'user', text: 'hi' } },
    { L: [2, 3], data: ['x', 1] },
    { M: 2_500, data: null }
  ]

  // Act
  const records = parseEventTimelineObject(encode(timeline))

  // Assert
  expect(records).toEqual(timeline)
})

test('malformed input and JSON values that are not arrays give no records', () => {
  // Arrange
  const payloads = [
    new TextEncoder().encode('{'),
    new TextEncoder().encode('{"T":1,"data":{}}'),
    new TextEncoder().encode('"hello"'),
    new TextEncoder().encode('null'),
    new TextEncoder().encode('')
  ]

  // Act / Assert
  expect(payloads.map(parseEventTimelineObject)).toEqual([[], [], [], [], []])
})

test('entries that are not objects are dropped and objects are kept as they are', () => {
  // Arrange
  const object = { T: 5, data: { text: 'hello' } }
  const payload = encode([null, 5, 'text', [1, 2], object, {}, true])

  // Act
  const records = parseEventTimelineObject(payload)

  // Assert
  expect(records).toEqual([object, {}])
})

test('an empty timeline gives no records', () => {
  // Act / Assert
  expect(parseEventTimelineObject(encode([]))).toEqual([])
})

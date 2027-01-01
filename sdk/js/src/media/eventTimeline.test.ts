import { expect, test } from '@playwright/test'
import { parseEventTimelineObject } from './eventTimeline'

const encode = (value: unknown) => new TextEncoder().encode(JSON.stringify(value))

test('a timeline object gives its records with their index and data', () => {
  const timeline = [
    { T: 1_700_000_000_000, data: { role: 'user', text: 'hi' } },
    { L: [2, 3], data: ['x', 1] },
    { M: 2_500, data: null }
  ]

  const records = parseEventTimelineObject(encode(timeline))

  expect(records).toEqual(timeline)
})

test('malformed input and JSON values that are not arrays give no records', () => {
  const payloads = [
    new TextEncoder().encode('{'),
    new TextEncoder().encode('{"T":1,"data":{}}'),
    new TextEncoder().encode('"hello"'),
    new TextEncoder().encode('null'),
    new TextEncoder().encode('')
  ]

  expect(payloads.map(parseEventTimelineObject)).toEqual([[], [], [], [], []])
})

test('entries that are not objects are dropped and objects are kept as they are', () => {
  const object = { T: 5, data: { text: 'hello' } }
  const payload = encode([null, 5, 'text', [1, 2], object, {}, true])

  const records = parseEventTimelineObject(payload)

  expect(records).toEqual([object, {}])
})

test('records with an invalid present index field are dropped', () => {
  const kept = [
    { T: 0, data: null },
    { L: [0, 0], data: [1, 'x'] },
    { M: 1.5, data: { text: 'hello' } },
    {},
    { data: { nested: [true] } }
  ]
  const timeline = [
    ...kept,
    { T: '1700000000000', data: {} },
    { T: null, data: {} },
    { M: '2500', data: {} },
    { M: true, data: {} },
    { L: '[2,3]', data: {} },
    { L: [2], data: {} },
    { L: [2, 3, 4], data: {} },
    { L: [2, '3'], data: {} },
    { L: [2, null], data: {} },
    { L: { 0: 2, 1: 3 }, data: {} }
  ]

  const records = parseEventTimelineObject(encode(timeline))

  expect(records).toEqual(kept)
})

test('an empty timeline gives no records', () => {
  expect(parseEventTimelineObject(encode([]))).toEqual([])
})

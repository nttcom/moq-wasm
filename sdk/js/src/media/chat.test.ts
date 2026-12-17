import { expect, test } from '@playwright/test'
import { decodeChatPayload, encodeChatPayload, eventKindOf, eventRecords, mergeEvents } from './chat'

const encode = (value: unknown) => new TextEncoder().encode(JSON.stringify(value))

test('a live chat message is encoded as one event timeline record with T and data.text', () => {
  // Act / Assert
  expect(encodeChatPayload('hello', 1_700_000_000_000)).toBe('[{"T":1700000000000,"data":{"text":"hello"}}]')

  // Arrange
  const originalNow = Date.now
  Date.now = () => 42

  // Act / Assert: the default timestamp is Date.now()
  try {
    expect(encodeChatPayload('hello')).toBe('[{"T":42,"data":{"text":"hello"}}]')
  } finally {
    Date.now = originalNow
  }
})

test('a live chat object decodes its last record, a legacy object, and falls back to its text and now', () => {
  // Arrange
  const array = JSON.stringify([
    { T: 1, data: { text: 'first' } },
    { T: 2, data: { text: 'second' } }
  ])

  // Act / Assert: an array takes its last record
  expect(decodeChatPayload(array, 99)).toEqual({ text: 'second', timestamp: 2 })

  // Act / Assert: a legacy single object decodes too
  expect(decodeChatPayload('{"T":5,"data":{"text":"legacy"}}', 99)).toEqual({ text: 'legacy', timestamp: 5 })
  expect(decodeChatPayload('{"data":{"text":"no clock"}}', 99)).toEqual({ text: 'no clock', timestamp: 99 })

  // Act / Assert: plain text and JSON that is not a record keep the payload verbatim and use now
  for (const payload of ['hello', '{', 'null', '123', '"quoted"', '[]', '[1, 2]']) {
    expect(decodeChatPayload(payload, 99)).toEqual({ text: payload, timestamp: 99 })
  }

  // Act / Assert: a non-finite T uses now, and a legacy lowercase t is ignored
  expect(decodeChatPayload('{"T":1e999,"data":{"text":"huge"}}', 99)).toEqual({ text: 'huge', timestamp: 99 })
  expect(decodeChatPayload('{"t":123,"data":{"text":"old"}}', 99)).toEqual({ text: 'old', timestamp: 99 })

  // Act / Assert: missing, blank or non-string text keeps the raw payload
  const raw = '{"T":5,"data":{"text":"   "}}'
  expect(decodeChatPayload(raw, 99)).toEqual({ text: raw, timestamp: 5 })
  expect(decodeChatPayload('{"T":5,"data":{"text":7}}', 99)).toEqual({
    text: '{"T":5,"data":{"text":7}}',
    timestamp: 5
  })
  expect(decodeChatPayload('{"T":5,"data":"text"}', 99)).toEqual({ text: '{"T":5,"data":"text"}', timestamp: 5 })

  // Act / Assert: surrounding whitespace of a non-empty text is kept
  expect(decodeChatPayload('{"T":5,"data":{"text":"  hi  "}}', 99).text).toBe('  hi  ')

  // Act / Assert: without an explicit now, the fallback timestamp is Date.now()
  const originalNow = Date.now
  Date.now = () => 77
  try {
    expect(decodeChatPayload('hello')).toEqual({ text: 'hello', timestamp: 77 })
  } finally {
    Date.now = originalNow
  }
})

test('the legacy and current event types map to chat and transcript, and other types are unknown', () => {
  // Act / Assert
  expect(eventKindOf('io.skyway.research.moqt.chat.v1')).toBe('chat')
  expect(eventKindOf('com.skyway.chat.v1')).toBe('chat')
  expect(eventKindOf('io.skyway.research.moqt.transcript.v1')).toBe('transcript')
  expect(eventKindOf('io.example.other.v1')).toBeUndefined()
  expect(eventKindOf(undefined)).toBeUndefined()
})

test('recorded records index media time M in microseconds, take the participant for chat, and keep speakers', () => {
  // Arrange
  const chat = encode([{ M: 100, data: { text: 'hello' } }])
  const transcript = encode([
    { M: 200, data: { speaker: 'bob', text: 'hi' } },
    { M: 300, data: { speaker: 5, text: 'fallback' } }
  ])

  // Act
  const events = [...eventRecords(chat, 'chat', 'alice'), ...eventRecords(transcript, 'transcript', 'alice')]

  // Assert
  expect(events).toEqual([
    { at: 100_000, kind: 'chat', speaker: 'alice', text: 'hello' },
    { at: 200_000, kind: 'transcript', speaker: 'bob', text: 'hi' },
    { at: 300_000, kind: 'transcript', speaker: 'alice', text: 'fallback' }
  ])
})

test('a recorded record requires a safe integer M whose millisecond conversion is safe and text', () => {
  // Arrange
  const invalid = [
    encode([{ data: { text: 'no clock' } }]),
    encode([{ M: 1.5, data: { text: 'fraction' } }]),
    encode([{ M: '100', data: { text: 'string clock' } }]),
    encode([{ M: Number.MAX_SAFE_INTEGER, data: { text: 'unsafe microseconds' } }]),
    encode([{ M: 100, data: { text: 5 } }]),
    encode([{ M: 100, data: { speaker: 'bob' } }]),
    encode([{ M: 100, data: null }]),
    encode([1, 2])
  ]

  // Act / Assert
  expect(() => eventRecords(encode([{ data: { text: 'no clock' } }]), 'chat', 'alice')).toThrow(
    'Event has no media time or text'
  )
  for (const payload of invalid.slice(1)) {
    expect(() => eventRecords(payload, 'chat', 'alice')).toThrow('Event has no media time or text')
  }
  expect(() => eventRecords(encode({ M: 100, data: { text: 'object' } }), 'chat', 'alice')).toThrow(
    'Invalid event timeline'
  )
  expect(() => eventRecords(new TextEncoder().encode('{'), 'chat', 'alice')).toThrow()
  expect(eventRecords(encode([]), 'chat', 'alice')).toEqual([])

  // Arrange: the largest M whose microsecond value stays safe
  const largest = 9_007_199_254_740
  expect(Number.isSafeInteger(largest * 1000)).toBe(true)

  // Act / Assert
  expect(eventRecords(encode([{ M: largest, data: { text: 'ok' } }]), 'chat', 'alice')).toEqual([
    { at: largest * 1000, kind: 'chat', speaker: 'alice', text: 'ok' }
  ])
  expect(() => eventRecords(encode([{ M: largest + 1, data: { text: 'too large' } }]), 'chat', 'alice')).toThrow(
    'Event has no media time or text'
  )
})

test('repeated records merge and a later transcript correction keeps the utterance time', () => {
  // Arrange
  const old = eventRecords(encode([{ M: 100, data: { speaker: 'alice', text: 'old' } }]), 'transcript', 'alice')
  const corrected = eventRecords(
    encode([{ M: 100, data: { speaker: 'alice', text: 'corrected' } }]),
    'transcript',
    'alice'
  )
  const chat = eventRecords(encode([{ M: 50, data: { text: 'first' } }]), 'chat', 'alice')
  const anotherChat = eventRecords(encode([{ M: 50, data: { text: 'second' } }]), 'chat', 'alice')

  // Act
  const events = mergeEvents([...old, ...corrected, ...corrected, ...chat, ...chat, ...anotherChat])

  // Assert
  expect(events.map(({ kind, at, text }) => [kind, at, text])).toEqual([
    ['chat', 50_000, 'first'],
    ['chat', 50_000, 'second'],
    ['transcript', 100_000, 'corrected']
  ])
})

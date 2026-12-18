import { expect, test } from '@playwright/test'
import { decodeChatPayload, encodeChatPayload, eventKindOf } from './chat'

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

import { expect, test } from '@playwright/test'
import { latestRecordForPrompt, parseSystemOneStatus } from './systemOneWire'

const encode = (value: unknown) => new TextEncoder().encode(JSON.stringify(value))

test('latestRecordForPrompt returns the last record answering the prompt group', () => {
  // Arrange
  const newer = { prompt: [7, 2], pan_seconds: 0, tilt_seconds: 0 }
  const payload = encode([
    { L: [0, 0], data: { prompt: [7, 1], pan_seconds: 1, tilt_seconds: 1 } },
    { L: [0, 1], data: newer }
  ])

  // Act
  const record = latestRecordForPrompt(payload, 7n)

  // Assert
  expect(record).toEqual(newer)
})

test('latestRecordForPrompt rejects a record for another prompt group or malformed data', () => {
  // Arrange
  const payloads = [
    encode([{ data: { prompt: [8, 1] } }]),
    encode([{ data: { prompt: [] } }]),
    encode([{ data: { prompt: '7' } }]),
    encode([{ data: { prompt: [7.5, 1] } }]),
    encode([{ data: { prompt: ['7', 1] } }]),
    encode([{ data: { answers: [] } }]),
    encode([{ data: null }]),
    encode([{ data: [] }]),
    encode([{ data: 'answer' }]),
    new TextEncoder().encode('not json')
  ]

  // Act
  const records = payloads.map((payload) => latestRecordForPrompt(payload, 7n))

  // Assert
  expect(records).toEqual(payloads.map(() => undefined))
})

test('parseSystemOneStatus returns the state and since time', () => {
  // Arrange
  const states = ['ready', 'slow', 'starting']

  // Act
  const statuses = states.map((system_one) =>
    parseSystemOneStatus(encode({ system_one, since: 1_700_000_000_000, extra: true }))
  )

  // Assert
  expect(statuses).toEqual(states.map((state) => ({ state, since: 1_700_000_000_000 })))
})

test('parseSystemOneStatus rejects missing, or wrong fields, non-objects, and invalid JSON', () => {
  // Arrange
  const malformed = [
    null,
    [],
    'ready',
    {},
    { since: 1 },
    { system_one: 'ready' },
    { system_one: 'sleeping', since: 1 },
    { system_one: 1, since: 1 },
    { system_one: 'ready', since: '1' }
  ]
  const payloads = [...malformed.map(encode), new TextEncoder().encode('not json')]

  // Act
  const statuses = payloads.map((payload) => parseSystemOneStatus(payload))

  // Assert
  expect(statuses).toEqual(payloads.map(() => undefined))
})

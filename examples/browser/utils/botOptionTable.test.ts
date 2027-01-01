import { expect, test } from '@playwright/test'
import { parseBotOptionTable } from './botOptionTable'

test('parseBotOptionTable returns the published option table', () => {
  const body = {
    choices: [],
    options: {
      situation: ['assistant', 'english-teacher'],
      language: ['ja', 'en'],
      temperature: [0.5],
      enabled: [true, false]
    }
  }

  const table = parseBotOptionTable(body)

  expect(table).toEqual({
    situation: ['assistant', 'english-teacher'],
    language: ['ja', 'en'],
    temperature: [0.5],
    enabled: [true, false]
  })
})

test('parseBotOptionTable treats a missing options key as an empty table', () => {
  const body = { choices: [] }

  const table = parseBotOptionTable(body)

  expect(table).toEqual({})
})

test('parseBotOptionTable rejects malformed tables', () => {
  const malformed = [
    null,
    'not an object',
    [],
    { options: null },
    { options: [] },
    { options: { situation: 'assistant' } },
    { options: { situation: [] } },
    { options: { situation: ['assistant', null] } },
    { options: { situation: ['assistant', { nested: true }] } }
  ]

  const tables = malformed.map((body) => parseBotOptionTable(body))

  expect(tables).toEqual(malformed.map(() => undefined))
})

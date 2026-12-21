import { expect, test } from '@playwright/test'
import { parseBotOptionTable } from './botOptionTable'

test('parseBotOptionTable returns the published option table', () => {
  // Arrange
  const body = {
    choices: [],
    options: {
      situation: ['assistant', 'english-teacher'],
      language: ['ja', 'en'],
      temperature: [0.5],
      enabled: [true, false]
    }
  }

  // Act
  const table = parseBotOptionTable(body)

  // Assert
  expect(table).toEqual({
    situation: ['assistant', 'english-teacher'],
    language: ['ja', 'en'],
    temperature: [0.5],
    enabled: [true, false]
  })
})

test('parseBotOptionTable treats a missing options key as an empty table', () => {
  // Arrange
  const body = { choices: [] }

  // Act
  const table = parseBotOptionTable(body)

  // Assert
  expect(table).toEqual({})
})

test('parseBotOptionTable rejects malformed tables', () => {
  // Arrange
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

  // Act
  const tables = malformed.map((body) => parseBotOptionTable(body))

  // Assert
  expect(tables).toEqual(malformed.map(() => undefined))
})

import { expect, test } from '@playwright/test'
import {
  applyTranscriptTurn,
  emptyTranscriptState,
  isTranscriptRetraction,
  retractInterimTurns,
  transcriptTurns
} from './transcript'

function payload(value: unknown): Uint8Array {
  return new TextEncoder().encode(JSON.stringify(value))
}

test('each record of an object is a turn of its role', () => {
  // Arrange
  const object = payload([
    { T: 1, data: { role: 'user', text: 'こんにちは' } },
    { T: 2, data: { role: 'assistant', text: 'こんにちは。何を話しましょうか' } }
  ])

  // Act
  const turns = transcriptTurns(object)

  // Assert
  expect(turns).toEqual([
    { role: 'user', text: 'こんにちは' },
    { role: 'assistant', text: 'こんにちは。何を話しましょうか' }
  ])
})

test('a record of an answer keeps its turn', () => {
  // Arrange
  const object = payload([{ T: 2, data: { role: 'assistant', text: 'こんにちは。', turn: 1_700_000_000_000 } }])

  // Act
  const turns = transcriptTurns(object)

  // Assert
  expect(turns).toEqual([{ role: 'assistant', text: 'こんにちは。', turn: 1_700_000_000_000 }])
})

test('a user fragment carries its turn and interim flag', () => {
  // Arrange
  const object = payload([{ T: 1, data: { role: 'user', text: 'こんに', turn: 1, interim: true } }])

  // Act
  const turns = transcriptTurns(object)

  // Assert
  expect(turns).toEqual([{ role: 'user', text: 'こんに', turn: 1, interim: true }])
})

test('a final user record with empty text is kept to retract its turn', () => {
  // Arrange
  const object = payload([
    { T: 1, data: { role: 'user', text: '', turn: 7 } },
    { T: 2, data: { role: 'user', text: '', turn: 8, interim: true } },
    { T: 3, data: { role: 'assistant', text: '', turn: 9 } },
    { T: 4, data: { role: 'user', text: '' } }
  ])

  // Act
  const turns = transcriptTurns(object)

  // Assert
  expect(turns).toEqual([{ role: 'user', text: '', turn: 7 }])
  expect(isTranscriptRetraction(turns[0]!)).toBe(true)
})

test('an interim flag that is not true is ignored', () => {
  // Arrange
  const object = payload([{ T: 1, data: { role: 'user', text: 'こんにちは', turn: 1, interim: 'yes' } }])

  // Act
  const turns = transcriptTurns(object)

  // Assert
  expect(turns).toEqual([{ role: 'user', text: 'こんにちは', turn: 1 }])
})

test('the empty record list that opens the timeline and malformed records give no turn', () => {
  // Arrange
  const objects = [
    payload([]),
    payload([{ T: 1, data: { role: 'system', text: 'x' } }, { T: 2, data: { role: 'user', text: '' } }, null]),
    payload({ data: { role: 'user', text: 'not a list' } }),
    new TextEncoder().encode('{')
  ]

  // Act
  const turns = objects.flatMap(transcriptTurns)

  // Assert
  expect(turns).toEqual([])
})

test('a fragment replaces the previous fragment of its turn and the final record replaces the fragment', () => {
  // Arrange
  let state = emptyTranscriptState()

  // Act: fragments update the same bubble, and the final record closes it
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんに', turn: 1, interim: true })
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんにちは', turn: 1, interim: true })
  const interim = state.items
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんにちは', turn: 1 })

  // Assert
  expect(interim).toEqual([{ role: 'user', text: 'こんにちは', turn: 1, interim: true }])
  expect(state.items).toEqual([{ role: 'user', text: 'こんにちは', turn: 1, interim: false }])
})

test('a late interim record does not downgrade a finalized turn', () => {
  // Arrange
  let state = emptyTranscriptState()
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんにち', turn: 1, interim: true })
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんにちは', turn: 1 })

  // Act
  const afterFinal = state
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんに', turn: 1, interim: true })

  // Assert
  expect(state).toBe(afterFinal)
  expect(state.items).toEqual([{ role: 'user', text: 'こんにちは', turn: 1, interim: false }])
})

test('a late interim record does not resurrect a retracted turn', () => {
  // Arrange
  let state = emptyTranscriptState()
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんに', turn: 1, interim: true })
  state = applyTranscriptTurn(state, { role: 'user', text: '', turn: 1 })

  // Act
  const afterRetraction = state
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんに', turn: 1, interim: true })

  // Assert
  expect(state).toBe(afterRetraction)
  expect(state.items).toEqual([])
})

test('a retracted turn stays gone when a late interim arrives for a turn that was not shown', () => {
  // Arrange
  let state = applyTranscriptTurn(emptyTranscriptState(), { role: 'user', text: '', turn: 1 })

  // Act
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんに', turn: 1, interim: true })

  // Assert
  expect(state.items).toEqual([])
})

test('later records of an answer still replace it after it was finalized', () => {
  // Arrange
  let state = emptyTranscriptState()

  // Act
  state = applyTranscriptTurn(state, { role: 'assistant', text: 'こんにちは。', turn: 2 })
  state = applyTranscriptTurn(state, { role: 'assistant', text: 'こんにちは。いい天気ですね。', turn: 2 })

  // Assert
  expect(state.items).toEqual([{ role: 'assistant', text: 'こんにちは。いい天気ですね。', turn: 2, interim: false }])
})

test('retractInterimTurns removes open interims and keeps their late fragments out', () => {
  // Arrange
  let state = emptyTranscriptState()
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんに', turn: 1, interim: true })
  state = applyTranscriptTurn(state, { role: 'assistant', text: 'こんにちは。', turn: 2 })

  // Act
  state = retractInterimTurns(state)
  const late = applyTranscriptTurn(state, { role: 'user', text: 'こんに', turn: 1, interim: true })

  // Assert
  expect(state.items).toEqual([{ role: 'assistant', text: 'こんにちは。', turn: 2, interim: false }])
  expect(late).toBe(state)
})

test('an empty final user record retracts its turn and leaves the other turns alone', () => {
  // Arrange
  let state = emptyTranscriptState()
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんに', turn: 1, interim: true })
  state = applyTranscriptTurn(state, { role: 'assistant', text: 'こんにちは。', turn: 2 })

  // Act
  state = applyTranscriptTurn(state, { role: 'user', text: '', turn: 1 })

  // Assert
  expect(state.items).toEqual([{ role: 'assistant', text: 'こんにちは。', turn: 2, interim: false }])
})

test('a retraction of a turn that is not shown changes nothing', () => {
  // Arrange
  let state = applyTranscriptTurn(emptyTranscriptState(), { role: 'assistant', text: 'こんにちは。', turn: 2 })

  // Act
  state = applyTranscriptTurn(state, { role: 'user', text: '', turn: 1 })

  // Assert
  expect(state.items).toEqual([{ role: 'assistant', text: 'こんにちは。', turn: 2, interim: false }])
})

test('turns with the same number but different roles stay separate', () => {
  // Arrange
  let state = emptyTranscriptState()

  // Act
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんにちは', turn: 1 })
  state = applyTranscriptTurn(state, { role: 'assistant', text: 'こんにちは。', turn: 1 })

  // Assert
  expect(state.items).toEqual([
    { role: 'user', text: 'こんにちは', turn: 1, interim: false },
    { role: 'assistant', text: 'こんにちは。', turn: 1, interim: false }
  ])
})

test('consecutive turns with different numbers append after the previous one', () => {
  // Arrange
  let state = emptyTranscriptState()

  // Act
  state = applyTranscriptTurn(state, { role: 'user', text: '一つ目', turn: 1 })
  state = applyTranscriptTurn(state, { role: 'user', text: '二つ目', turn: 2 })

  // Assert
  expect(state.items).toEqual([
    { role: 'user', text: '一つ目', turn: 1, interim: false },
    { role: 'user', text: '二つ目', turn: 2, interim: false }
  ])
})

test('records without a turn each append a turn', () => {
  // Arrange
  let state = emptyTranscriptState()

  // Act
  state = applyTranscriptTurn(state, { role: 'assistant', text: '一つ目。' })
  state = applyTranscriptTurn(state, { role: 'assistant', text: '二つ目。', turn: undefined })

  // Assert
  expect(state.items).toEqual([
    { role: 'assistant', text: '一つ目。', interim: false },
    { role: 'assistant', text: '二つ目。', interim: false }
  ])
})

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
  const object = payload([
    { T: 1, data: { role: 'user', text: 'こんにちは' } },
    { T: 2, data: { role: 'assistant', text: 'こんにちは。何を話しましょうか' } }
  ])

  const turns = transcriptTurns(object)

  expect(turns).toEqual([
    { role: 'user', text: 'こんにちは' },
    { role: 'assistant', text: 'こんにちは。何を話しましょうか' }
  ])
})

test('a record of an answer keeps its turn', () => {
  const object = payload([{ T: 2, data: { role: 'assistant', text: 'こんにちは。', turn: 1_700_000_000_000 } }])

  const turns = transcriptTurns(object)

  expect(turns).toEqual([{ role: 'assistant', text: 'こんにちは。', turn: 1_700_000_000_000 }])
})

test('a user fragment carries its turn and interim flag', () => {
  const object = payload([{ T: 1, data: { role: 'user', text: 'こんに', turn: 1, interim: true } }])

  const turns = transcriptTurns(object)

  expect(turns).toEqual([{ role: 'user', text: 'こんに', turn: 1, interim: true }])
})

test('a final user record with empty text is kept to retract its turn', () => {
  const object = payload([
    { T: 1, data: { role: 'user', text: '', turn: 7 } },
    { T: 2, data: { role: 'user', text: '', turn: 8, interim: true } },
    { T: 3, data: { role: 'assistant', text: '', turn: 9 } },
    { T: 4, data: { role: 'user', text: '' } }
  ])

  const turns = transcriptTurns(object)

  expect(turns).toEqual([{ role: 'user', text: '', turn: 7 }])
  expect(isTranscriptRetraction(turns[0]!)).toBe(true)
})

test('an interim flag that is not true is ignored', () => {
  const object = payload([{ T: 1, data: { role: 'user', text: 'こんにちは', turn: 1, interim: 'yes' } }])

  const turns = transcriptTurns(object)

  expect(turns).toEqual([{ role: 'user', text: 'こんにちは', turn: 1 }])
})

test('the empty record list that opens the timeline and malformed records give no turn', () => {
  const objects = [
    payload([]),
    payload([{ T: 1, data: { role: 'system', text: 'x' } }, { T: 2, data: { role: 'user', text: '' } }, null]),
    payload({ data: { role: 'user', text: 'not a list' } }),
    new TextEncoder().encode('{')
  ]

  const turns = objects.flatMap(transcriptTurns)

  expect(turns).toEqual([])
})

test('a fragment replaces the previous fragment of its turn and the final record replaces the fragment', () => {
  let state = emptyTranscriptState()

  // Act: fragments update the same bubble, and the final record closes it
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんに', turn: 1, interim: true })
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんにちは', turn: 1, interim: true })
  const interim = state.items
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんにちは', turn: 1 })

  expect(interim).toEqual([{ role: 'user', text: 'こんにちは', turn: 1, interim: true }])
  expect(state.items).toEqual([{ role: 'user', text: 'こんにちは', turn: 1, interim: false }])
})

test('a late interim record does not downgrade a finalized turn', () => {
  let state = emptyTranscriptState()
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんにち', turn: 1, interim: true })
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんにちは', turn: 1 })

  const afterFinal = state
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんに', turn: 1, interim: true })

  expect(state).toBe(afterFinal)
  expect(state.items).toEqual([{ role: 'user', text: 'こんにちは', turn: 1, interim: false }])
})

test('a late interim record does not resurrect a retracted turn', () => {
  let state = emptyTranscriptState()
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんに', turn: 1, interim: true })
  state = applyTranscriptTurn(state, { role: 'user', text: '', turn: 1 })

  const afterRetraction = state
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんに', turn: 1, interim: true })

  expect(state).toBe(afterRetraction)
  expect(state.items).toEqual([])
})

test('a retracted turn stays gone when a late interim arrives for a turn that was not shown', () => {
  let state = applyTranscriptTurn(emptyTranscriptState(), { role: 'user', text: '', turn: 1 })

  state = applyTranscriptTurn(state, { role: 'user', text: 'こんに', turn: 1, interim: true })

  expect(state.items).toEqual([])
})

test('later records of an answer still replace it after it was finalized', () => {
  let state = emptyTranscriptState()

  state = applyTranscriptTurn(state, { role: 'assistant', text: 'こんにちは。', turn: 2 })
  state = applyTranscriptTurn(state, { role: 'assistant', text: 'こんにちは。いい天気ですね。', turn: 2 })

  expect(state.items).toEqual([{ role: 'assistant', text: 'こんにちは。いい天気ですね。', turn: 2, interim: false }])
})

test('retractInterimTurns removes open interims and keeps their late fragments out', () => {
  let state = emptyTranscriptState()
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんに', turn: 1, interim: true })
  state = applyTranscriptTurn(state, { role: 'assistant', text: 'こんにちは。', turn: 2 })

  state = retractInterimTurns(state)
  const late = applyTranscriptTurn(state, { role: 'user', text: 'こんに', turn: 1, interim: true })

  expect(state.items).toEqual([{ role: 'assistant', text: 'こんにちは。', turn: 2, interim: false }])
  expect(late).toBe(state)
})

test('an empty final user record retracts its turn and leaves the other turns alone', () => {
  let state = emptyTranscriptState()
  state = applyTranscriptTurn(state, { role: 'user', text: 'こんに', turn: 1, interim: true })
  state = applyTranscriptTurn(state, { role: 'assistant', text: 'こんにちは。', turn: 2 })

  state = applyTranscriptTurn(state, { role: 'user', text: '', turn: 1 })

  expect(state.items).toEqual([{ role: 'assistant', text: 'こんにちは。', turn: 2, interim: false }])
})

test('a retraction of a turn that is not shown changes nothing', () => {
  let state = applyTranscriptTurn(emptyTranscriptState(), { role: 'assistant', text: 'こんにちは。', turn: 2 })

  state = applyTranscriptTurn(state, { role: 'user', text: '', turn: 1 })

  expect(state.items).toEqual([{ role: 'assistant', text: 'こんにちは。', turn: 2, interim: false }])
})

test('turns with the same number but different roles stay separate', () => {
  let state = emptyTranscriptState()

  state = applyTranscriptTurn(state, { role: 'user', text: 'こんにちは', turn: 1 })
  state = applyTranscriptTurn(state, { role: 'assistant', text: 'こんにちは。', turn: 1 })

  expect(state.items).toEqual([
    { role: 'user', text: 'こんにちは', turn: 1, interim: false },
    { role: 'assistant', text: 'こんにちは。', turn: 1, interim: false }
  ])
})

test('consecutive turns with different numbers append after the previous one', () => {
  let state = emptyTranscriptState()

  state = applyTranscriptTurn(state, { role: 'user', text: '一つ目', turn: 1 })
  state = applyTranscriptTurn(state, { role: 'user', text: '二つ目', turn: 2 })

  expect(state.items).toEqual([
    { role: 'user', text: '一つ目', turn: 1, interim: false },
    { role: 'user', text: '二つ目', turn: 2, interim: false }
  ])
})

test('records without a turn each append a turn', () => {
  let state = emptyTranscriptState()

  state = applyTranscriptTurn(state, { role: 'assistant', text: '一つ目。' })
  state = applyTranscriptTurn(state, { role: 'assistant', text: '二つ目。', turn: undefined })

  expect(state.items).toEqual([
    { role: 'assistant', text: '一つ目。', interim: false },
    { role: 'assistant', text: '二つ目。', interim: false }
  ])
})

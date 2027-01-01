import { expect, test } from '@playwright/test'
import { parseCameraAnswers } from './answerWire'

test('parseCameraAnswers accepts a choice, null, and boxes for each question', () => {
  const value = [
    'はい',
    null,
    [
      [0.1, 0.2, 0.8, 0.9],
      [0, 0, 1, 1]
    ],
    []
  ]

  const answers = parseCameraAnswers(value)

  expect(answers).toEqual([
    'はい',
    null,
    [
      [0.1, 0.2, 0.8, 0.9],
      [0, 0, 1, 1]
    ],
    []
  ])
})

test('parseCameraAnswers rejects invalid answers and non-arrays', () => {
  const malformed = [
    null,
    'はい',
    {},
    1,
    [1],
    [true],
    [{}],
    [['0.1', 0.2, 0.8, 0.9]],
    [[0.1, 0.2, 0.8]],
    [[0.1, 0.2, 0.8, 0.9, 1]],
    ['はい', [0.1, 0.2, 0.8, 0.9]]
  ]

  const answers = malformed.map((value) => parseCameraAnswers(value))

  expect(answers).toEqual(malformed.map(() => undefined))
})

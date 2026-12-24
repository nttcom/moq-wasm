import { expect, test } from '@playwright/test'
import { parseCameraAnswers } from './answerWire'

test('parseCameraAnswers accepts a choice, null, and boxes for each question', () => {
  // Arrange
  const value = [
    'はい',
    null,
    [
      [0.1, 0.2, 0.8, 0.9],
      [0, 0, 1, 1]
    ],
    []
  ]

  // Act
  const answers = parseCameraAnswers(value)

  // Assert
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
  // Arrange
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

  // Act
  const answers = malformed.map((value) => parseCameraAnswers(value))

  // Assert
  expect(answers).toEqual(malformed.map(() => undefined))
})

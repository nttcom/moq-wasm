import { expect, test } from '@playwright/test'
import { answerError } from './json'

test('answerError returns the error field only when it is a string', () => {
  // Arrange
  const bodies = [{ error: 'conflict' }, { error: 42 }, { error: null }, {}, null, [], 'error']

  // Act
  const errors = bodies.map((body) => answerError(body))

  // Assert
  expect(errors).toEqual(['conflict', undefined, undefined, undefined, undefined, undefined, undefined])
})

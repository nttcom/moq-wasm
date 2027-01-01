import { expect, test } from '@playwright/test'
import { answerError } from './json'

test('answerError returns the error field only when it is a string', () => {
  const bodies = [{ error: 'conflict' }, { error: 42 }, { error: null }, {}, null, [], 'error']

  const errors = bodies.map((body) => answerError(body))

  expect(errors).toEqual(['conflict', undefined, undefined, undefined, undefined, undefined, undefined])
})

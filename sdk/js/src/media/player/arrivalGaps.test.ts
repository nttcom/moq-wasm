import { expect, test } from '@playwright/test'
import { ArrivalGaps } from './arrivalGaps'

test('the wait after a silent object is no gap, and one between two others is', () => {
  // Arrange
  const gaps = new ArrivalGaps()

  // Act
  gaps.add(0)
  gaps.add(20)
  gaps.add(60, true)
  gaps.add(460, true)
  gaps.add(700)
  const inSilence = gaps.longestMs()
  gaps.add(850)

  // Assert
  expect(inSilence).toBe(40)
  expect(gaps.longestMs()).toBe(150)
})

test('a gap leaves after 10 s, and a reset forgets the last arrival', () => {
  // Arrange
  const gaps = new ArrivalGaps()
  gaps.add(0)
  gaps.add(500)
  gaps.add(10_400)
  gaps.add(10_501)

  // Act
  const later = gaps.longestMs()
  gaps.reset()
  gaps.add(20_000)

  // Assert
  expect(later).toBe(9_900)
  expect(gaps.longestMs()).toBeUndefined()
})

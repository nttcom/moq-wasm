import { expect, test } from '@playwright/test'
import { DecodeBacklog } from './decodeBacklog'

function submittedAt(...times: number[]): DecodeBacklog {
  const backlog = new DecodeBacklog()
  for (const atMs of times) {
    backlog.submitted(atMs)
  }
  return backlog
}

test('an empty queue and a single queued chunk have no lag', () => {
  // Arrange
  const empty = new DecodeBacklog()
  const single = submittedAt(1_000)

  // Act / Assert
  expect(empty.lagMs(0)).toBe(0)
  expect(single.lagMs(1)).toBe(0)
})

test('a queue that never drains lags by the span of its submissions', () => {
  // Arrange
  const backlog = submittedAt(1_000, 1_033, 1_066, 7_000)

  // Act / Assert
  expect(backlog.lagMs(4)).toBe(6_000)
})

test('chunks the decoder took are forgotten', () => {
  // Arrange
  const backlog = submittedAt(1_000, 2_000, 3_000, 4_000)

  // Act
  const lagMs = backlog.lagMs(2)

  // Assert: a later, larger queue size does not bring them back
  expect(lagMs).toBe(1_000)
  expect(backlog.lagMs(4)).toBe(1_000)
})

test('a queue size of zero, as after a reset or with a new decoder, forgets everything', () => {
  // Arrange
  const backlog = submittedAt(1_000, 9_000)

  // Act
  const lagMs = backlog.lagMs(0)
  backlog.submitted(10_000)

  // Assert
  expect(lagMs).toBe(0)
  expect(backlog.lagMs(3)).toBe(0)
})

test('a lone frame after a long silence has no lag', () => {
  // Arrange
  const backlog = submittedAt(1_000, 1_033)
  backlog.lagMs(0)

  // Act
  backlog.submitted(60_000)

  // Assert
  expect(backlog.lagMs(1)).toBe(0)
})

import { expect, test } from '@playwright/test'
import type { TimelineEvent } from 'moq-wasm/media'
import { captionAt } from './timeline'

test('a caption shows its speaker utterance for four seconds from its time', () => {
  // Arrange
  const events: TimelineEvent[] = [
    { at: 1_000_000, kind: 'transcript', speaker: 'alice', text: 'hi' },
    { at: 2_000_000, kind: 'transcript', speaker: 'bob', text: 'hello' }
  ]

  // Act / Assert
  expect(captionAt(events, 'alice', 999_000)).toBeUndefined()
  expect(captionAt(events, 'alice', 4_999_000)?.text).toBe('hi')
  expect(captionAt(events, 'alice', 5_000_000)).toBeUndefined()
  expect(captionAt(events, 'bob', 2_000_000)?.text).toBe('hello')
})

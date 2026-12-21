import { expect, test } from '@playwright/test'
import { CATALOG_DECRYPTION_MESSAGES } from './catalogDecryption'

test('every catalog decryption error has Japanese and English messages', () => {
  // Arrange
  const reasons = ['missing-key', 'wrong-key', 'not-encrypted'] as const

  // Act / Assert
  expect(Object.keys(CATALOG_DECRYPTION_MESSAGES).sort()).toEqual([...reasons].sort())
  for (const reason of reasons) {
    expect(CATALOG_DECRYPTION_MESSAGES[reason].ja).not.toBe('')
    expect(CATALOG_DECRYPTION_MESSAGES[reason].en).not.toBe('')
  }
})

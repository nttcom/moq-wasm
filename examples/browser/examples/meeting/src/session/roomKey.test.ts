import { expect, test } from '@playwright/test'
import { ROOM_KEY_ID, deriveRoomKey } from './roomKey'

test('derives a deterministic 16-byte room key from the passphrase', async () => {
  const passphrase = 'example-room-key'

  const first = await deriveRoomKey(passphrase)
  const second = await deriveRoomKey(passphrase)
  const other = await deriveRoomKey('another-room-key')

  expect(first).toHaveLength(16)
  expect(first).toEqual(second)
  expect(first).not.toEqual(other)
  expect(ROOM_KEY_ID).toBe(1n)
})

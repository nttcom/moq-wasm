import { expect, test } from '@playwright/test'
import { parseTemporaryToken, tokenPayload } from './temporaryToken'

function encodePayload(value: unknown): string {
  return btoa(JSON.stringify(value)).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '')
}

test('parseTemporaryToken returns a token saved by the current code and an extra field', () => {
  // Arrange
  const body = { token: 'jwt', appId: 'temp-a', expiresAt: 1_700_000_000, extra: true }

  // Act
  const token = parseTemporaryToken(body)

  // Assert
  expect(token).toEqual({ token: 'jwt', appId: 'temp-a', expiresAt: 1_700_000_000 })
})

test('parseTemporaryToken rejects missing, wrong, or empty fields and non-objects', () => {
  // Arrange
  const malformed = [
    null,
    [],
    'jwt',
    {},
    { appId: 'temp-a', expiresAt: 1 },
    { token: 'jwt', expiresAt: 1 },
    { token: 'jwt', appId: 'temp-a' },
    { token: '', appId: 'temp-a', expiresAt: 1 },
    { token: 1, appId: 'temp-a', expiresAt: 1 },
    { token: 'jwt', appId: '', expiresAt: 1 },
    { token: 'jwt', appId: 1, expiresAt: 1 },
    { token: 'jwt', appId: 'temp-a', expiresAt: '1' }
  ]

  // Act
  const tokens = malformed.map((body) => parseTemporaryToken(body))

  // Assert
  expect(tokens).toEqual(malformed.map(() => undefined))
})

test('tokenPayload reads an object payload and rejects any other JSON value', () => {
  // Arrange
  const tokenOf = (value: unknown) => `e30.${encodePayload(value)}.sig`

  // Act
  const valid = tokenPayload(tokenOf({ appId: 'temp-a', exp: 1_700_000_000 }))
  const invalid = [null, [], 'temp-a', 1].map((value) => tokenPayload(tokenOf(value)))

  // Assert
  expect(valid).toEqual({ appId: 'temp-a', exp: 1_700_000_000 })
  expect(invalid).toEqual([undefined, undefined, undefined, undefined])
})

test('tokenPayload rejects a missing payload or one that is not base64 JSON', () => {
  // Arrange
  const tokens = ['', 'e30', 'e30.@@@.sig', 'e30.bm90IGpzb24.sig']

  // Act
  const payloads = tokens.map((token) => tokenPayload(token))

  // Assert
  expect(payloads).toEqual(tokens.map(() => undefined))
})

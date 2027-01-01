import { expect, test } from '@playwright/test'
import { parseIncoming, parsePhoneToken, parsePlacedCall } from './phoneWire'

test('parsePhoneToken returns the token and namespace path', () => {
  const body = { token: 'jwt', namespace: ['app', 'room'], extra: true }

  const answer = parsePhoneToken(body)

  expect(answer).toEqual({ token: 'jwt', namespace: ['app', 'room'] })
})

test('parsePhoneToken rejects missing, wrong, or empty fields and non-objects', () => {
  const malformed = [
    null,
    [],
    'jwt',
    {},
    { namespace: ['app', 'room'] },
    { token: 'jwt' },
    { token: '', namespace: ['app'] },
    { token: 1, namespace: ['app'] },
    { token: 'jwt', namespace: 'app/room' },
    { token: 'jwt', namespace: [] },
    { token: 'jwt', namespace: ['app', ''] },
    { token: 'jwt', namespace: ['app', 1] }
  ]

  const answers = malformed.map((body) => parsePhoneToken(body))

  expect(answers).toEqual(malformed.map(() => undefined))
})

test('parsePlacedCall returns the namespace of the call', () => {
  const body = { call_id: 'c1', namespace: 'app/room/phone/c1', extra: true }

  const answer = parsePlacedCall(body)

  expect(answer).toEqual({ namespace: 'app/room/phone/c1' })
})

test('parsePlacedCall rejects missing, wrong, or empty fields and non-objects', () => {
  const malformed = [
    null,
    [],
    'call',
    {},
    { call_id: 'c1' },
    { call_id: 'c1', namespace: '' },
    { call_id: 'c1', namespace: ['app', 'room'] }
  ]

  const answers = malformed.map((body) => parsePlacedCall(body))

  expect(answers).toEqual(malformed.map(() => undefined))
})

test('parseIncoming returns the offered call', () => {
  const body = { call_id: 'c1', from: '+819011112222', to: '+81300000001', extra: true }

  const answer = parseIncoming(body)

  expect(answer).toEqual({ call_id: 'c1', from: '+819011112222' })
})

test('parseIncoming rejects missing, wrong, or empty fields and non-objects', () => {
  const malformed = [
    null,
    [],
    'call',
    {},
    { from: '+819011112222', to: '+81300000001' },
    { call_id: 'c1', to: '+81300000001' },
    { call_id: '', from: '+819011112222', to: '+81300000001' },
    { call_id: 1, from: '+819011112222', to: '+81300000001' },
    { call_id: 'c1', from: null, to: '+81300000001' }
  ]

  const answers = malformed.map((body) => parseIncoming(body))

  expect(answers).toEqual(malformed.map(() => undefined))
})

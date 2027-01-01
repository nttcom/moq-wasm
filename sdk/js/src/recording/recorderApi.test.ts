import { expect, test } from '@playwright/test'
import { RecorderError } from './recording'
import { listRecordings } from './recorderApi'

const originalFetch = globalThis.fetch

test.afterEach(() => {
  globalThis.fetch = originalFetch
})

test('listing recordings reads the bearer token on every request and leaves it off when absent', async () => {
  // Arrange
  const requests: { url: string; authorization: string | null }[] = []
  globalThis.fetch = async (input, init) => {
    requests.push({ url: String(input), authorization: new Headers(init?.headers).get('authorization') })
    return Response.json({ recordings: [{ id: 'rec-1', namespace_prefix: 'room/alice' }] })
  }
  const tokens: (string | undefined)[] = ['first', undefined, 'refreshed']
  const recorder = { url: 'https://recorder.example', token: () => tokens.shift() }

  // Act
  const first = await listRecordings(recorder, 'room/alice')
  await listRecordings(recorder, 'room/alice')
  const third = await listRecordings(recorder, 'room/alice')

  // Assert
  expect(first).toEqual([{ id: 'rec-1', namespace_prefix: 'room/alice' }])
  expect(third).toEqual(first)
  expect(requests).toEqual([
    { url: 'https://recorder.example/recordings?namespace_prefix=room%2Falice', authorization: 'Bearer first' },
    { url: 'https://recorder.example/recordings?namespace_prefix=room%2Falice', authorization: null },
    { url: 'https://recorder.example/recordings?namespace_prefix=room%2Falice', authorization: 'Bearer refreshed' }
  ])
})

test('a recorder error is rejected as a RecorderError with its error code, or the status when it has none', async () => {
  // Arrange
  const recorder = { url: 'https://recorder.example', token: () => undefined }
  globalThis.fetch = async () => Response.json({ error: 'unauthorized' }, { status: 401 })

  // Act
  const refused = await listRecordings(recorder, 'room/alice').catch((error: unknown) => error)

  // Assert
  expect(refused).toBeInstanceOf(RecorderError)
  expect((refused as RecorderError).status).toBe(401)
  expect((refused as RecorderError).message).toBe('unauthorized')

  // Arrange
  globalThis.fetch = async () => new Response('not json', { status: 503 })

  // Act
  const withoutError = await listRecordings(recorder, 'room/alice').catch((error: unknown) => error)

  // Assert
  expect(withoutError).toBeInstanceOf(RecorderError)
  expect((withoutError as RecorderError).status).toBe(503)
  expect((withoutError as RecorderError).message).toBe('the recorder answered 503')

  // Arrange
  globalThis.fetch = async () => Response.json(null, { status: 502 })

  // Act
  const nullError = await listRecordings(recorder, 'room/alice').catch((error: unknown) => error)

  // Assert
  expect(nullError).toBeInstanceOf(RecorderError)
  expect((nullError as RecorderError).status).toBe(502)
  expect((nullError as RecorderError).message).toBe('the recorder answered 502')
})

for (const [name, response] of [
  ['not JSON', () => new Response('not json', { status: 200 })],
  ['an object without recordings', () => Response.json({}, { status: 200 })],
  ['JSON null', () => Response.json(null, { status: 200 })]
] as const) {
  test(`a 200 with ${name} is rejected as a RecorderError with the status`, async () => {
    // Arrange
    const recorder = { url: 'https://recorder.example', token: () => undefined }
    globalThis.fetch = async () => response()

    // Act
    const refused = await listRecordings(recorder, 'room/alice').catch((error: unknown) => error)

    // Assert
    expect(refused).toBeInstanceOf(RecorderError)
    expect((refused as RecorderError).status).toBe(200)
    expect((refused as RecorderError).message).toBe('the recorder answered without a recordings list')
  })
}

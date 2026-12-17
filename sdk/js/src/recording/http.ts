/// A bearer token for the recorder HTTP API, or a function read on every request.
export type RecordingToken = string | (() => string | undefined | Promise<string | undefined>)

/// The Authorization header for `token`, read again by every call; empty when there is none.
export async function bearerHeaders(token: RecordingToken | undefined): Promise<Record<string, string>> {
  const value = typeof token === 'function' ? await token() : token
  return value ? { Authorization: `Bearer ${value}` } : {}
}

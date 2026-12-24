import { isNonEmptyString, isRecord } from './json'

export type TemporaryToken = {
  token: string
  appId: string
  /// Unix seconds.
  expiresAt: number
}

/// A temporary token in the answer of `POST /tokens` and `POST /tokens/refresh`, or in localStorage.
export function parseTemporaryToken(body: unknown): TemporaryToken | undefined {
  if (!isRecord(body)) {
    return undefined
  }
  const { token, appId, expiresAt } = body
  return isNonEmptyString(token) && isNonEmptyString(appId) && typeof expiresAt === 'number'
    ? { token, appId, expiresAt }
    : undefined
}

/// The JSON claims of a JWT, when its payload is a JSON object.
export function tokenPayload(token: string): Record<string, unknown> | undefined {
  const payload = token.split('.')[1]
  if (!payload) {
    return undefined
  }
  try {
    const parsed: unknown = JSON.parse(atob(payload.replace(/-/g, '+').replace(/_/g, '/')))
    return isRecord(parsed) ? parsed : undefined
  } catch {
    return undefined
  }
}

/// The answers of the phone example's app server (`tests/sip-gateway-e2e/app-server.mjs`).

import { isNonEmptyString, isRecord } from '../../utils/json'

export type PhoneToken = { token: string; namespace: string[] }

export type PlacedCall = { namespace: string }

export type Incoming = { call_id: string; from: string }

function isNamespace(value: unknown): value is string[] {
  return Array.isArray(value) && value.length > 0 && value.every(isNonEmptyString)
}

export function parsePhoneToken(body: unknown): PhoneToken | undefined {
  return isRecord(body) && isNonEmptyString(body.token) && isNamespace(body.namespace)
    ? { token: body.token, namespace: body.namespace }
    : undefined
}

/// `namespace` is the call's namespace joined with `/`.
export function parsePlacedCall(body: unknown): PlacedCall | undefined {
  return isRecord(body) && isNonEmptyString(body.namespace) ? { namespace: body.namespace } : undefined
}

export function parseIncoming(body: unknown): Incoming | undefined {
  return isRecord(body) && isNonEmptyString(body.call_id) && typeof body.from === 'string'
    ? { call_id: body.call_id, from: body.from }
    : undefined
}

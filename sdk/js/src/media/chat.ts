export type EventKind = 'chat' | 'transcript'

/// The kind of each `eventType` (draft-ietf-moq-msf-02 §5.2.6) this SDK
/// understands. `com.skyway.chat.v1` is the chat of moq-wasm 0.8.0 and
/// earlier, which a replay still serves from the catalogs it stored.
const EVENT_KINDS: Readonly<Record<string, EventKind>> = {
  'io.skyway.research.moqt.chat.v1': 'chat',
  'com.skyway.chat.v1': 'chat',
  'io.skyway.research.moqt.transcript.v1': 'transcript'
}

/// The kind an event timeline's `eventType` names, or `undefined` for another type.
export function eventKindOf(eventType: string | undefined): EventKind | undefined {
  return eventType === undefined ? undefined : EVENT_KINDS[eventType]
}

/// A decoded live chat message: `text` and its wallclock time `timestamp` in
/// Unix milliseconds.
export type ChatPayload = { text: string; timestamp: number }

type ChatEventRecord = {
  T?: number
  data?: { text?: string }
}

/// Encodes a meeting chat message as one event timeline record with wallclock
/// time `T` in milliseconds.
export function encodeChatPayload(message: string, timestamp = Date.now()): string {
  const record: ChatEventRecord = { T: timestamp, data: { text: message } }
  return JSON.stringify([record])
}

/// Decodes a live chat object from its payload decoded as UTF-8 text, as
/// `new TextDecoder().decode(objectPayload)`, not from the raw bytes. A
/// payload that is plain text or JSON without a record keeps its raw text,
/// invalid JSON does not throw, and a record without a finite `T` falls back
/// to `now`. An array takes its last record, and an object is a legacy payload.
export function decodeChatPayload(payload: string, now = Date.now()): ChatPayload {
  const fallback = { text: payload, timestamp: now }
  try {
    const parsed = JSON.parse(payload)
    const record: unknown = Array.isArray(parsed) ? parsed[parsed.length - 1] : parsed
    if (!isObject(record)) {
      return fallback
    }
    const text = recordText(record)
    const message = text !== undefined && text.trim() ? text : payload
    const timestamp = typeof record.T === 'number' && Number.isFinite(record.T) ? record.T : fallback.timestamp
    return { text: message, timestamp }
  } catch {
    return fallback
  }
}

function recordText(record: Record<string, unknown>): string | undefined {
  const data = record.data
  return isObject(data) && typeof data.text === 'string' ? data.text : undefined
}

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null
}

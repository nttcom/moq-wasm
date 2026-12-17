export type EventKind = 'chat' | 'transcript'

/// `at` is media time in microseconds since the recording started, the clock
/// of the replay's LOC Timestamps. `speaker` is the record's speaker, or the
/// participant of the broadcast for a chat record, which names none.
export type TimelineEvent = { at: number; kind: EventKind; speaker: string; text: string }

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

/// The records of one recorded event timeline object (§8.2) from its raw UTF-8
/// bytes, indexed by media time `M` in milliseconds. A chat record names no
/// speaker; its speaker is `participant`, whose broadcast carries the chat.
/// Throws when the payload is not a JSON array, or a record lacks a safe
/// integer `M` whose millisecond conversion is safe, or `data.text`.
export function eventRecords(payload: Uint8Array, kind: EventKind, participant: string): TimelineEvent[] {
  const records: unknown = JSON.parse(new TextDecoder().decode(payload))
  if (!Array.isArray(records)) throw new Error('Invalid event timeline')
  return records.map((record) => {
    const text = isObject(record) ? recordText(record) : undefined
    if (
      !isObject(record) ||
      !Number.isSafeInteger(record.M) ||
      !Number.isSafeInteger((record.M as number) * 1000) ||
      text === undefined
    ) {
      throw new Error('Event has no media time or text')
    }
    const data = isObject(record.data) ? record.data : undefined
    return {
      at: (record.M as number) * 1000,
      kind,
      speaker: typeof data?.speaker === 'string' ? data.speaker : participant,
      text
    }
  })
}

/// Keeps one event per time and speaker, and per text for a chat: a group of
/// an event timeline repeats the records before it (§8.4), and a later
/// transcript record at the same time corrects the earlier one.
export function mergeEvents(events: TimelineEvent[]): TimelineEvent[] {
  const merged = new Map<string, TimelineEvent>()
  for (const event of events) {
    const key = JSON.stringify([event.kind, event.at, event.speaker, event.kind === 'chat' ? event.text : ''])
    merged.set(key, event)
  }
  return [...merged.values()].sort((a, b) => a.at - b.at)
}

function recordText(record: Record<string, unknown>): string | undefined {
  const data = record.data
  return isObject(data) && typeof data.text === 'string' ? data.text : undefined
}

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null
}

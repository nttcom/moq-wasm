/// One record of an MSF event timeline object (draft-ietf-moq-msf-02 §8.2):
/// an index reference (`T` wallclock time, `L` Location or `M` Media PTS) and
/// the event `data`.
export type EventRecord = { T?: number; L?: [number, number]; M?: number; data: unknown }

/// Parses an MSF event timeline object (draft-ietf-moq-msf-02 §8.2): a JSON
/// array of records. Returns `[]` on malformed input and drops entries that
/// are not JSON objects or whose present index field is not a number (`T`,
/// `M`) or a numeric pair (`L`). The shape of `data` depends on the track's
/// event type, so each caller validates it.
export function parseEventTimelineObject(payload: Uint8Array): EventRecord[] {
  return parseEventTimelineRecords(payload) ?? []
}

/// Tells a malformed object (`undefined`) from an empty one, which a caller
/// that keeps an event timeline needs to decide whether to ignore the object.
export function parseEventTimelineRecords(payload: Uint8Array): EventRecord[] | undefined {
  let records: unknown
  try {
    records = JSON.parse(new TextDecoder().decode(payload))
  } catch {
    return undefined
  }
  if (!Array.isArray(records)) {
    return undefined
  }
  return records.filter(isEventRecord)
}

function isEventRecord(record: unknown): record is EventRecord {
  if (typeof record !== 'object' || record === null || Array.isArray(record)) {
    return false
  }
  const { T, L, M } = record as Record<string, unknown>
  return (
    (T === undefined || typeof T === 'number') &&
    (M === undefined || typeof M === 'number') &&
    (L === undefined || (Array.isArray(L) && L.length === 2 && typeof L[0] === 'number' && typeof L[1] === 'number'))
  )
}

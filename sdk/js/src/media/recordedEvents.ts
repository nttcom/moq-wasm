import type { MoqLocation, MoqSession } from '../core/session'
import { parseCatalog } from '../../pkg/moqt'
import { CATALOG_TRACK_NAME, catalogTrackNamespace, extractCatalogTracks } from './catalog'
import { parseEventTimelineRecords } from './eventTimeline'

const MAX_U64 = 0xffff_ffff_ffff_ffffn
const CAPTION_US = 4_000_000

export type RecordedEventKind = 'chat' | 'transcript'

/// One record of a participant's event timeline track in a replayed
/// recording, with its media time in microseconds since the recording
/// started (record `M` in milliseconds × 1000), the clock of
/// `PlaybackGroup.positionMicros`.
export type RecordedEvent = {
  readonly atMicros: number
  /// The timeline track's catalog `eventType` (draft-ietf-moq-msf-02 §5.2.6).
  readonly eventType: string
  /// The participant whose broadcast carries the timeline.
  readonly participant: string
  /// The record's `data` (§8.2).
  readonly data: unknown
  /// `chat` or `transcript` for the event types the SDK understands;
  /// absent for another `eventType`.
  readonly kind?: RecordedEventKind
  /// The transcript record's speaker, or the participant for another event.
  readonly speaker: string
  /// The record's `data.text` when `data` has a string `text`.
  readonly text?: string
}

const EVENT_KINDS: Readonly<Record<string, RecordedEventKind>> = {
  'io.skyway.research.moqt.chat.v1': 'chat',
  'com.skyway.chat.v1': 'chat',
  'io.skyway.research.moqt.transcript.v1': 'transcript'
}

/// The events of every event timeline track the replay catalog of
/// `namespace` lists (draft-ietf-moq-msf-02 §8), sorted by the recording's
/// media time and with repeated records merged. `participant` is the
/// participant named by that namespace in the replay. Malformed timeline
/// objects and records, and records without a valid `M`, are skipped; a
/// rejected subscription or FETCH propagates.
export async function readRecordedEvents(
  session: MoqSession,
  namespace: string[],
  participant: string
): Promise<RecordedEvent[]> {
  const catalog = await currentCatalog(session, namespace)
  const events: RecordedEvent[] = []
  for (const track of extractCatalogTracks(catalog)) {
    if (track.packaging !== 'eventtimeline' || !track.eventType) {
      continue
    }
    const trackNamespace = catalogTrackNamespace(track, namespace)
    const eventType = track.eventType
    const kind = EVENT_KINDS[eventType]
    for (const payload of await fetchTrackPayloads(session, trackNamespace, track.name)) {
      for (const record of parseEventTimelineRecords(payload) ?? []) {
        const event = recordedEvent(record, eventType, kind, participant)
        if (event) {
          events.push(event)
        }
      }
    }
  }
  return mergeEvents(events)
}

/// The events a replay shows at `positionMicros`: every event at or before
/// it, in time order, and each speaker's latest transcript utterance from
/// the preceding 4 s. Empty while the position is undefined.
export type ShownRecordedEvents = {
  readonly events: readonly RecordedEvent[]
  readonly captions: ReadonlyMap<string, RecordedEvent>
}

/// The implementation of `PlaybackGroup.shownEvents`.
export function shownRecordedEvents(
  events: readonly RecordedEvent[],
  positionMicros: number | undefined
): ShownRecordedEvents {
  if (positionMicros === undefined) {
    return { events: [], captions: new Map() }
  }
  const shown = events.filter((event) => event.atMicros <= positionMicros).sort((a, b) => a.atMicros - b.atMicros)
  const captions = new Map<string, RecordedEvent>()
  for (const event of shown) {
    if (event.kind === 'transcript' && positionMicros - event.atMicros < CAPTION_US) {
      captions.set(event.speaker, event)
    }
  }
  return { events: shown, captions }
}

function recordedEvent(
  record: { T?: number; L?: [number, number]; M?: number; data: unknown },
  eventType: string,
  kind: RecordedEventKind | undefined,
  participant: string
): RecordedEvent | undefined {
  const { M, data } = record
  if (typeof M !== 'number' || !Number.isSafeInteger(M) || !Number.isSafeInteger(M * 1000) || data === undefined) {
    return undefined
  }
  const text = isObject(data) && typeof data.text === 'string' ? data.text : kind === undefined ? undefined : null
  if (text === null) {
    return undefined
  }
  const speaker =
    kind === 'transcript' && isObject(data) && typeof data.speaker === 'string' ? data.speaker : participant
  const atMicros = M * 1000
  return {
    atMicros,
    eventType,
    participant,
    data,
    ...(kind === undefined ? {} : { kind }),
    speaker,
    ...(text === undefined ? {} : { text })
  }
}

/// Keeps one record of an event timeline whose group objects repeat the
/// earlier records (§8.4): repeated records merge, and a later transcript
/// record at the same utterance time replaces the earlier one for that
/// speaker.
function mergeEvents(events: RecordedEvent[]): RecordedEvent[] {
  const merged = new Map<string, RecordedEvent>()
  for (const event of events) {
    const key =
      event.kind === 'transcript'
        ? JSON.stringify([event.eventType, event.participant, event.atMicros, event.speaker])
        : JSON.stringify([event.eventType, event.participant, event.atMicros, event.data])
    merged.set(key, event)
  }
  return [...merged.values()].sort((a, b) => a.atMicros - b.atMicros)
}

/// The newest object of a catalog, through SUBSCRIBE with a joining FETCH
/// (draft-ietf-moq-msf-02 §5).
async function currentCatalog(
  session: Pick<MoqSession, 'subscribeCurrentGroup'>,
  namespace: string[]
): Promise<unknown> {
  const subscription = await session.subscribeCurrentGroup(namespace, CATALOG_TRACK_NAME)
  try {
    for await (const object of subscription) {
      return parseCatalog(new TextDecoder().decode(object.objectPayload))
    }
    throw new Error(`${namespace.join('/')} has no catalog`)
  } finally {
    await subscription.close()
  }
}

/// Every object of a track that is not live. The relay answers TRACK_STATUS
/// only for a track it is subscribed to, so the SUBSCRIBE_OK of a SUBSCRIBE
/// tells where the track ends.
async function fetchTrackPayloads(
  session: Pick<MoqSession, 'subscribe' | 'fetch'>,
  namespace: string[],
  name: string
): Promise<Uint8Array[]> {
  const subscription = await session.subscribe(namespace, name)
  let largest: MoqLocation | undefined
  try {
    largest = subscription.largest
  } finally {
    await subscription.close()
  }
  if (!largest) {
    return []
  }
  const objects = await session.fetch(
    namespace,
    name,
    { groupId: 0n, objectId: 0n },
    { groupId: largest.groupId, objectId: endAfter(largest) }
  )
  const payloads: Uint8Array[] = []
  for await (const object of objects) {
    if (object.objectPayloadLength > 0) {
      payloads.push(object.objectPayload)
    }
  }
  return payloads
}

/// Point after `largest`, with an object ID of `u64::MAX` wrapping to Object 0,
/// the whole group (draft-18 §10.12.1), as `Location::end_after`.
function endAfter(largest: MoqLocation): bigint {
  return largest.objectId === MAX_U64 ? 0n : largest.objectId + 1n
}

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null
}

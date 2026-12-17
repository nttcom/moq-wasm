import type { MoqLocation, MoqSession } from '../core/session'
import { parseCatalog } from '../../pkg/moqt'
import { CATALOG_TRACK_NAME, extractCatalogTracks } from './catalog'
import { eventKindOf, eventRecords, mergeEvents, type TimelineEvent } from './chat'

const MAX_U64 = 0xffff_ffff_ffff_ffffn

/// The event timeline objects of one track of a recorded broadcast, with its
/// catalog `eventType` (draft-ietf-moq-msf-02 §5.2.6).
export type RecordedEventTimeline = {
  name: string
  eventType?: string
  /// The payloads of the track's objects in the order FETCH returned them,
  /// with zero-length objects left out.
  payloads: Uint8Array[]
}

type RecordedEventsSession = Pick<MoqSession, 'subscribeCurrentGroup' | 'subscribe' | 'fetch'>

/// Reads the event timeline tracks a recorded broadcast's catalog lists. The
/// catalog is read from the current group, and each timeline is fetched from
/// the first object through the track's largest object, as the reply to
/// SUBSCRIBE_OK reports it before the track's SUBSCRIBE is closed.
export async function readRecordedEventTimelines(
  session: MoqSession,
  namespace: string[]
): Promise<RecordedEventTimeline[]> {
  const catalog = await currentCatalog(session, namespace)
  const timelines: RecordedEventTimeline[] = []
  for (const track of extractCatalogTracks(catalog)) {
    if (track.packaging !== 'eventtimeline') {
      continue
    }
    timelines.push({
      name: track.name,
      eventType: track.eventType,
      payloads: await fetchTrackPayloads(session, namespace, track.name)
    })
  }
  return timelines
}

/// The chat and transcript events of a recorded broadcast's namespace: every
/// event timeline the catalog lists with a known `eventType`, merged and
/// sorted by media time. `participant` is the participant segment of the
/// replay namespace; it is the speaker of chat records, which name none.
/// Rejects when the catalog or an event payload cannot be read or parsed.
export async function readRecordedEvents(
  session: MoqSession,
  namespace: string[],
  participant: string
): Promise<TimelineEvent[]> {
  const events: TimelineEvent[] = []
  for (const { eventType, payloads } of await readRecordedEventTimelines(session, namespace)) {
    const kind = eventKindOf(eventType)
    if (kind) {
      for (const payload of payloads) {
        events.push(...eventRecords(payload, kind, participant))
      }
    }
  }
  return mergeEvents(events)
}

/// The newest object of a catalog, through SUBSCRIBE with a joining FETCH
/// (draft-ietf-moq-msf-02 §5).
async function currentCatalog(session: RecordedEventsSession, namespace: string[]): Promise<unknown> {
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
  session: RecordedEventsSession,
  namespace: string[],
  name: string
): Promise<Uint8Array[]> {
  const subscription = await session.subscribe(namespace, name)
  const largest = subscription.largest
  await subscription.close()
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

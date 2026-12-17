import { expect, test } from '@playwright/test'
import type { MoqLocation, MoqSession, MoqSubscription, ReceivedObject } from '../core/session'
import { readRecordedEventTimelines, readRecordedEvents } from './recordedEvents'

type CatalogSubscription = {
  objects: ReceivedObject[]
  failure?: Error
  closed: number
}

type TrackSubscription = {
  largest?: MoqLocation
  closeFailure?: Error
  closed: number
}

function object(groupId: bigint, objectId: bigint, payload: Uint8Array): ReceivedObject {
  return {
    groupId,
    subgroupId: 0n,
    objectId,
    objectStatus: undefined,
    objectPayload: payload,
    objectPayloadLength: payload.byteLength,
    locHeader: []
  }
}

function json(value: unknown): Uint8Array {
  return new TextEncoder().encode(JSON.stringify(value))
}

class FakeRecordedEventsSession {
  readonly catalogSubscriptions: CatalogSubscription[] = []
  readonly trackSubscriptions = new Map<string, TrackSubscription>()
  readonly fetches: { namespace: string[]; track: string; start: MoqLocation; end: MoqLocation }[] = []
  private readonly fetchResults = new Map<string, { objects?: ReceivedObject[]; failure?: Error }>()

  constructor(
    private readonly catalog: CatalogSubscription,
    private readonly tracks: Record<string, TrackSubscription>
  ) {}

  setFetch(track: string, result: { objects?: ReceivedObject[]; failure?: Error }): void {
    this.fetchResults.set(track, result)
  }

  asSession(): MoqSession {
    return this as unknown as MoqSession
  }

  async subscribeCurrentGroup(namespace: string[], track: string): Promise<MoqSubscription> {
    expect([namespace, track]).toEqual([['room', 'alice'], 'catalog'])
    const catalog = this.catalog
    return {
      async *[Symbol.asyncIterator]() {
        yield* catalog.objects
        if (catalog.failure) {
          throw catalog.failure
        }
      },
      close: async () => {
        catalog.closed += 1
      }
    } as unknown as MoqSubscription
  }

  async subscribe(namespace: string[], track: string): Promise<MoqSubscription> {
    expect(namespace).toEqual(['room', 'alice'])
    const subscription = this.tracks[track] ?? { largest: undefined, closed: 0 }
    this.trackSubscriptions.set(track, subscription)
    if (subscription.closeFailure) {
      return {
        largest: subscription.largest,
        close: async () => {
          subscription.closed += 1
          throw subscription.closeFailure
        }
      } as unknown as MoqSubscription
    }
    return {
      largest: subscription.largest,
      close: async () => {
        subscription.closed += 1
      }
    } as unknown as MoqSubscription
  }

  async fetch(namespace: string[], track: string, start: MoqLocation, end: MoqLocation): Promise<never> {
    this.fetches.push({ namespace, track, start, end })
    const result = this.fetchResults.get(track) ?? {}
    if (result.failure) {
      throw result.failure
    }
    return {
      async *[Symbol.asyncIterator]() {
        yield* result.objects ?? []
      }
    } as unknown as never
  }
}

const EVENT_CATALOG = json({
  version: 'draft-02',
  tracks: [
    { name: 'video', packaging: 'loc', role: 'video', isLive: false },
    { name: 'chat', packaging: 'eventtimeline', eventType: 'io.skyway.research.moqt.chat.v1', isLive: false },
    { name: 'transcript', packaging: 'eventtimeline', eventType: 'io.skyway.research.moqt.transcript.v1' },
    { name: 'action', packaging: 'eventtimeline', isLive: false }
  ]
})

test('the event timelines of a recorded broadcast are read from the current catalog through each largest object', async () => {
  // Arrange
  const catalog: CatalogSubscription = { objects: [object(3n, 0n, EVENT_CATALOG)], closed: 0 }
  const tracks = {
    chat: { largest: { groupId: 4n, objectId: 2n }, closed: 0 },
    transcript: { largest: { groupId: 1n, objectId: 0n }, closed: 0 },
    action: { largest: undefined, closed: 0 }
  }
  const session = new FakeRecordedEventsSession(catalog, tracks)
  const chat = object(1n, 0n, json([{ M: 1, data: { text: 'one' } }]))
  session.setFetch('chat', {
    objects: [
      object(1n, 0n, json([{ M: 1, data: { text: 'one' } }])),
      object(1n, 1n, new Uint8Array()),
      object(4n, 0n, json([{ M: 2, data: { text: 'two' } }]))
    ]
  })
  session.setFetch('transcript', { objects: [object(1n, 0n, json([{ M: 3, data: { text: 'three' } }]))] })

  // Act
  const timelines = await readRecordedEventTimelines(session.asSession(), ['room', 'alice'])

  // Assert: only event timeline tracks are fetched, from the first object through the largest, skipping empty objects
  expect(timelines).toEqual([
    {
      name: 'chat',
      eventType: 'io.skyway.research.moqt.chat.v1',
      payloads: [chat.objectPayload, json([{ M: 2, data: { text: 'two' } }])]
    },
    {
      name: 'transcript',
      eventType: 'io.skyway.research.moqt.transcript.v1',
      payloads: [json([{ M: 3, data: { text: 'three' } }])]
    },
    { name: 'action', eventType: undefined, payloads: [] }
  ])
  expect(catalog.closed).toBe(1)
  expect(tracks.chat.closed).toBe(1)
  expect(tracks.transcript.closed).toBe(1)
  expect(tracks.action.closed).toBe(1)
  expect(session.fetches).toEqual([
    {
      namespace: ['room', 'alice'],
      track: 'chat',
      start: { groupId: 0n, objectId: 0n },
      end: { groupId: 4n, objectId: 3n }
    },
    {
      namespace: ['room', 'alice'],
      track: 'transcript',
      start: { groupId: 0n, objectId: 0n },
      end: { groupId: 1n, objectId: 1n }
    }
  ])
})

test('a track whose largest object ID is the maximum is fetched through the whole group', async () => {
  // Arrange
  const catalog: CatalogSubscription = {
    objects: [
      object(
        0n,
        0n,
        json({
          tracks: [{ name: 'chat', packaging: 'eventtimeline', eventType: 'io.skyway.research.moqt.chat.v1' }]
        })
      )
    ],
    closed: 0
  }
  const session = new FakeRecordedEventsSession(catalog, {
    chat: { largest: { groupId: 7n, objectId: 0xffff_ffff_ffff_ffffn }, closed: 0 }
  })
  session.setFetch('chat', { objects: [] })

  // Act
  const [timeline] = await readRecordedEventTimelines(session.asSession(), ['room', 'alice'])

  // Assert
  expect(timeline.payloads).toEqual([])
  expect(session.fetches[0].end).toEqual({ groupId: 7n, objectId: 0n })
})

test('a broadcast with no catalog rejects and still closes its catalog subscription', async () => {
  // Arrange
  const catalog: CatalogSubscription = { objects: [], closed: 0 }
  const session = new FakeRecordedEventsSession(catalog, {})

  // Act / Assert
  await expect(readRecordedEventTimelines(session.asSession(), ['room', 'alice'])).rejects.toThrow(
    'room/alice has no catalog'
  )
  expect(catalog.closed).toBe(1)
})

test('a catalog subscription that fails closes and propagates its error', async () => {
  // Arrange
  const catalog: CatalogSubscription = { objects: [], failure: new Error('relay closed'), closed: 0 }
  const session = new FakeRecordedEventsSession(catalog, {})

  // Act / Assert
  await expect(readRecordedEventTimelines(session.asSession(), ['room', 'alice'])).rejects.toThrow('relay closed')
  expect(catalog.closed).toBe(1)
})

test('a malformed catalog object closes the subscription and throws', async () => {
  // Arrange
  const catalog: CatalogSubscription = { objects: [object(0n, 0n, new TextEncoder().encode('{'))], closed: 0 }
  const session = new FakeRecordedEventsSession(catalog, {})

  // Act / Assert
  await expect(readRecordedEventTimelines(session.asSession(), ['room', 'alice'])).rejects.toThrow()
  expect(catalog.closed).toBe(1)
})

test('a track subscription failure closes and propagates before fetching anything', async () => {
  // Arrange
  const tracks = {
    chat: { largest: undefined, closeFailure: new Error('unsubscribe failed'), closed: 0 }
  }
  const session = new FakeRecordedEventsSession(
    {
      objects: [
        object(
          0n,
          0n,
          json({ tracks: [{ name: 'chat', packaging: 'eventtimeline', eventType: 'io.skyway.research.moqt.chat.v1' }] })
        )
      ],
      closed: 0
    },
    tracks
  )

  // Act / Assert
  await expect(readRecordedEventTimelines(session.asSession(), ['room', 'alice'])).rejects.toThrow('unsubscribe failed')
  expect(tracks.chat.closed).toBe(1)
  expect(session.fetches).toEqual([])
})

test('a rejected fetch propagates its error after the track subscription is closed', async () => {
  // Arrange
  const tracks = { chat: { largest: { groupId: 1n, objectId: 0n }, closed: 0 } }
  const session = new FakeRecordedEventsSession(
    {
      objects: [
        object(
          0n,
          0n,
          json({ tracks: [{ name: 'chat', packaging: 'eventtimeline', eventType: 'io.skyway.research.moqt.chat.v1' }] })
        )
      ],
      closed: 0
    },
    tracks
  )
  session.setFetch('chat', { failure: new Error('fetch rejected') })

  // Act / Assert
  await expect(readRecordedEventTimelines(session.asSession(), ['room', 'alice'])).rejects.toThrow('fetch rejected')
  expect(tracks.chat.closed).toBe(1)
})

test('a fetch stream that fails mid-way propagates its error', async () => {
  // Arrange
  const session = new FakeRecordedEventsSession(
    {
      objects: [
        object(
          0n,
          0n,
          json({ tracks: [{ name: 'chat', packaging: 'eventtimeline', eventType: 'io.skyway.research.moqt.chat.v1' }] })
        )
      ],
      closed: 0
    },
    { chat: { largest: { groupId: 1n, objectId: 0n }, closed: 0 } }
  )
  session.setFetch('chat', { objects: [], failure: new Error('stream reset') })

  // Act / Assert
  await expect(readRecordedEventTimelines(session.asSession(), ['room', 'alice'])).rejects.toThrow('stream reset')
})

test('recorded events recognize legacy event types and merge repeats with the participant as chat speaker', async () => {
  // Arrange
  const catalog = json({
    tracks: [
      {
        name: 'chat',
        packaging: 'eventtimeline',
        eventType: 'com.skyway.chat.v1',
        role: 'chat'
      },
      {
        name: 'transcript',
        packaging: 'eventtimeline',
        eventType: 'io.skyway.research.moqt.transcript.v1',
        role: 'subtitle'
      },
      { name: 'other', packaging: 'eventtimeline', eventType: 'io.example.other.v1' }
    ]
  })
  const session = new FakeRecordedEventsSession(
    { objects: [object(0n, 0n, catalog)], closed: 0 },
    {
      chat: { largest: { groupId: 2n, objectId: 1n }, closed: 0 },
      transcript: { largest: { groupId: 1n, objectId: 0n }, closed: 0 },
      other: { largest: { groupId: 1n, objectId: 0n }, closed: 0 }
    }
  )
  session.setFetch('chat', {
    objects: [
      object(1n, 0n, json([{ M: 100, data: { text: 'hello' } }])),
      object(2n, 0n, json([{ M: 100, data: { text: 'hello' } }]))
    ]
  })
  session.setFetch('transcript', {
    objects: [
      object(
        1n,
        0n,
        json([
          { M: 200, data: { speaker: 'bob', text: 'old' } },
          { M: 200, data: { speaker: 'bob', text: 'corrected' } }
        ])
      )
    ]
  })
  session.setFetch('other', { objects: [object(1n, 0n, json([{ M: 1, data: { text: 'ignored' } }]))] })

  // Act
  const events = await readRecordedEvents(session.asSession(), ['room', 'alice'], 'alice')

  // Assert
  expect(events).toEqual([
    { at: 100_000, kind: 'chat', speaker: 'alice', text: 'hello' },
    { at: 200_000, kind: 'transcript', speaker: 'bob', text: 'corrected' }
  ])
})

test('a malformed recorded event payload rejects the read', async () => {
  // Arrange
  const session = new FakeRecordedEventsSession(
    {
      objects: [
        object(
          0n,
          0n,
          json({
            tracks: [{ name: 'chat', packaging: 'eventtimeline', eventType: 'io.skyway.research.moqt.chat.v1' }]
          })
        )
      ],
      closed: 0
    },
    { chat: { largest: { groupId: 1n, objectId: 0n }, closed: 0 } }
  )
  session.setFetch('chat', { objects: [object(1n, 0n, json([{ data: { text: 'no clock' } }]))] })

  // Act / Assert
  await expect(readRecordedEvents(session.asSession(), ['room', 'alice'], 'alice')).rejects.toThrow(
    'Event has no media time or text'
  )
})

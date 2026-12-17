import { expect, test } from '@playwright/test'
import type { CloseInfo, MoqFetch, MoqLocation, MoqSession, MoqSubscription, ReceivedObject } from '../core/session'
import { SessionClosedError } from '../core/session'
import { RequestError, RequestErrorCode } from '../core/requestError'
import { settle } from '../testing/settle'
import { BroadcastCatalog } from './player/broadcastCatalog'
import { FakeTextTrackSession } from './player/testing/fakeTextTrackSession'
import { readRecordedEvents } from './recordedEvents'

type CatalogSubscription = { objects: ReceivedObject[]; failure?: Error; closed: number }
type TrackSubscription = { largest?: MoqLocation; closeFailure?: Error; closed: number }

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
  readonly trackSubscriptions = new Map<string, TrackSubscription>()
  readonly subscribedTracks: string[] = []
  readonly closed = new Promise<CloseInfo>(() => {})
  catalogSubscribes = 0
  readonly fetches: { namespace: string[]; track: string; start: MoqLocation; end: MoqLocation }[] = []
  private readonly fetchResults = new Map<string, { objects?: ReceivedObject[]; failure?: Error }>()

  constructor(
    private readonly catalog: CatalogSubscription,
    private readonly tracks: Record<string, TrackSubscription>
  ) {}

  setFetch(track: string, result: { objects?: ReceivedObject[]; failure?: Error }): void {
    this.fetchResults.set(track, result)
  }

  get isOpen(): boolean {
    return true
  }

  asSession(): MoqSession {
    return this as unknown as MoqSession
  }

  async subscribeCurrentGroup(namespace: string[], track: string): Promise<MoqSubscription> {
    expect([namespace, track]).toEqual([['room', 'alice'], 'catalog'])
    this.catalogSubscribes += 1
    const catalog = this.catalog
    return {
      done: new Promise(() => {}),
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
    this.subscribedTracks.push(track)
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
    { name: 'reaction', packaging: 'eventtimeline', eventType: 'io.example.reaction.v1', isLive: false },
    { name: 'untyped', packaging: 'eventtimeline', isLive: false }
  ]
})

test('recorded events are read from the current catalog through each timeline largest object', async () => {
  // Arrange
  const catalog: CatalogSubscription = { objects: [object(3n, 0n, EVENT_CATALOG)], closed: 0 }
  const tracks = {
    chat: { largest: { groupId: 4n, objectId: 2n }, closed: 0 },
    transcript: { largest: { groupId: 1n, objectId: 0n }, closed: 0 },
    reaction: { largest: { groupId: 2n, objectId: 0n }, closed: 0 }
  }
  const session = new FakeRecordedEventsSession(catalog, tracks)
  session.setFetch('chat', {
    objects: [
      object(1n, 0n, new Uint8Array()),
      object(1n, 1n, json([{ M: 300, data: { text: 'two' } }])),
      object(4n, 0n, json([{ M: 100, data: { text: 'one' } }]))
    ]
  })
  session.setFetch('transcript', {
    objects: [object(1n, 0n, json([{ M: 200, data: { speaker: 'bob', text: 'hi' } }]))]
  })
  session.setFetch('reaction', {
    objects: [object(2n, 0n, json([{ M: 50, data: { emoji: '👍', count: 2 } }]))]
  })

  // Act
  const events = await readRecordedEvents(session.asSession(), ['room', 'alice'], 'alice')

  // Assert: every event timeline with an eventType is read, sorted by recording media time, empty objects skipped
  expect(events).toEqual([
    {
      atMicros: 50_000,
      eventType: 'io.example.reaction.v1',
      participant: 'alice',
      data: { emoji: '👍', count: 2 },
      speaker: 'alice'
    },
    {
      atMicros: 100_000,
      eventType: 'io.skyway.research.moqt.chat.v1',
      participant: 'alice',
      data: { text: 'one' },
      kind: 'chat',
      speaker: 'alice',
      text: 'one'
    },
    {
      atMicros: 200_000,
      eventType: 'io.skyway.research.moqt.transcript.v1',
      participant: 'alice',
      data: { speaker: 'bob', text: 'hi' },
      kind: 'transcript',
      speaker: 'bob',
      text: 'hi'
    },
    {
      atMicros: 300_000,
      eventType: 'io.skyway.research.moqt.chat.v1',
      participant: 'alice',
      data: { text: 'two' },
      kind: 'chat',
      speaker: 'alice',
      text: 'two'
    }
  ])
  expect(catalog.closed).toBe(1)
  expect(tracks.chat.closed).toBe(1)
  expect(tracks.transcript.closed).toBe(1)
  expect(tracks.reaction.closed).toBe(1)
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
    },
    {
      namespace: ['room', 'alice'],
      track: 'reaction',
      start: { groupId: 0n, objectId: 0n },
      end: { groupId: 2n, objectId: 1n }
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
        json({ tracks: [{ name: 'chat', packaging: 'eventtimeline', eventType: 'io.skyway.research.moqt.chat.v1' }] })
      )
    ],
    closed: 0
  }
  const session = new FakeRecordedEventsSession(catalog, {
    chat: { largest: { groupId: 7n, objectId: 0xffff_ffff_ffff_ffffn }, closed: 0 }
  })
  session.setFetch('chat', { objects: [] })

  // Act
  const events = await readRecordedEvents(session.asSession(), ['room', 'alice'], 'alice')

  // Assert
  expect(events).toEqual([])
  expect(session.fetches[0].end).toEqual({ groupId: 7n, objectId: 0n })
})

test('a broadcast with no catalog rejects and still closes its catalog subscription', async () => {
  // Arrange
  const catalog: CatalogSubscription = { objects: [], closed: 0 }
  const session = new FakeRecordedEventsSession(catalog, {})

  // Act / Assert
  await expect(readRecordedEvents(session.asSession(), ['room', 'alice'], 'alice')).rejects.toThrow(
    'room/alice has no catalog'
  )
  expect(catalog.closed).toBe(1)
})

test('a catalog subscription that fails closes and propagates its error', async () => {
  // Arrange
  const catalog: CatalogSubscription = { objects: [], failure: new Error('relay closed'), closed: 0 }
  const session = new FakeRecordedEventsSession(catalog, {})

  // Act / Assert
  await expect(readRecordedEvents(session.asSession(), ['room', 'alice'], 'alice')).rejects.toThrow('relay closed')
  expect(catalog.closed).toBe(1)
})

test('a malformed catalog object closes the subscription and throws', async () => {
  // Arrange
  const catalog: CatalogSubscription = { objects: [object(0n, 0n, new TextEncoder().encode('{'))], closed: 0 }
  const session = new FakeRecordedEventsSession(catalog, {})

  // Act / Assert
  await expect(readRecordedEvents(session.asSession(), ['room', 'alice'], 'alice')).rejects.toThrow()
  expect(catalog.closed).toBe(1)
})

test('a track subscription failure closes and propagates before fetching anything', async () => {
  // Arrange
  const tracks = { chat: { largest: undefined, closeFailure: new Error('unsubscribe failed'), closed: 0 } }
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
  await expect(readRecordedEvents(session.asSession(), ['room', 'alice'], 'alice')).rejects.toThrow(
    'unsubscribe failed'
  )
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
  await expect(readRecordedEvents(session.asSession(), ['room', 'alice'], 'alice')).rejects.toThrow('fetch rejected')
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
  await expect(readRecordedEvents(session.asSession(), ['room', 'alice'], 'alice')).rejects.toThrow('stream reset')
})

test('legacy chat is recognized, repeated records merge and a later transcript correction replaces the earlier one', async () => {
  // Arrange
  const catalog = json({
    tracks: [
      { name: 'chat', packaging: 'eventtimeline', eventType: 'com.skyway.chat.v1', role: 'chat' },
      {
        name: 'transcript',
        packaging: 'eventtimeline',
        eventType: 'io.skyway.research.moqt.transcript.v1',
        role: 'subtitle'
      }
    ]
  })
  const session = new FakeRecordedEventsSession(
    { objects: [object(0n, 0n, catalog)], closed: 0 },
    {
      chat: { largest: { groupId: 2n, objectId: 1n }, closed: 0 },
      transcript: { largest: { groupId: 1n, objectId: 0n }, closed: 0 }
    }
  )
  session.setFetch('chat', {
    objects: [
      object(
        1n,
        0n,
        json([
          { M: 100, data: { text: 'hello' } },
          { M: 100, data: { text: 'again' } }
        ])
      ),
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

  // Act
  const events = await readRecordedEvents(session.asSession(), ['room', 'alice'], 'alice')

  // Assert
  expect(events).toEqual([
    {
      atMicros: 100_000,
      eventType: 'com.skyway.chat.v1',
      participant: 'alice',
      data: { text: 'hello' },
      kind: 'chat',
      speaker: 'alice',
      text: 'hello'
    },
    {
      atMicros: 100_000,
      eventType: 'com.skyway.chat.v1',
      participant: 'alice',
      data: { text: 'again' },
      kind: 'chat',
      speaker: 'alice',
      text: 'again'
    },
    {
      atMicros: 200_000,
      eventType: 'io.skyway.research.moqt.transcript.v1',
      participant: 'alice',
      data: { speaker: 'bob', text: 'corrected' },
      kind: 'transcript',
      speaker: 'bob',
      text: 'corrected'
    }
  ])
})

test('malformed objects and records, records without a safe integer M and records of known types without text are skipped', async () => {
  // Arrange
  const catalog = json({
    tracks: [
      { name: 'chat', packaging: 'eventtimeline', eventType: 'io.skyway.research.moqt.chat.v1' },
      { name: 'reaction', packaging: 'eventtimeline', eventType: 'io.example.reaction.v1' }
    ]
  })
  const session = new FakeRecordedEventsSession(
    { objects: [object(0n, 0n, catalog)], closed: 0 },
    {
      chat: { largest: { groupId: 1n, objectId: 3n }, closed: 0 },
      reaction: { largest: { groupId: 1n, objectId: 1n }, closed: 0 }
    }
  )
  session.setFetch('chat', {
    objects: [
      object(1n, 0n, new TextEncoder().encode('{')),
      object(1n, 1n, json([{ data: { text: 'no clock' } }, { M: 1.5, data: { text: 'fraction' } }])),
      object(
        1n,
        2n,
        json([
          { M: 100, data: { text: 5 } },
          { M: '100', data: { text: 'string clock' } }
        ])
      ),
      object(1n, 3n, json([{ M: 200, data: { text: 'kept' } }]))
    ]
  })
  session.setFetch('reaction', {
    objects: [object(1n, 0n, json([{ M: 100, data: null }, { M: 100 }, { M: 100, data: ['x'] }]))]
  })

  // Act
  const events = await readRecordedEvents(session.asSession(), ['room', 'alice'], 'alice')

  // Assert
  expect(events).toEqual([
    {
      atMicros: 100_000,
      eventType: 'io.example.reaction.v1',
      participant: 'alice',
      data: null,
      speaker: 'alice'
    },
    {
      atMicros: 100_000,
      eventType: 'io.example.reaction.v1',
      participant: 'alice',
      data: ['x'],
      speaker: 'alice'
    },
    {
      atMicros: 200_000,
      eventType: 'io.skyway.research.moqt.chat.v1',
      participant: 'alice',
      data: { text: 'kept' },
      kind: 'chat',
      speaker: 'alice',
      text: 'kept'
    }
  ])
})

test('readRecordedEvents starts and waits for a fresh shared BroadcastCatalog, subscribing it and each event track once', async () => {
  // Arrange
  const catalog: CatalogSubscription = { objects: [object(0n, 0n, EVENT_CATALOG)], closed: 0 }
  const tracks = {
    chat: { largest: { groupId: 1n, objectId: 0n }, closed: 0 },
    transcript: { largest: { groupId: 1n, objectId: 0n }, closed: 0 },
    reaction: { largest: { groupId: 1n, objectId: 0n }, closed: 0 }
  }
  const session = new FakeRecordedEventsSession(catalog, tracks)
  session.setFetch('chat', { objects: [object(1n, 0n, json([{ M: 100, data: { text: 'hello' } }]))] })
  session.setFetch('transcript', {
    objects: [object(1n, 0n, json([{ M: 200, data: { speaker: 'bob', text: 'hi' } }]))]
  })
  session.setFetch('reaction', {
    objects: [object(1n, 0n, json([{ M: 50, data: { emoji: '👍' } }]))]
  })
  const shared = new BroadcastCatalog(session.asSession(), ['room', 'alice'])

  // Act: the shared catalog has not been started yet
  const events = await readRecordedEvents(session.asSession(), ['room', 'alice'], 'alice', shared)

  // Assert: the catalog was not subscribed again and each timeline was subscribed once
  expect(events.map(({ eventType, atMicros }) => [eventType, atMicros])).toEqual([
    ['io.example.reaction.v1', 50_000],
    ['io.skyway.research.moqt.chat.v1', 100_000],
    ['io.skyway.research.moqt.transcript.v1', 200_000]
  ])
  expect(session.catalogSubscribes).toBe(1)
  expect(session.subscribedTracks).toEqual(['chat', 'transcript', 'reaction'])
  expect(tracks.chat.closed).toBe(1)
  expect(tracks.transcript.closed).toBe(1)
  expect(tracks.reaction.closed).toBe(1)
  await shared.close()
  expect(catalog.closed).toBe(1)
})

class SharedCatalogSession extends FakeTextTrackSession {
  readonly fetches: { track: string; start: MoqLocation; end: MoqLocation }[] = []
  readonly fetchObjects = new Map<string, ReceivedObject[]>()
  catalogError: Error | undefined
  readonly closed: Promise<CloseInfo>
  readonly finishSession: (info: CloseInfo) => void

  constructor() {
    super()
    const deferred = Promise.withResolvers<CloseInfo>()
    this.closed = deferred.promise
    this.finishSession = deferred.resolve
  }

  override async subscribeCurrentGroup(
    namespace: string[],
    track: string,
    options: Parameters<FakeTextTrackSession['subscribeCurrentGroup']>[2] = {}
  ): Promise<MoqSubscription> {
    if (track === 'catalog' && this.catalogError) {
      throw this.catalogError
    }
    return super.subscribeCurrentGroup(namespace, track, options)
  }

  async fetch(_namespace: string[], track: string, start: MoqLocation, end: MoqLocation): Promise<MoqFetch> {
    this.fetches.push({ track, start, end })
    const objects = this.fetchObjects.get(track) ?? []
    return {
      async *[Symbol.asyncIterator]() {
        yield* objects
      }
    } as unknown as MoqFetch
  }
}

function sharedCatalogSession(): SharedCatalogSession {
  const fake = new SharedCatalogSession()
  fake.largest = { groupId: 1n, objectId: 0n }
  fake.fetchObjects.set('chat', [object(1n, 0n, json([{ M: 100, data: { text: 'hello' } }]))])
  return fake
}

test('a shared BroadcastCatalog that already has its catalog is read without another catalog SUBSCRIBE', async () => {
  // Arrange
  const fake = sharedCatalogSession()
  const shared = new BroadcastCatalog(fake.session, ['room', 'alice'])
  await shared.start()
  fake.open('catalog')[0].deliver(1n, new TextDecoder().decode(EVENT_CATALOG))
  await settle()

  // Act
  const events = await readRecordedEvents(fake.session, ['room', 'alice'], 'alice', shared)

  // Assert: the existing catalog was used, and each timeline was subscribed once
  expect(events.map(({ text }) => text)).toEqual(['hello'])
  expect(fake.subscriptions.filter(({ track }) => track === 'catalog')).toHaveLength(1)
  expect(fake.subscriptions.filter(({ track }) => track === 'chat')).toHaveLength(1)
  expect(fake.subscriptions.filter(({ track }) => track === 'transcript')).toHaveLength(1)
  expect(fake.subscriptions.filter(({ track }) => track === 'reaction')).toHaveLength(1)
  await shared.close()
})

test('a shared BroadcastCatalog started by readRecordedEvents is reused by a later listener and start', async () => {
  // Arrange
  const fake = sharedCatalogSession()
  const shared = new BroadcastCatalog(fake.session, ['room', 'alice'])

  // Act
  const reading = readRecordedEvents(fake.session, ['room', 'alice'], 'alice', shared)
  await settle()
  fake.open('catalog')[0].deliver(1n, new TextDecoder().decode(EVENT_CATALOG))
  const events = await reading
  const late: string[] = []
  shared.listen({
    onCatalog: (text) => late.push(text),
    onPublisherAbsent: () => {}
  })
  await shared.start()

  // Assert: the later reader gets the existing catalog and no second SUBSCRIBE is sent
  expect(events.map(({ text }) => text)).toEqual(['hello'])
  expect(late).toHaveLength(1)
  expect(fake.subscriptions.filter(({ track }) => track === 'catalog')).toHaveLength(1)
  await shared.close()
})

test('a shared BroadcastCatalog whose publisher is absent rejects without waiting for the publisher', async () => {
  // Arrange
  const fake = sharedCatalogSession()
  fake.absent = true
  const shared = new BroadcastCatalog(fake.session, ['room', 'alice'])

  // Act / Assert
  await expect(readRecordedEvents(fake.session, ['room', 'alice'], 'alice', shared)).rejects.toThrow(
    'room/alice has no catalog'
  )
  await shared.close()
})

test('a shared BroadcastCatalog whose start rejects propagates that error', async () => {
  // Arrange
  const fake = sharedCatalogSession()
  const failure = new Error('relay refused the catalog')
  fake.catalogError = failure
  const shared = new BroadcastCatalog(fake.session, ['room', 'alice'])

  // Act / Assert
  await expect(readRecordedEvents(fake.session, ['room', 'alice'], 'alice', shared)).rejects.toBe(failure)
})

test('a shared BroadcastCatalog that ends before its first catalog rejects', async () => {
  // Arrange
  const fake = sharedCatalogSession()
  const shared = new BroadcastCatalog(fake.session, ['room', 'alice'])
  await shared.start()

  // Act
  const reading = readRecordedEvents(fake.session, ['room', 'alice'], 'alice', shared)
  await settle()
  fake.open('catalog')[0].end({ code: 'TRACK_ENDED', reason: 'left' })

  // Assert
  await expect(reading).rejects.toThrow('room/alice has no catalog')
  await shared.close()
})

test('closing a shared BroadcastCatalog while readRecordedEvents waits rejects it', async () => {
  // Arrange
  const fake = sharedCatalogSession()
  const shared = new BroadcastCatalog(fake.session, ['room', 'alice'])
  await shared.start()
  const reading = readRecordedEvents(fake.session, ['room', 'alice'], 'alice', shared)
  await settle()

  // Act
  await shared.close()

  // Assert
  await expect(reading).rejects.toThrow('room/alice catalog closed')
})

test('closing the session while readRecordedEvents waits rejects with SessionClosedError', async () => {
  // Arrange
  const fake = sharedCatalogSession()
  const shared = new BroadcastCatalog(fake.session, ['room', 'alice'])
  await shared.start()
  const reading = readRecordedEvents(fake.session, ['room', 'alice'], 'alice', shared)
  await settle()

  // Act
  fake.finishSession({ code: 16, reason: 'lost' })

  // Assert
  await expect(reading).rejects.toBeInstanceOf(SessionClosedError)
  await shared.close()
})

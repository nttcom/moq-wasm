import { expect, test } from '@playwright/test'
import type { CloseInfo, MoqFetch, MoqLocation, MoqSubscription, ReceivedObject } from '../core/session'
import { SessionClosedError } from '../core/session'
import { settle } from '../testing/settle'
import { BroadcastCatalog } from './player/broadcastCatalog'
import { FakeTextTrackSession } from './player/testing/fakeTextTrackSession'
import { readRecordedEvents } from './recordedEvents'

const NS = ['room', 'alice']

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

type FetchResult = { objects?: ReceivedObject[]; failure?: Error }

class FakeRecordingSession extends FakeTextTrackSession {
  readonly fetches: { namespace: string[]; track: string; start: MoqLocation; end: MoqLocation }[] = []
  readonly fetchResults = new Map<string, FetchResult>()
  readonly largestByTrack = new Map<string, MoqLocation>()
  readonly closeFailures = new Map<string, Error>()
  catalogError: Error | undefined
  readonly closed: Promise<CloseInfo>
  readonly finishSession: (info: CloseInfo) => void

  constructor() {
    super()
    const deferred = Promise.withResolvers<CloseInfo>()
    this.closed = deferred.promise
    this.finishSession = deferred.resolve
  }

  setLargest(track: string, largest: MoqLocation): void {
    this.largestByTrack.set(track, largest)
  }

  setFetch(track: string, result: FetchResult): void {
    this.fetchResults.set(track, result)
  }

  override async subscribeCurrentGroup(
    namespace: string[],
    track: string,
    options: Parameters<FakeTextTrackSession['subscribeCurrentGroup']>[2] = {}
  ): Promise<MoqSubscription> {
    if (track === 'catalog' && this.catalogError) {
      throw this.catalogError
    }
    this.largest = this.largestByTrack.get(track) ?? { groupId: 1n, objectId: 0n }
    const subscription = await super.subscribeCurrentGroup(namespace, track, options)
    const failure = this.closeFailures.get(track)
    if (failure) {
      const close = subscription.close.bind(subscription)
      subscription.close = async () => {
        await close()
        throw failure
      }
    }
    return subscription
  }

  async fetch(namespace: string[], track: string, start: MoqLocation, end: MoqLocation): Promise<MoqFetch> {
    this.fetches.push({ namespace: [...namespace], track, start, end })
    const result = this.fetchResults.get(track) ?? {}
    return {
      async *[Symbol.asyncIterator]() {
        yield* result.objects ?? []
        if (result.failure) {
          throw result.failure
        }
      }
    } as unknown as MoqFetch
  }
}

function recordingSession(): FakeRecordingSession {
  return new FakeRecordingSession()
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

function decode(payload: Uint8Array): string {
  return new TextDecoder().decode(payload)
}

async function startedCatalog(fake: FakeRecordingSession, text = decode(EVENT_CATALOG)): Promise<BroadcastCatalog> {
  const catalog = new BroadcastCatalog(fake.session, NS)
  await catalog.start()
  fake.open('catalog')[0].deliver(1n, text)
  await settle()
  return catalog
}

test('recorded events are read through a BroadcastCatalog and each timeline largest object', async () => {
  // Arrange
  const fake = recordingSession()
  fake.setLargest('chat', { groupId: 4n, objectId: 2n })
  fake.setLargest('transcript', { groupId: 1n, objectId: 0n })
  fake.setLargest('reaction', { groupId: 2n, objectId: 0n })
  fake.setFetch('chat', {
    objects: [
      object(1n, 0n, new Uint8Array()),
      object(1n, 1n, json([{ M: 300, data: { text: 'two' } }])),
      object(4n, 0n, json([{ M: 100, data: { text: 'one' } }]))
    ]
  })
  fake.setFetch('transcript', {
    objects: [object(1n, 0n, json([{ M: 200, data: { speaker: 'bob', text: 'hi' } }]))]
  })
  fake.setFetch('reaction', {
    objects: [object(2n, 0n, json([{ M: 50, data: { emoji: '👍', count: 2 } }]))]
  })
  const catalog = await startedCatalog(fake)

  // Act
  const events = await readRecordedEvents(catalog, 'alice')

  // Assert: every event timeline with an eventType is read, sorted by media time, empty objects skipped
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
  expect(fake.fetches).toEqual([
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
  // Assert: the catalog was subscribed once and each timeline was subscribed once and closed
  expect(fake.subscriptions.filter(({ track }) => track === 'catalog')).toHaveLength(1)
  for (const track of ['chat', 'transcript', 'reaction']) {
    const subscriptions = fake.subscriptions.filter((subscription) => subscription.track === track)
    expect(subscriptions, track).toHaveLength(1)
    expect(subscriptions[0].closed, track).toBe(true)
  }
  await catalog.close()
})

test('a track whose largest object ID is the maximum is fetched through the whole group', async () => {
  // Arrange
  const fake = recordingSession()
  fake.setLargest('chat', { groupId: 7n, objectId: 0xffff_ffff_ffff_ffffn })
  const catalog = await startedCatalog(
    fake,
    decode(
      json({ tracks: [{ name: 'chat', packaging: 'eventtimeline', eventType: 'io.skyway.research.moqt.chat.v1' }] })
    )
  )

  // Act
  const events = await readRecordedEvents(catalog, 'alice')

  // Assert
  expect(events).toEqual([])
  expect(fake.fetches[0].end).toEqual({ groupId: 7n, objectId: 0n })
  await catalog.close()
})

test('readRecordedEvents starts and waits for a fresh BroadcastCatalog, subscribing it and each event track once', async () => {
  // Arrange
  const fake = recordingSession()
  fake.setFetch('chat', { objects: [object(1n, 0n, json([{ M: 100, data: { text: 'hello' } }]))] })
  fake.setFetch('transcript', {
    objects: [object(1n, 0n, json([{ M: 200, data: { speaker: 'bob', text: 'hi' } }]))]
  })
  fake.setFetch('reaction', { objects: [object(1n, 0n, json([{ M: 50, data: { emoji: '👍' } }]))] })
  const catalog = new BroadcastCatalog(fake.session, NS)

  // Act: the catalog has not been started or delivered yet
  const reading = readRecordedEvents(catalog, 'alice')
  await settle()
  fake.open('catalog')[0].deliver(1n, decode(EVENT_CATALOG))
  const events = await reading

  // Assert: the catalog was subscribed once and each timeline was subscribed once
  expect(events.map(({ eventType, atMicros }) => [eventType, atMicros])).toEqual([
    ['io.example.reaction.v1', 50_000],
    ['io.skyway.research.moqt.chat.v1', 100_000],
    ['io.skyway.research.moqt.transcript.v1', 200_000]
  ])
  expect(fake.subscriptions.filter(({ track }) => track === 'catalog')).toHaveLength(1)
  for (const track of ['chat', 'transcript', 'reaction']) {
    expect(
      fake.subscriptions.filter((subscription) => subscription.track === track),
      track
    ).toHaveLength(1)
  }
  await catalog.close()
})

test('a BroadcastCatalog started by readRecordedEvents is reused by a later listener and start', async () => {
  // Arrange
  const fake = recordingSession()
  fake.setFetch('chat', { objects: [object(1n, 0n, json([{ M: 100, data: { text: 'hello' } }]))] })
  const catalog = new BroadcastCatalog(fake.session, NS)

  // Act
  const reading = readRecordedEvents(catalog, 'alice')
  await settle()
  fake.open('catalog')[0].deliver(1n, decode(EVENT_CATALOG))
  const events = await reading
  const late: string[] = []
  catalog.listen({
    onCatalog: (text) => late.push(text),
    onPublisherAbsent: () => {}
  })
  await catalog.start()

  // Assert: the later reader gets the existing catalog and no second SUBSCRIBE is sent
  expect(events.map(({ text }) => text)).toEqual(['hello'])
  expect(late).toHaveLength(1)
  expect(fake.subscriptions.filter(({ track }) => track === 'catalog')).toHaveLength(1)
  await catalog.close()
})

test('a BroadcastCatalog that already has its catalog is read without another catalog SUBSCRIBE', async () => {
  // Arrange
  const fake = recordingSession()
  fake.setFetch('chat', { objects: [object(1n, 0n, json([{ M: 100, data: { text: 'hello' } }]))] })
  const catalog = await startedCatalog(fake)

  // Act
  const events = await readRecordedEvents(catalog, 'alice')

  // Assert
  expect(events.map(({ text }) => text)).toEqual(['hello'])
  expect(fake.subscriptions.filter(({ track }) => track === 'catalog')).toHaveLength(1)
  await catalog.close()
})

test('a catalog that is not a valid catalog rejects', async () => {
  // Arrange
  const fake = recordingSession()
  const catalog = await startedCatalog(fake, '{')

  // Act / Assert
  await expect(readRecordedEvents(catalog, 'alice')).rejects.toThrow()
  await catalog.close()
})

test('a BroadcastCatalog whose publisher is absent rejects without waiting for the publisher', async () => {
  // Arrange
  const fake = recordingSession()
  fake.absent = true
  const catalog = new BroadcastCatalog(fake.session, NS)

  // Act / Assert
  await expect(readRecordedEvents(catalog, 'alice')).rejects.toThrow('room/alice has no catalog')
  await catalog.close()
})

test('a BroadcastCatalog whose start rejects propagates that error', async () => {
  // Arrange
  const fake = recordingSession()
  const failure = new Error('relay refused the catalog')
  fake.catalogError = failure
  const catalog = new BroadcastCatalog(fake.session, NS)

  // Act / Assert
  await expect(readRecordedEvents(catalog, 'alice')).rejects.toBe(failure)
})

test('a BroadcastCatalog that ends before its first catalog rejects', async () => {
  // Arrange
  const fake = recordingSession()
  const catalog = new BroadcastCatalog(fake.session, NS)
  await catalog.start()

  // Act
  const reading = readRecordedEvents(catalog, 'alice')
  await settle()
  fake.open('catalog')[0].end({ code: 'TRACK_ENDED', reason: 'left' })

  // Assert
  await expect(reading).rejects.toThrow('room/alice has no catalog')
  await catalog.close()
})

test('closing the BroadcastCatalog while readRecordedEvents waits rejects it', async () => {
  // Arrange
  const fake = recordingSession()
  const catalog = new BroadcastCatalog(fake.session, NS)
  await catalog.start()
  const reading = readRecordedEvents(catalog, 'alice')
  await settle()

  // Act
  await catalog.close()

  // Assert
  await expect(reading).rejects.toThrow('room/alice catalog closed')
})

test('closing the session while readRecordedEvents waits rejects with SessionClosedError', async () => {
  // Arrange
  const fake = recordingSession()
  const catalog = new BroadcastCatalog(fake.session, NS)
  await catalog.start()
  const reading = readRecordedEvents(catalog, 'alice')
  await settle()

  // Act
  fake.finishSession({ code: 16, reason: 'lost' })

  // Assert
  await expect(reading).rejects.toBeInstanceOf(SessionClosedError)
  await catalog.close()
})

test('a track subscription failure closes and propagates before fetching anything', async () => {
  // Arrange
  const fake = recordingSession()
  fake.closeFailures.set('chat', new Error('unsubscribe failed'))
  const catalog = await startedCatalog(fake)

  // Act / Assert
  await expect(readRecordedEvents(catalog, 'alice')).rejects.toThrow('unsubscribe failed')
  expect(fake.fetches).toEqual([])
  expect(fake.subscriptions.find(({ track }) => track === 'chat')?.closed).toBe(true)
  await catalog.close()
})

test('a rejected fetch propagates its error after the track subscription is closed', async () => {
  // Arrange
  const fake = recordingSession()
  fake.setFetch('chat', { failure: new Error('fetch rejected') })
  const catalog = await startedCatalog(fake)

  // Act / Assert
  await expect(readRecordedEvents(catalog, 'alice')).rejects.toThrow('fetch rejected')
  expect(fake.subscriptions.find(({ track }) => track === 'chat')?.closed).toBe(true)
  await catalog.close()
})

test('a fetch stream that fails mid-way propagates its error', async () => {
  // Arrange
  const fake = recordingSession()
  fake.setFetch('chat', { objects: [object(1n, 0n, new Uint8Array())], failure: new Error('stream reset') })
  const catalog = await startedCatalog(fake)

  // Act / Assert
  await expect(readRecordedEvents(catalog, 'alice')).rejects.toThrow('stream reset')
  await catalog.close()
})

test('legacy chat is recognized, repeated records merge and a later transcript correction replaces the earlier one', async () => {
  // Arrange
  const fake = recordingSession()
  fake.setLargest('chat', { groupId: 2n, objectId: 1n })
  fake.setLargest('transcript', { groupId: 1n, objectId: 0n })
  fake.setFetch('chat', {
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
  fake.setFetch('transcript', {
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
  const document = json({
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
  const catalog = await startedCatalog(fake, decode(document))

  // Act
  const events = await readRecordedEvents(catalog, 'alice')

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
  await catalog.close()
})

test('malformed objects and records, records without a safe integer M and records of known types without text are skipped', async () => {
  // Arrange
  const fake = recordingSession()
  fake.setLargest('chat', { groupId: 1n, objectId: 3n })
  fake.setLargest('reaction', { groupId: 1n, objectId: 1n })
  fake.setFetch('chat', {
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
  fake.setFetch('reaction', {
    objects: [object(1n, 0n, json([{ M: 100, data: null }, { M: 100 }, { M: 100, data: ['x'] }]))]
  })
  const document = json({
    tracks: [
      { name: 'chat', packaging: 'eventtimeline', eventType: 'io.skyway.research.moqt.chat.v1' },
      { name: 'reaction', packaging: 'eventtimeline', eventType: 'io.example.reaction.v1' }
    ]
  })
  const catalog = await startedCatalog(fake, decode(document))

  // Act
  const events = await readRecordedEvents(catalog, 'alice')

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
  await catalog.close()
})

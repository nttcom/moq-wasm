import { expect, test } from '@playwright/test'
import { setSdkLogSink } from './log'
import { RequestError } from './requestError'
import {
  type MoqRangeFilter,
  MoqFetch,
  MoqNamespaceWatch,
  MoqSession,
  MoqSubscription,
  SessionClosedError,
  StreamResetError
} from './session'
import { settle } from '../testing/settle'

type Freed = { freed: number }

function wasmObject(objectId: bigint, payload: number[], freed: Freed, status?: number) {
  return {
    groupId: 4n,
    subgroupId: 0n,
    objectId,
    status,
    payload: new Uint8Array(payload),
    locHeader: [],
    free: () => {
      freed.freed += 1
    }
  }
}

function sequence<T>(items: T[]): () => Promise<T | undefined> {
  return async () => items.shift()
}

function wasmSubscription(overrides: Record<string, unknown>) {
  return {
    largest: undefined,
    done: new Promise(() => {}),
    next: sequence([]),
    nextEvent: sequence([]),
    nextGroup: sequence([]),
    setForward: async () => {},
    setPriority: async () => {},
    endBeforeGroup: async () => {},
    close: async () => {},
    free: () => {},
    ...overrides
  } as unknown as ConstructorParameters<typeof MoqSubscription>[0]
}

test('a subscription yields copies of its objects and frees each wasm object', async () => {
  // Arrange
  const freed = { freed: 0 }
  const subscription = new MoqSubscription(
    wasmSubscription({ next: sequence([wasmObject(0n, [1, 2], freed), wasmObject(1n, [3], freed)]) })
  )

  // Act
  const objects = []
  for await (const object of subscription) {
    objects.push(object)
  }

  // Assert
  expect(objects.map((object) => [object.objectId, [...object.objectPayload], object.objectPayloadLength])).toEqual([
    [0n, [1, 2], 2],
    [1n, [3], 1]
  ])
  expect(freed.freed).toBe(2)
})

test('the objects of a group keep their status and the group is freed once read', async () => {
  // Arrange
  const freed = { freed: 0 }
  const groupFreed = { freed: 0 }
  const group = {
    groupId: 4n,
    subgroupId: 0n,
    next: sequence([wasmObject(0n, [1], freed), wasmObject(1n, [], freed, 3)]),
    free: () => {
      groupFreed.freed += 1
    }
  }
  const subscription = new MoqSubscription(wasmSubscription({ nextGroup: sequence([group]) }))

  // Act
  const statuses = []
  for await (const received of subscription.groups()) {
    for await (const object of received) {
      statuses.push([received.groupId, object.objectId, object.objectStatus])
    }
  }

  // Assert
  expect(statuses).toEqual([
    [4n, 0n, undefined],
    [4n, 1n, 3]
  ])
  expect(groupFreed.freed).toBe(1)
})

test("a subscription's logs go with its session's newest token", async () => {
  // Arrange
  const tokens: (string | undefined)[] = []
  setSdkLogSink((_record, token) => tokens.push(token), 'debug')
  const group = { groupId: 4n, subgroupId: 0n, next: sequence([]), free: () => {} }
  const session = new MoqSession({
    closed: new Promise(() => {}),
    token: 'jwt-a',
    subscribe: async () =>
      wasmSubscription({
        nextGroup: sequence([group]),
        done: Promise.resolve({ code: 'TRACK_ENDED', reason: '', free: () => {} })
      })
  } as unknown as ConstructorParameters<typeof MoqSession>[0])
  const subscription = await session.subscribe(['live'], 'video')

  // Act
  for await (const _group of subscription.groups()) {
  }

  // Assert: the `subgroup header received` log carries the token
  expect(tokens).toEqual(['jwt-a'])
})

test('a request the relay rejects throws a RequestError with its code', async () => {
  // Arrange
  const rejection = Object.assign(new Error('track does not exist'), { code: 0x4n })
  const session = new MoqSession({
    closed: new Promise(() => {}),
    subscribe: async () => {
      throw rejection
    }
  } as unknown as ConstructorParameters<typeof MoqSession>[0])

  // Act
  const error = await session.subscribe(['live'], 'video').catch((error: unknown) => error)

  // Assert
  expect(error).toBeInstanceOf(RequestError)
  expect((error as RequestError).errorCode).toBe(0x4n)
})

test('transportStats copies the byte counts without RTT while unknown and frees the wasm object', () => {
  // Arrange
  let freed = 0
  const session = new MoqSession({
    closed: new Promise(() => {}),
    transportStats: () => ({
      sentBytes: 1200,
      receivedBytes: 3400,
      free: () => {
        freed += 1
      }
    })
  } as unknown as ConstructorParameters<typeof MoqSession>[0])

  // Act
  const stats = session.transportStats()

  // Assert
  expect(stats).toEqual({ sentBytes: 1200, receivedBytes: 3400 })
  expect('rttMs' in stats).toBe(false)
  expect(freed).toBe(1)
})

test('transportStats copies the RTT when known', () => {
  // Arrange
  let freed = 0
  const session = new MoqSession({
    closed: new Promise(() => {}),
    transportStats: () => ({
      sentBytes: 1200,
      receivedBytes: 3400,
      rttMs: 12.5,
      free: () => {
        freed += 1
      }
    })
  } as unknown as ConstructorParameters<typeof MoqSession>[0])

  // Act
  const stats = session.transportStats()

  // Assert
  expect(stats).toEqual({ sentBytes: 1200, receivedBytes: 3400, rttMs: 12.5 })
  expect(freed).toBe(1)
})

test('a subscription closed while a read is in flight is freed only once the read returns', async () => {
  // Arrange
  let freed = 0
  const { promise: nextGroup, resolve: resolveNextGroup } = Promise.withResolvers<undefined>()
  const subscription = new MoqSubscription(
    wasmSubscription({
      nextGroup: () => nextGroup,
      free: () => {
        freed += 1
      }
    })
  )
  const reading = (async () => {
    for await (const group of subscription.groups()) {
      void group
    }
  })()

  // Act
  await subscription.close()
  const freedWhileReading = freed
  resolveNextGroup(undefined)
  await reading

  // Assert
  expect(freedWhileReading).toBe(0)
  expect(freed).toBe(1)
})

test('a subscription closed while a forward update is in flight is freed only once the update returns', async () => {
  // Arrange
  let freed = 0
  const { promise: forwardSet, resolve: resolveForward } = Promise.withResolvers<void>()
  const subscription = new MoqSubscription(
    wasmSubscription({
      setForward: () => forwardSet,
      free: () => {
        freed += 1
      }
    })
  )
  const forwarding = subscription.setForward(true)

  // Act
  await subscription.close()
  const freedWhileForwarding = freed
  resolveForward()
  await forwarding

  // Assert
  expect(freedWhileForwarding).toBe(0)
  expect(freed).toBe(1)
})

function wasmNamespaceWatch(overrides: Record<string, unknown>) {
  return {
    next: sequence([]),
    close: async () => {},
    free: () => {},
    ...overrides
  } as unknown as ConstructorParameters<typeof MoqNamespaceWatch>[0]
}

test('a namespace watch yields each announcement and withdrawal and frees the watch once it ends', async () => {
  // Arrange
  let freed = 0
  const change = (namespace: string[], active: boolean) => ({ namespace, active, free: () => {} })
  const watch = new MoqNamespaceWatch(
    wasmNamespaceWatch({
      next: sequence([change(['room', 'alice'], true), change(['room', 'alice'], false)]),
      free: () => {
        freed += 1
      }
    })
  )

  // Act
  const events = []
  for await (const event of watch) {
    events.push(event)
  }

  // Assert
  expect(events).toEqual([
    { kind: 'announced', namespace: ['room', 'alice'] },
    { kind: 'withdrawn', namespace: ['room', 'alice'] }
  ])
  expect(freed).toBe(1)
})

test('a namespace watch closed while a read is in flight is freed only once both calls return', async () => {
  // Arrange
  let freed = 0
  const { promise: next, resolve: resolveNext } = Promise.withResolvers<undefined>()
  const watch = new MoqNamespaceWatch(
    wasmNamespaceWatch({
      next: () => next,
      free: () => {
        freed += 1
      }
    })
  )
  const reading = (async () => {
    for await (const event of watch) {
      void event
    }
  })()

  // Act
  await watch.close()
  const freedWhileReading = freed
  resolveNext(undefined)
  await reading

  // Assert
  expect(freedWhileReading).toBe(0)
  expect(freed).toBe(1)
})

type WasmClose = { code: number | undefined; reason: string; free: () => void }

function controllableClose() {
  const { promise, resolve } = Promise.withResolvers<WasmClose>()
  return {
    promise,
    resolve: (code: number | undefined, reason: string) => resolve({ code, reason, free: () => {} })
  }
}

function closingSession(closed: Promise<WasmClose>): MoqSession {
  return new MoqSession({
    closed,
    token: undefined,
    close: () => {}
  } as unknown as ConstructorParameters<typeof MoqSession>[0])
}

const SUBSCRIPTION_ITERATORS = ['objects', 'events', 'groups'] as const
type SubscriptionIteratorKind = (typeof SUBSCRIPTION_ITERATORS)[number]

function subscriptionIteratorSource(kind: SubscriptionIteratorKind, done: Promise<unknown>) {
  const freed = { freed: 0 }
  const second = Promise.withResolvers<undefined>()
  let calls = 0
  const next = async () => {
    if (calls++ > 0) {
      return second.promise
    }
    if (kind === 'groups') {
      return { groupId: 4n, subgroupId: 0n, next: sequence([]), free: () => {} }
    }
    return wasmObject(0n, [1], freed)
  }
  const method = kind === 'objects' ? 'next' : kind === 'events' ? 'nextEvent' : 'nextGroup'
  return { inner: wasmSubscription({ [method]: next, done }), second, freed }
}

async function readSubscriptionIterator(
  kind: SubscriptionIteratorKind,
  subscription: MoqSubscription,
  items: unknown[]
): Promise<void> {
  if (kind === 'objects') {
    for await (const item of subscription) {
      items.push(item)
    }
  } else if (kind === 'events') {
    for await (const item of subscription.events()) {
      items.push(item)
    }
  } else {
    for await (const item of subscription.groups()) {
      items.push(item)
    }
  }
}

function watchSource() {
  const second = Promise.withResolvers<undefined>()
  let calls = 0
  const inner = wasmNamespaceWatch({
    next: async () => (calls++ > 0 ? second.promise : { namespace: ['room', 'alice'], active: true, free: () => {} })
  })
  return { inner, second }
}

async function readWatch(watch: MoqNamespaceWatch, events: unknown[]): Promise<void> {
  for await (const event of watch) {
    events.push(event)
  }
}

for (const kind of SUBSCRIPTION_ITERATORS) {
  test(`subscription ${kind} throws SessionClosedError with the CloseInfo after the objects when the session is lost`, async () => {
    // Arrange: the session ends while the read waits, after one object arrived
    const closed = controllableClose()
    const session = closingSession(closed.promise)
    const { inner, second } = subscriptionIteratorSource(kind, Promise.resolve(undefined))
    const subscription = new MoqSubscription(inner, session)
    const items: unknown[] = []
    let settled = false
    const reading = readSubscriptionIterator(kind, subscription, items)
      .then(
        () => undefined,
        (error: unknown) => error
      )
      .finally(() => {
        settled = true
      })
    await settle()

    // Act: the read returns undefined before `closed` settles
    second.resolve(undefined)
    await settle()
    const waitedForClosed = !settled
    closed.resolve(1, 'the relay connection was lost')
    const error = await reading

    // Assert: what arrived was delivered, and the error carries the close
    expect(waitedForClosed).toBe(true)
    expect(items).toHaveLength(1)
    expect(error).toBeInstanceOf(SessionClosedError)
    expect((error as SessionClosedError).closeInfo).toEqual({ code: 1, reason: 'the relay connection was lost' })
    expect(await subscription.done).toBeUndefined()
  })

  test(`subscription ${kind} ends normally when the caller closes the subscription`, async () => {
    // Arrange
    const closed = controllableClose()
    const session = closingSession(closed.promise)
    const { inner, second } = subscriptionIteratorSource(kind, Promise.resolve(undefined))
    const subscription = new MoqSubscription(inner, session)
    const items: unknown[] = []
    const reading = readSubscriptionIterator(kind, subscription, items)
    await settle()

    // Act
    await subscription.close()
    second.resolve(undefined)
    await reading

    // Assert
    expect(items).toHaveLength(1)
  })

  test(`subscription ${kind} ends normally when the caller closes the session`, async () => {
    // Arrange
    const closed = controllableClose()
    const session = closingSession(closed.promise)
    const { inner, second } = subscriptionIteratorSource(kind, Promise.resolve(undefined))
    const subscription = new MoqSubscription(inner, session)
    const items: unknown[] = []
    const reading = readSubscriptionIterator(kind, subscription, items)
    await settle()

    // Act
    session.close()
    second.resolve(undefined)
    await reading

    // Assert
    expect(items).toHaveLength(1)
  })

  test(`subscription ${kind} ends normally on PUBLISH_DONE`, async () => {
    // Arrange
    const closed = controllableClose()
    const session = closingSession(closed.promise)
    const done = Promise.resolve({ code: 'TRACK_ENDED', reason: 'track ended', free: () => {} })
    const { inner, second } = subscriptionIteratorSource(kind, done)
    const subscription = new MoqSubscription(inner, session)
    const items: unknown[] = []
    const reading = readSubscriptionIterator(kind, subscription, items)
    await settle()

    // Act
    second.resolve(undefined)
    await reading

    // Assert
    expect(items).toHaveLength(1)
    expect(await subscription.done).toEqual({ code: 'TRACK_ENDED', reason: 'track ended' })
  })
}

test('a namespace watch throws SessionClosedError with the CloseInfo after the events when the session is lost', async () => {
  // Arrange: the session ends while the read waits, after one event arrived
  const closed = controllableClose()
  const session = closingSession(closed.promise)
  const { inner, second } = watchSource()
  const watch = new MoqNamespaceWatch(inner, session)
  const events: unknown[] = []
  let settled = false
  const reading = readWatch(watch, events)
    .then(
      () => undefined,
      (error: unknown) => error
    )
    .finally(() => {
      settled = true
    })
  await settle()

  // Act: the read returns undefined before `closed` settles
  second.resolve(undefined)
  await settle()
  const waitedForClosed = !settled
  closed.resolve(0x100, 'going away')
  const error = await reading

  // Assert
  expect(waitedForClosed).toBe(true)
  expect(events).toEqual([{ kind: 'announced', namespace: ['room', 'alice'] }])
  expect(error).toBeInstanceOf(SessionClosedError)
  expect((error as SessionClosedError).closeInfo).toEqual({ code: 0x100, reason: 'going away' })
})

test('a namespace watch ends normally when the caller closes the watch', async () => {
  // Arrange
  const { inner, second } = watchSource()
  const localSession = closingSession(controllableClose().promise)
  const watch = new MoqNamespaceWatch(inner, localSession)
  const events: unknown[] = []
  const reading = readWatch(watch, events)
  await settle()

  // Act
  await watch.close()
  second.resolve(undefined)
  await reading

  // Assert
  expect(events).toHaveLength(1)
})

test('a namespace watch ends normally when the caller closes the session', async () => {
  // Arrange
  const { inner, second } = watchSource()
  const localSession = closingSession(controllableClose().promise)
  const watch = new MoqNamespaceWatch(inner, localSession)
  const events: unknown[] = []
  const reading = readWatch(watch, events)
  await settle()

  // Act
  localSession.close()
  second.resolve(undefined)
  await reading

  // Assert
  expect(events).toHaveLength(1)
})

test('a subscribe passes its subscriber priority to the wasm session', async () => {
  // Arrange
  const priorities: unknown[] = []
  const session = new MoqSession({
    closed: new Promise(() => {}),
    subscribe: async (...args: unknown[]) => {
      priorities.push(args[4])
      return wasmSubscription({})
    }
  } as unknown as ConstructorParameters<typeof MoqSession>[0])

  // Act
  await session.subscribe(['room', 'alice'], 'audio', { priority: 0 })

  // Assert
  expect(priorities).toEqual([0])
})

/// Every `subscribe*` method records the wasm arguments it is called with.
function recordingSubscribeSession(): { session: MoqSession; calls: unknown[][] } {
  const calls: unknown[][] = []
  const record = async (...args: unknown[]) => {
    calls.push(args)
    return wasmSubscription({})
  }
  const session = new MoqSession({
    closed: new Promise(() => {}),
    subscribe: record,
    subscribeCurrentGroup: record,
    subscribeGroupStart: record
  } as unknown as ConstructorParameters<typeof MoqSession>[0])
  return { session, calls }
}

test('a delivery timeout that is not a whole number of milliseconds from 1 up is refused before the wasm call', async () => {
  // Arrange
  const { session, calls } = recordingSubscribeSession()
  const subscribes = [
    (deliveryTimeoutMs: number) => session.subscribe(['live'], 'video', { deliveryTimeoutMs }),
    (deliveryTimeoutMs: number) => session.subscribeCurrentGroup(['live'], 'video', { deliveryTimeoutMs }),
    (deliveryTimeoutMs: number) => session.subscribeGroupStart(['live'], 'video', 60, { deliveryTimeoutMs })
  ]

  // Act
  const errors: unknown[] = []
  for (const subscribe of subscribes) {
    for (const deliveryTimeoutMs of [1.5, -1, 2 ** 32]) {
      errors.push(
        await subscribe(deliveryTimeoutMs).then(
          () => undefined,
          (error: unknown) => error
        )
      )
    }
  }

  // Assert: all three refuse it, and none reaches the wasm session
  expect(errors).toHaveLength(9)
  for (const error of errors) {
    expect(error).toBeInstanceOf(RangeError)
  }
  expect(calls).toEqual([])
})

test('a subscribe passes its delivery timeout to the wasm session', async () => {
  // Arrange
  const timeouts: unknown[] = []
  const session = new MoqSession({
    closed: new Promise(() => {}),
    subscribe: async (...args: unknown[]) => {
      timeouts.push(args[5])
      return wasmSubscription({})
    }
  } as unknown as ConstructorParameters<typeof MoqSession>[0])

  // Act
  await session.subscribe(['room', 'alice'], 'video', { deliveryTimeoutMs: 2_000 })

  // Assert
  expect(timeouts).toEqual([2_000])
})

test('a rendezvous timeout that is not a whole number of milliseconds from 0 up is refused before the wasm call', async () => {
  // Arrange
  const { session, calls } = recordingSubscribeSession()
  const subscribes = [
    (rendezvousTimeoutMs: number) => session.subscribe(['live'], 'video', { rendezvousTimeoutMs }),
    (rendezvousTimeoutMs: number) => session.subscribeCurrentGroup(['live'], 'video', { rendezvousTimeoutMs }),
    (rendezvousTimeoutMs: number) => session.subscribeGroupStart(['live'], 'video', 60, { rendezvousTimeoutMs })
  ]

  // Act
  const errors: unknown[] = []
  for (const subscribe of subscribes) {
    for (const rendezvousTimeoutMs of [1.5, -1, Number.NaN, 2 ** 32]) {
      errors.push(
        await subscribe(rendezvousTimeoutMs).then(
          () => undefined,
          (error: unknown) => error
        )
      )
    }
  }

  // Assert: all three refuse it, and none reaches the wasm session
  expect(errors).toHaveLength(12)
  for (const error of errors) {
    expect(error).toBeInstanceOf(RangeError)
  }
  expect(calls).toEqual([])
})

test('a subscriber priority that is not a whole number from 0 to 255 is refused before the wasm call', async () => {
  // Arrange
  const { session, calls } = recordingSubscribeSession()
  const subscribes = [
    (priority: number) => session.subscribe(['live'], 'video', { priority }),
    (priority: number) => session.subscribeCurrentGroup(['live'], 'video', { priority }),
    (priority: number) => session.subscribeGroupStart(['live'], 'video', 60, { priority })
  ]

  // Act
  const errors: unknown[] = []
  for (const subscribe of subscribes) {
    for (const priority of [1.5, -1, Number.NaN, 256]) {
      errors.push(
        await subscribe(priority).then(
          () => undefined,
          (error: unknown) => error
        )
      )
    }
  }

  // Assert: all three refuse it, and none reaches the wasm session
  expect(errors).toHaveLength(12)
  for (const error of errors) {
    expect(error).toBeInstanceOf(RangeError)
  }
  expect(calls).toEqual([])
})

test('a subscribe passes its rendezvous timeout to the wasm session', async () => {
  // Arrange
  const rendezvousTimeouts: unknown[] = []
  const session = new MoqSession({
    closed: new Promise(() => {}),
    subscribe: async (...args: unknown[]) => {
      rendezvousTimeouts.push(args[6])
      return wasmSubscription({})
    }
  } as unknown as ConstructorParameters<typeof MoqSession>[0])

  // Act
  await session.subscribe(['room', 'alice'], 'video', { rendezvousTimeoutMs: 0 })

  // Assert
  expect(rendezvousTimeouts).toEqual([0])
})

test('a subscribe passes its highest subscriber priority to the wasm session', async () => {
  // Arrange
  const priorities: unknown[] = []
  const session = new MoqSession({
    closed: new Promise(() => {}),
    subscribe: async (...args: unknown[]) => {
      priorities.push(args[4])
      return wasmSubscription({})
    }
  } as unknown as ConstructorParameters<typeof MoqSession>[0])

  // Act
  await session.subscribe(['room', 'alice'], 'video', { priority: 255 })

  // Assert
  expect(priorities).toEqual([255])
})

test('a publisher priority that is not a whole number from 0 to 255 is refused before the wasm call', async () => {
  // Arrange
  const priorities: unknown[] = []
  const session = new MoqSession({
    closed: new Promise(() => {}),
    publishTrack: async (...args: unknown[]) => {
      priorities.push(args[5])
      return {}
    }
  } as unknown as ConstructorParameters<typeof MoqSession>[0])
  const publish = (priority: number) => session.publishTrack(['live'], 'video', { priority })

  // Act
  const errors: unknown[] = []
  for (const priority of [1.5, -1, Number.NaN, 256]) {
    errors.push(
      await publish(priority).then(
        () => undefined,
        (error: unknown) => error
      )
    )
  }

  // Assert: every value is refused, and none reaches the wasm session
  expect(errors).toHaveLength(4)
  for (const error of errors) {
    expect(error).toBeInstanceOf(RangeError)
  }
  expect(priorities).toEqual([])
})

test('a publish track passes its publisher priority to the wasm session', async () => {
  // Arrange
  const priorities: unknown[] = []
  const session = new MoqSession({
    closed: new Promise(() => {}),
    publishTrack: async (...args: unknown[]) => {
      priorities.push(args[5])
      return {}
    }
  } as unknown as ConstructorParameters<typeof MoqSession>[0])

  // Act
  await session.publishTrack(['room', 'alice'], 'video', { priority: 0 })
  await session.publishTrack(['room', 'alice'], 'video', { priority: 255 })

  // Assert
  expect(priorities).toEqual([0, 255])
})

test('a subscription priority that is not a whole number from 0 to 255 is refused before the wasm call', async () => {
  // Arrange
  const priorities: unknown[] = []
  const subscription = new MoqSubscription(
    wasmSubscription({
      setPriority: async (priority: unknown) => {
        priorities.push(priority)
      }
    })
  )

  // Act
  const errors: unknown[] = []
  for (const priority of [1.5, -1, Number.NaN, 256]) {
    errors.push(
      await subscription.setPriority(priority).then(
        () => undefined,
        (error: unknown) => error
      )
    )
  }

  // Assert: every value is refused, and none reaches the wasm subscription
  expect(errors).toHaveLength(4)
  for (const error of errors) {
    expect(error).toBeInstanceOf(RangeError)
  }
  expect(priorities).toEqual([])
})

test('a subscription passes its subscriber priority to the wasm subscription', async () => {
  // Arrange
  const priorities: unknown[] = []
  const subscription = new MoqSubscription(
    wasmSubscription({
      setPriority: async (priority: unknown) => {
        priorities.push(priority)
      }
    })
  )

  // Act
  await subscription.setPriority(0)
  await subscription.setPriority(255)

  // Assert
  expect(priorities).toEqual([0, 255])
})

test('a new group after that is not a whole number from 0 to 4294967295 is refused before the wasm call', async () => {
  // Arrange
  const { session, calls } = recordingSubscribeSession()

  // Act
  const errors: unknown[] = []
  for (const newGroupAfter of [1.5, -1, Number.NaN, 2 ** 32]) {
    errors.push(
      await session.subscribeGroupStart(['live'], 'video', newGroupAfter).then(
        () => undefined,
        (error: unknown) => error
      )
    )
  }

  // Assert: every value is refused, and none reaches the wasm session
  expect(errors).toHaveLength(4)
  for (const error of errors) {
    expect(error).toBeInstanceOf(RangeError)
  }
  expect(calls).toEqual([])
})

test('a subscribe group start passes its new group after to the wasm session', async () => {
  // Arrange
  const { session, calls } = recordingSubscribeSession()

  // Act
  await session.subscribeGroupStart(['room', 'alice'], 'video', 0)
  await session.subscribeGroupStart(['room', 'alice'], 'video', 2 ** 32 - 1)

  // Assert
  expect(calls.map((args) => args[2])).toEqual([0, 2 ** 32 - 1])
})

test('the events of a subscription are its objects and the streams the publisher reset', async () => {
  // Arrange
  const freed = { freed: 0 }
  const reset = {
    groupId: 4n,
    code: 'INTERNAL_ERROR',
    free: () => {
      freed.freed += 1
    }
  }
  const subscription = new MoqSubscription(
    wasmSubscription({ nextEvent: sequence<unknown>([wasmObject(0n, [1], freed), reset]) })
  )

  // Act
  const events = []
  for await (const event of subscription.events()) {
    events.push(event.kind === 'object' ? `object ${event.object.objectId}` : `reset ${event.groupId} ${event.code}`)
  }

  // Assert
  expect(events).toEqual(['object 0', 'reset 4 INTERNAL_ERROR'])
  expect(freed.freed).toBe(2)
})

test('a group the publisher reset throws a StreamResetError with the code', async () => {
  // Arrange
  const rejection = Object.assign(new Error('subgroup stream reset with CANCELLED'), { streamResetCode: 'CANCELLED' })
  const group = {
    groupId: 4n,
    subgroupId: 0n,
    next: async () => {
      throw rejection
    },
    free: () => {}
  }
  const subscription = new MoqSubscription(wasmSubscription({ nextGroup: sequence([group]) }))

  // Act
  let error: unknown
  for await (const received of subscription.groups()) {
    error = await (async () => {
      for await (const _object of received) {
      }
    })().catch((error: unknown) => error)
  }

  // Assert
  expect(error).toBeInstanceOf(StreamResetError)
  expect((error as StreamResetError).code).toBe('CANCELLED')
})

test('a fetch the publisher reset throws a StreamResetError with the code after its objects', async () => {
  // Arrange
  const freed = { freed: 0 }
  const rejection = Object.assign(new Error('fetch stream reset with INTERNAL_ERROR'), {
    streamResetCode: 'INTERNAL_ERROR'
  })
  const objects = [wasmObject(0n, [1], freed)]
  const stream = {
    next: async () => {
      const object = objects.shift()
      if (object) {
        return object
      }
      throw rejection
    },
    free: () => {}
  }
  const fetch = new MoqFetch(stream as unknown as ConstructorParameters<typeof MoqFetch>[0])

  // Act
  const received: bigint[] = []
  const error = await (async () => {
    for await (const object of fetch) {
      received.push(object.objectId)
    }
  })().catch((error: unknown) => error)

  // Assert
  expect(received).toEqual([0n])
  expect(error).toBeInstanceOf(StreamResetError)
  expect((error as StreamResetError).code).toBe('INTERNAL_ERROR')
})

test('range filters of a subscribe, a fetch and an update reach wasm with their set id', async () => {
  // Arrange
  const sent: unknown[] = []
  const inner = wasmSubscription({
    updateRangeFilters: async (filters: unknown) => {
      sent.push(filters)
    }
  })
  const session = new MoqSession({
    closed: new Promise(() => {}),
    subscribe: async (...args: unknown[]) => {
      sent.push(args.at(-1))
      return inner
    },
    fetch: async (...args: unknown[]) => {
      sent.push(args.at(-1))
      return { next: sequence([]), free: () => {} }
    }
  } as unknown as ConstructorParameters<typeof MoqSession>[0])
  const keyframes = [{ on: 'objectId' as const, ranges: [[0, 0] as const] }]
  const loud = [{ on: { objectProperty: 0x0c }, ranges: [[0, 40] as const, [128] as const], setId: 1 }]
  const location = { groupId: 0n, objectId: 0n }

  // Act
  const subscription = await session.subscribe(['live'], 'video', { rangeFilters: keyframes })
  await session.fetch(['live'], 'video', location, location, { rangeFilters: keyframes })
  await subscription.updateRangeFilters(loud)
  await subscription.updateRangeFilters([])

  // Assert
  const sentKeyframes = [{ on: 'objectId', ranges: [[0, 0]], setId: 0 }]
  expect(sent).toEqual([
    sentKeyframes,
    sentKeyframes,
    [
      {
        on: { objectProperty: 0x0c },
        ranges: [
          [0, 40],
          [128, undefined]
        ],
        setId: 1
      }
    ],
    []
  ])
})

test('a range filter wasm would misread or refuse is a RangeError and sends nothing', async () => {
  // Arrange
  let requests = 0
  const session = new MoqSession({
    closed: new Promise(() => {}),
    subscribe: async () => {
      requests += 1
      return wasmSubscription({})
    }
  } as unknown as ConstructorParameters<typeof MoqSession>[0])
  const invalid = [
    { on: 'objectId', ranges: [[5, 3]] },
    { on: 'objectId', ranges: [[-1]] },
    { on: 'objectId', ranges: [[0.5]] },
    { on: 'objectId', ranges: [[Number.MAX_SAFE_INTEGER + 1]] },
    { on: 'objectId', ranges: [[0, 0]], setId: 256 },
    { on: { objectProperty: Number.MAX_SAFE_INTEGER + 1 }, ranges: [[0, 0]] },
    { on: 'groupId', ranges: [[0, 0]] }
  ] as unknown as MoqRangeFilter[]

  // Act
  const errors = await Promise.all(
    invalid.map((filter) =>
      session.subscribe(['live'], 'video', { rangeFilters: [filter] }).catch((error: unknown) => error)
    )
  )

  // Assert
  expect(errors.map((error) => error instanceof RangeError)).toEqual(invalid.map(() => true))
  expect(requests).toBe(0)
})

import { expect, test } from '@playwright/test'
import { BroadcastCatalog, type BroadcastCatalogListener, catalogText } from './broadcastCatalog'
import { RequestErrorCode } from '../../core/requestError'
import { SessionClosedError, type PublishDone } from '../../core/session'
import { FakeTextTrackSession } from './testing/fakeTextTrackSession'
import { settle } from '../../testing/settle'
import { collectReportedErrors } from '../internal/testing/reportedErrors'

const reported = collectReportedErrors()

type Heard = { catalogs: string[]; absences: (PublishDone | undefined)[] }

function recordingListener(): { listener: BroadcastCatalogListener; heard: Heard } {
  const heard: Heard = { catalogs: [], absences: [] }
  return {
    listener: {
      onCatalog: (text) => heard.catalogs.push(text),
      onPublisherAbsent: (done) => heard.absences.push(done)
    },
    heard
  }
}

test('every listener reads the catalog of one SUBSCRIBE, a late one at once', async () => {
  const fake = new FakeTextTrackSession()
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  const first = recordingListener()
  const late = recordingListener()
  catalog.listen(first.listener)

  await Promise.all([catalog.start(), catalog.start()])
  fake.open('catalog')[0].deliver(1n, 'v1')
  await settle()
  catalog.listen(late.listener)

  expect(fake.subscriptions).toHaveLength(1)
  expect(fake.subscriptions[0].options).toEqual({ priority: 0 })
  expect(first.heard.catalogs).toEqual(['v1'])
  expect(late.heard.catalogs).toEqual(['v1'])
})

test('a catalog of an older group than the newest one is ignored', async () => {
  const fake = new FakeTextTrackSession()
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  const { listener, heard } = recordingListener()
  catalog.listen(listener)
  await catalog.start()
  const [subscription] = fake.open('catalog')

  subscription.deliver(5n, 'new')
  subscription.deliver(4n, 'replaced publisher')
  await settle()

  expect(heard.catalogs).toEqual(['new'])
})

test('a removed listener hears nothing more', async () => {
  const fake = new FakeTextTrackSession()
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  const { listener, heard } = recordingListener()
  const unlisten = catalog.listen(listener)
  await catalog.start()

  unlisten()
  fake.open('catalog')[0].deliver(1n, 'v1')
  await settle()

  expect(heard.catalogs).toEqual([])
})

test('a namespace nobody publishes is reported absent, then read once its publisher appears', async () => {
  const fake = new FakeTextTrackSession()
  fake.absent = true
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  const { listener, heard } = recordingListener()
  catalog.listen(listener)

  await catalog.start()
  fake.absent = false
  await expect.poll(() => fake.open('catalog').length, { timeout: 5_000 }).toBe(1)
  fake.open('catalog')[0].deliver(1n, 'v1')
  await settle()

  expect(heard.absences).toEqual([undefined])
  expect(heard.catalogs).toEqual(['v1'])
})

test('a relay that waits for the publisher answers the catalog SUBSCRIBE once the publisher appears', async () => {
  const fake = new FakeTextTrackSession()
  fake.absent = true
  fake.holdsForPublisher = true
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  const { listener, heard } = recordingListener()
  catalog.listen(listener)
  await catalog.start()
  await settle()
  const heldBeforeAppearing = fake.heldCount

  fake.appear()
  await settle()
  fake.open('catalog')[0].deliver(1n, 'v1')
  await settle()

  // Assert: told absent by the first SUBSCRIBE, then held instead of retried after a pause
  expect(heldBeforeAppearing).toBe(1)
  expect(heard.absences).toEqual([undefined])
  expect(heard.catalogs).toEqual(['v1'])
})

test('a catalog SUBSCRIBE whose rendezvous timed out is sent again at once', async () => {
  const fake = new FakeTextTrackSession()
  fake.absent = true
  fake.holdsForPublisher = true
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  await catalog.start()
  await settle()

  fake.timeOutHeld()
  await settle()

  expect(fake.heldCount).toBe(1)
  await catalog.close()
})

test('a held SUBSCRIBE answered after close and a new start unsubscribes only itself', async () => {
  const fake = new FakeTextTrackSession()
  fake.absent = true
  fake.holdsForPublisher = true
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  await catalog.start()
  await settle()
  await catalog.close()
  await catalog.start()
  await settle()

  fake.appear()
  await settle()

  // Assert: the held SUBSCRIBE was unsubscribed; the new start subscribed after it
  expect(fake.subscriptions).toHaveLength(2)
  expect(fake.open('catalog')).toHaveLength(1)
})

test('a start after close sends no second SUBSCRIBE before the first is answered', async () => {
  const fake = new FakeTextTrackSession()
  fake.holdNextSubscribe()
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  void catalog.start()
  await catalog.close()

  const restarted = catalog.start()
  await settle()
  const sentWhileUnanswered = fake.subscriptions.length
  fake.releaseSubscribe()
  await restarted

  // Assert: the first one is unsubscribed before the second is sent
  expect(sentWhileUnanswered).toBe(0)
  expect(fake.subscriptions.map(({ closed }) => closed)).toEqual([true, false])
})

test('a start after close while the relay holds the SUBSCRIBE reports the publisher absent at once', async () => {
  const fake = new FakeTextTrackSession()
  fake.absent = true
  fake.holdsForPublisher = true
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  await catalog.start()
  await settle()
  await catalog.close()
  const { listener, heard } = recordingListener()
  catalog.listen(listener)

  await catalog.start()
  await settle()

  expect(heard.absences).toEqual([undefined])
  expect(fake.heldCount).toBe(1)
})

test('a SUBSCRIBE refused after close and a new start leaves the new start in place', async () => {
  const fake = new FakeTextTrackSession()
  fake.holdNextSubscribe()
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  const refused = expect(catalog.start()).rejects.toThrow('refused')
  await catalog.close()
  const restarted = catalog.start()

  fake.releaseSubscribe(0x1n)
  await refused
  await restarted
  await catalog.start()

  // Assert: the last start returned the running one instead of subscribing again
  expect(fake.open('catalog')).toHaveLength(1)
})

test('a start after a refused wait for the publisher subscribes again', async () => {
  const fake = new FakeTextTrackSession()
  fake.absent = true
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'], { onLog: () => {} })
  fake.refuseNextSubscribe(RequestErrorCode.TrackDoesNotExist)
  fake.refuseNextSubscribe(0x1n)
  await catalog.start()
  await settle()
  fake.appear()

  const text = catalogText(catalog)
  await settle()

  // Assert: the absence from before the refusal does not reject the new read
  const [subscription] = fake.open('catalog')
  subscription.deliver(1n, 'catalog')
  expect(await text).toBe('catalog')
})

test('a PUBLISH_DONE of the catalog reports the publisher absent with it and subscribes again', async () => {
  const fake = new FakeTextTrackSession()
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  const { listener, heard } = recordingListener()
  catalog.listen(listener)
  await catalog.start()
  const done: PublishDone = { code: 'TRACK_ENDED', reason: 'left' }

  fake.open('catalog')[0].end(done)
  await settle()

  expect(heard.absences).toEqual([done])
  await expect.poll(() => fake.subscriptions.length, { timeout: 5_000 }).toBe(2)
})

test('close unsubscribes the catalog and a later start subscribes it again', async () => {
  const fake = new FakeTextTrackSession()
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  await catalog.start()

  await catalog.close()
  const openAfterClose = fake.open('catalog').length
  await catalog.start()

  expect(openAfterClose).toBe(0)
  expect(fake.open('catalog')).toHaveLength(1)
})

test('a listener whose onCatalog throws is reported and every listener still hears each catalog', async () => {
  const fake = new FakeTextTrackSession()
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  const error = new Error('onCatalog bug')
  const { listener, heard } = recordingListener()
  catalog.listen({
    ...listener,
    onCatalog: (text) => {
      listener.onCatalog(text)
      throw error
    }
  })
  const other = recordingListener()
  catalog.listen(other.listener)
  await catalog.start()

  fake.open('catalog')[0].deliver(1n, 'v1')
  fake.open('catalog')[0].deliver(2n, 'v2')
  await settle()

  expect(reported).toEqual([error, error])
  expect(heard.catalogs).toEqual(['v1', 'v2'])
  expect(other.heard.catalogs).toEqual(['v1', 'v2'])
})

test('an onPublisherAbsent that throws is reported and the catalog is still subscribed again', async () => {
  const fake = new FakeTextTrackSession()
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  const error = new Error('onPublisherAbsent bug')
  catalog.listen({ onCatalog: () => {}, onPublisherAbsent: () => throwError(error) })
  await catalog.start()

  fake.open('catalog')[0].end({ code: 'TRACK_ENDED', reason: 'left' })
  await settle()

  expect(reported).toEqual([error])
  await expect.poll(() => fake.subscriptions.length, { timeout: 5_000 }).toBe(2)
})

test('an onLog that throws is reported and the catalog is still subscribed', async () => {
  const fake = new FakeTextTrackSession()
  const error = new Error('onLog bug')
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'], { onLog: () => throwError(error) })

  await catalog.start()

  // Assert: `subscribed room/alice/catalog` is logged once
  expect(reported).toEqual([error])
  expect(fake.open('catalog')).toHaveLength(1)
})

function throwError(error: Error): never {
  throw error
}

test('close tells listeners onClosed and a later start still notifies them', async () => {
  const fake = new FakeTextTrackSession()
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  let closed = 0
  const catalogs: string[] = []
  catalog.listen({
    onCatalog: (text) => catalogs.push(text),
    onPublisherAbsent: () => {},
    onClosed: () => {
      closed += 1
    }
  })
  await catalog.start()

  await catalog.close()
  await catalog.start()
  fake.open('catalog')[0].deliver(1n, 'v1')
  await settle()

  expect(closed).toBe(1)
  expect(catalogs).toEqual(['v1'])
})

test('a decryption error is told once per reason until a catalog object arrives', async () => {
  const fake = new FakeTextTrackSession()
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  const errors: string[] = []
  catalog.listen({
    onCatalog: () => {},
    onPublisherAbsent: () => {},
    onDecryptionError: (reason) => errors.push(reason)
  })
  await catalog.start()
  const [subscription] = fake.open('catalog')

  subscription.outcome('wrong-key')
  subscription.outcome('wrong-key')
  subscription.outcome('not-encrypted')
  await settle()

  expect(errors).toEqual(['wrong-key', 'not-encrypted'])

  subscription.outcome(undefined)
  subscription.outcome('wrong-key')
  await settle()

  expect(errors).toEqual(['wrong-key', 'not-encrypted', 'wrong-key'])
})

test('a listener added after a decryption error is told the unresolved reasons', async () => {
  const fake = new FakeTextTrackSession()
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  await catalog.start()
  fake.open('catalog')[0].outcome('missing-key')
  const errors: string[] = []

  catalog.listen({
    onCatalog: () => {},
    onPublisherAbsent: () => {},
    onDecryptionError: (reason) => errors.push(reason)
  })

  expect(errors).toEqual(['missing-key'])
})

test('a decryption error is told again after the publisher leaves and returns', async () => {
  const fake = new FakeTextTrackSession()
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  const errors: string[] = []
  catalog.listen({
    onCatalog: () => {},
    onPublisherAbsent: () => {},
    onDecryptionError: (reason) => errors.push(reason)
  })
  await catalog.start()
  const done: PublishDone = { code: 'TRACK_ENDED', reason: 'left' }
  fake.open('catalog')[0].outcome('wrong-key')
  await settle()

  // Act: the publisher leaves; a late error on the ended subscription is not told
  fake.open('catalog')[0].end(done)
  await settle()
  fake.open('catalog')[0].outcome('wrong-key')
  await settle()

  expect(errors).toEqual(['wrong-key'])
  await expect.poll(() => fake.subscriptions.length, { timeout: 5_000 }).toBe(2)

  // Act: the publisher returns with the same reason
  fake.subscriptions.at(-1)!.outcome('wrong-key')
  await settle()

  expect(errors).toEqual(['wrong-key', 'wrong-key'])
})

test('a listener whose onDecryptionError throws is reported and every listener still hears the error', async () => {
  const fake = new FakeTextTrackSession()
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  const error = new Error('onDecryptionError bug')
  const errors: string[] = []
  catalog.listen({
    onCatalog: () => {},
    onPublisherAbsent: () => {},
    onDecryptionError: () => {
      throw error
    }
  })
  catalog.listen({
    onCatalog: () => {},
    onPublisherAbsent: () => {},
    onDecryptionError: (reason) => errors.push(reason)
  })
  await catalog.start()

  fake.open('catalog')[0].outcome('wrong-key')
  await settle()

  expect(reported).toEqual([error])
  expect(errors).toEqual(['wrong-key'])
})

test('catalogText resolves with the catalog text and starts the subscription if needed', async () => {
  const fake = new FakeTextTrackSession()
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])

  const reading = catalogText(catalog)
  await settle()
  fake.open('catalog')[0].deliver(1n, 'v1')

  await expect(reading).resolves.toBe('v1')
  await catalog.close()
})

test('catalogText rejects when the publisher is absent', async () => {
  const fake = new FakeTextTrackSession()
  fake.absent = true
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])

  await expect(catalogText(catalog)).rejects.toThrow('room/alice has no catalog')
  await catalog.close()
})

test('catalogText rejects when the catalog closes while it waits', async () => {
  const fake = new FakeTextTrackSession()
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  await catalog.start()
  const reading = catalogText(catalog)
  await settle()

  await catalog.close()

  await expect(reading).rejects.toThrow('room/alice catalog closed')
})

test('catalogText rejects with SessionClosedError when the session closes while it waits', async () => {
  const fake = new FakeTextTrackSession()
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  await catalog.start()
  const reading = catalogText(catalog)
  await settle()

  fake.finishSession({ code: 16, reason: 'lost' })

  await expect(reading).rejects.toBeInstanceOf(SessionClosedError)
  await catalog.close()
})

for (const reason of ['missing-key', 'not-encrypted', 'malformed'] as const) {
  test(`catalogText rejects on the decryption error ${reason}`, async () => {
    const fake = new FakeTextTrackSession()
    const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
    const reading = catalogText(catalog)
    await settle()

    fake.open('catalog')[0].outcome(reason)

    await expect(reading).rejects.toThrow(`room/alice catalog cannot be decrypted: ${reason}`)
    await catalog.close()
  })
}

test('catalogText waits through wrong-key for a catalog it can decrypt', async () => {
  const fake = new FakeTextTrackSession()
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  const reading = catalogText(catalog)
  await settle()
  const subscription = fake.open('catalog')[0]

  subscription.outcome('wrong-key')
  subscription.outcome(undefined)
  subscription.deliver(1n, 'v1')

  await expect(reading).resolves.toBe('v1')
  await catalog.close()
})

test('catalogText waits on wrong-key after an older not-encrypted', async () => {
  const fake = new FakeTextTrackSession()
  const catalog = new BroadcastCatalog(fake.session, ['room', 'alice'])
  await catalog.start()
  const subscription = fake.open('catalog')[0]
  subscription.outcome('not-encrypted')
  subscription.outcome('wrong-key')

  const reading = catalogText(catalog)
  subscription.outcome(undefined)
  subscription.deliver(1n, 'v1')

  await expect(reading).resolves.toBe('v1')
  await catalog.close()
})

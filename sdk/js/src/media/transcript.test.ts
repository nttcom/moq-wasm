import { expect, test } from '@playwright/test'
import type { LogRecord } from '../core/init'
import { setSdkLogSink } from '../core/log'
import { RequestError, RequestErrorCode } from '../core/requestError'
import { SessionClosedError, type PublishDone, type PublishDoneCode } from '../core/session'
import { type TranscriptRecord, subscribeTranscript } from './transcript'
import { FakeMediaEnvironment } from './player/testing/fakeMediaEnvironment'
import { FakeTextTrackSession } from './player/testing/fakeTextTrackSession'
import { settle } from '../testing/settle'
import { collectReportedErrors } from './internal/testing/reportedErrors'

const ROOM = ['app', 'room']
const reported = collectReportedErrors()
const realSetTimeout = globalThis.setTimeout.bind(globalThis)
const FINAL_DONE_CODES: PublishDoneCode[] = ['TRACK_ENDED', 'SUBSCRIPTION_ENDED', 'UNAUTHORIZED', 'MALFORMED_TRACK']
const RESUMABLE_DONE_CODES: PublishDoneCode[] = [
  'TOO_FAR_BEHIND',
  'INTERNAL_ERROR',
  'GOING_AWAY',
  'EXPIRED',
  'UPDATE_FAILED',
  'EXCESSIVE_LOAD'
]

let environment: FakeMediaEnvironment | undefined

test.afterEach(() => {
  environment?.uninstall()
  environment = undefined
})

function fakeTimers(): FakeMediaEnvironment {
  environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  return environment
}

async function settleReal(): Promise<void> {
  await new Promise<void>((resolve) => realSetTimeout(resolve, 0))
}

function watchDone(done: Promise<PublishDone | undefined>): {
  readonly value: () => PublishDone | undefined
  readonly settled: () => boolean
} {
  let value: PublishDone | undefined
  let settled = false
  void done.then((result) => {
    value = result
    settled = true
  })
  return { value: () => value, settled: () => settled }
}

const record = (t: number, speaker: string, text: string) => JSON.stringify([{ T: t, data: { speaker, text } }])

test('the transcript of the transcriber is read from the current group', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const heard: TranscriptRecord[][] = []

  // Act
  await subscribeTranscript(fake.session, ROOM, (records) => heard.push(records))

  // Assert
  expect(fake.subscriptions.map(({ namespace, track }) => [namespace, track])).toEqual([
    [['app', 'room', 'bots', 'transcriber'], 'transcript']
  ])
  expect(heard).toEqual([])
})

test('records up to the largest object came with history and later ones are live', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  fake.largest = { groupId: 10n, objectId: 1n }
  const heard: TranscriptRecord[][] = []
  await subscribeTranscript(fake.session, ROOM, (records) => heard.push(records))
  const [subscription] = fake.open('transcript')

  // Act
  subscription.deliver(10n, record(1_000, 'alice', 'こんにちは'), 0n)
  subscription.deliver(10n, record(2_000, 'bob', 'どうも'), 1n)
  subscription.deliver(10n, record(3_000, 'carol', 'よろしく'), 2n)
  await settle()

  // Assert: every change hands the whole timeline
  expect(heard.map((records) => records.map(({ speaker, live }) => `${speaker}:${live}`))).toEqual([
    ['alice:false'],
    ['alice:false', 'bob:false'],
    ['alice:false', 'bob:false', 'carol:true']
  ])
})

test('a SUBSCRIBE the relay rejects rejects with its RequestError', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  fake.absent = true

  // Act
  const subscribed = subscribeTranscript(fake.session, ROOM, () => {})

  // Assert
  await expect(subscribed).rejects.toBeInstanceOf(RequestError)
})

test('after close no records are handed, even from a read pending at close, and the track is unsubscribed', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const heard: TranscriptRecord[][] = []
  const transcript = await subscribeTranscript(fake.session, ROOM, (records) => heard.push(records))
  const [subscription] = fake.subscriptions
  await settle()

  // Act
  const closing = transcript.close()
  subscription.deliver(10n, record(1_000, 'alice', 'こんにちは'))
  await closing
  await settle()

  // Assert
  expect(subscription.closed).toBe(true)
  expect(heard).toEqual([])
})

test('done resolves with the PUBLISH_DONE the transcriber ends the transcript with', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const transcript = await subscribeTranscript(fake.session, ROOM, () => {})

  // Act
  fake.subscriptions[0].end({ code: 'TRACK_ENDED', reason: 'track ended' })

  // Assert
  expect(await transcript.done).toEqual({ code: 'TRACK_ENDED', reason: 'track ended' })
})

test('done resolves to undefined when the session ends without PUBLISH_DONE', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const transcript = await subscribeTranscript(fake.session, ROOM, () => {})

  // Act
  fake.subscriptions[0].end(undefined)

  // Assert
  expect(await transcript.done).toBeUndefined()
})

test('an onRecords that throws is reported and the later records are still handed', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const error = new Error('onRecords bug')
  const heard: number[] = []
  await subscribeTranscript(fake.session, ROOM, (records) => {
    heard.push(records.length)
    throw error
  })
  const [subscription] = fake.open('transcript')

  // Act
  subscription.deliver(10n, record(1_000, 'alice', 'こんにちは'), 0n)
  subscription.deliver(10n, record(2_000, 'bob', 'どうも'), 1n)
  await settle()

  // Assert
  expect(reported).toEqual([error, error])
  expect(heard).toEqual([1, 2])
})

test('a first SUBSCRIBE the relay rejects as a duplicate subscription is sent again after 1 s', async () => {
  // Arrange
  const clock = fakeTimers()
  const fake = new FakeTextTrackSession()
  fake.refuseNextSubscribe(RequestErrorCode.DuplicateSubscription)

  // Act
  const subscribing = subscribeTranscript(fake.session, ROOM, () => {}).catch((reason: unknown) => reason)
  await settleReal()
  clock.advanceTo(clock.nowMs + 1_000)
  await subscribing

  // Assert
  expect(fake.subscriptions).toHaveLength(1)
})

test('a first SUBSCRIBE the relay rejects with an internal error or timeout is sent again after 1 s', async () => {
  // Arrange
  const clock = fakeTimers()
  const fake = new FakeTextTrackSession()
  const logged: LogRecord[] = []
  setSdkLogSink((record) => logged.push(record), 'warn')
  fake.refuseNextSubscribe(RequestErrorCode.InternalError)
  fake.refuseNextSubscribe(RequestErrorCode.Timeout)

  // Act
  const subscribing = subscribeTranscript(fake.session, ROOM, () => {})
  await settleReal()

  // Assert: each refused SUBSCRIBE is warned and sent again only after 1 s
  expect(fake.subscriptions).toHaveLength(0)
  clock.advanceTo(clock.nowMs + 1_000)
  await settleReal()
  expect(fake.subscriptions).toHaveLength(0)
  clock.advanceTo(clock.nowMs + 1_000)
  await subscribing
  expect(fake.subscriptions).toHaveLength(1)
  expect(logged.map(({ level, message }) => [level, message])).toEqual([
    ['warn', 'subscribing to the transcript failed'],
    ['warn', 'subscribing to the transcript failed']
  ])
})

test('a first SUBSCRIBE the relay rejects with another error rejects at once without retrying', async () => {
  // Arrange
  const clock = fakeTimers()
  const fake = new FakeTextTrackSession()
  fake.refuseNextSubscribe(RequestErrorCode.NotSupported)

  // Act
  const subscribing = subscribeTranscript(fake.session, ROOM, () => {}).catch((reason: unknown) => reason)
  await settleReal()
  clock.advanceTo(clock.nowMs + 1_000)

  // Assert
  const error = await subscribing
  expect(error).toBeInstanceOf(RequestError)
  expect((error as RequestError).errorCode).toBe(RequestErrorCode.NotSupported)
  expect(fake.subscriptions).toHaveLength(0)
})

test('a final PUBLISH_DONE resolves done and subscribes no more', async () => {
  // Arrange
  const clock = fakeTimers()

  for (const code of FINAL_DONE_CODES) {
    const fake = new FakeTextTrackSession()
    const transcript = await subscribeTranscript(fake.session, ROOM, () => {})
    const done = { code, reason: code }

    // Act
    fake.subscriptions[0].end(done)

    // Assert
    expect(await transcript.done).toEqual(done)
    clock.advanceTo(clock.nowMs + 1_000)
    await settleReal()
    expect(fake.subscriptions).toHaveLength(1)
  }
})

test('a resumable PUBLISH_DONE keeps done pending and subscribes again after 1 s', async () => {
  // Arrange
  const clock = fakeTimers()

  for (const code of RESUMABLE_DONE_CODES) {
    const fake = new FakeTextTrackSession()
    const transcript = await subscribeTranscript(fake.session, ROOM, () => {})
    const done = watchDone(transcript.done)

    // Act
    fake.subscriptions[0].end({ code, reason: code })
    await settleReal()

    // Assert: one wait, then a second subscription replaces the first while done stays pending
    expect(done.settled()).toBe(false)
    expect(fake.subscriptions).toHaveLength(1)
    clock.advanceTo(clock.nowMs + 1_000)
    await settleReal()
    expect(fake.subscriptions).toHaveLength(2)
    expect(fake.subscriptions.map(({ closed }) => closed)).toEqual([true, false])
    expect(done.settled()).toBe(false)
    await transcript.close()
    await settleReal()
  }
})

test('a SUBSCRIBE that fails with a timeout while following is sent again after 1 s', async () => {
  // Arrange
  const clock = fakeTimers()
  const fake = new FakeTextTrackSession()
  const logged: LogRecord[] = []
  setSdkLogSink((record) => logged.push(record), 'warn')
  const transcript = await subscribeTranscript(fake.session, ROOM, () => {})
  fake.subscriptions[0].end({ code: 'GOING_AWAY', reason: 'away' })
  await settleReal()
  fake.refuseNextSubscribe(RequestErrorCode.Timeout)

  // Act
  clock.advanceTo(clock.nowMs + 1_000)
  await settleReal()
  expect(fake.subscriptions).toHaveLength(1)
  clock.advanceTo(clock.nowMs + 1_000)
  await settleReal()

  // Assert
  expect(fake.subscriptions).toHaveLength(2)
  expect(logged.map(({ level, message }) => [level, message])).toEqual([
    ['warn', 'subscribing to the transcript failed']
  ])
  await transcript.close()
})

test('done resolves with the last PUBLISH_DONE when the next SUBSCRIBE is rejected', async () => {
  // Arrange
  const clock = fakeTimers()
  const fake = new FakeTextTrackSession()
  const transcript = await subscribeTranscript(fake.session, ROOM, () => {})
  const done = { code: 'TOO_FAR_BEHIND', reason: 'behind' } as const
  const result = watchDone(transcript.done)

  // Act
  fake.subscriptions[0].end(done)
  await settleReal()
  expect(result.settled()).toBe(false)
  fake.refuseNextSubscribe(RequestErrorCode.TrackDoesNotExist)
  clock.advanceTo(clock.nowMs + 1_000)

  // Assert
  expect(await transcript.done).toEqual(done)
  expect(fake.subscriptions).toHaveLength(1)
})

test('done resolves to undefined when the next SUBSCRIBE is rejected after the session closed', async () => {
  // Arrange
  const clock = fakeTimers()
  const fake = new FakeTextTrackSession()
  const transcript = await subscribeTranscript(fake.session, ROOM, () => {})
  const result = watchDone(transcript.done)
  fake.subscriptions[0].end({ code: 'EXPIRED', reason: 'expired' })
  await settleReal()
  expect(result.settled()).toBe(false)
  fake.holdNextSubscribe()
  clock.advanceTo(clock.nowMs + 1_000)
  await settleReal()

  // Act
  fake.sessionOpen = false
  fake.releaseSubscribe(RequestErrorCode.TrackDoesNotExist)

  // Assert
  expect(await transcript.done).toBeUndefined()
  expect(result.settled()).toBe(true)
  expect(fake.subscriptions).toHaveLength(1)
})

test('a read failure is warned, closes the subscription and subscribes again after 1 s', async () => {
  // Arrange
  const clock = fakeTimers()
  const fake = new FakeTextTrackSession()
  const logged: LogRecord[] = []
  setSdkLogSink((record) => logged.push(record), 'warn')
  const transcript = await subscribeTranscript(fake.session, ROOM, () => {})
  const [first] = fake.subscriptions
  const result = watchDone(transcript.done)

  // Act
  first.fail(new Error('read failed'))
  await settleReal()

  // Assert: warned and unsubscribed, with no new SUBSCRIBE before the wait
  expect(first.closed).toBe(true)
  expect(logged.map(({ level, message, fields }) => [level, message, fields.error])).toEqual([
    ['warn', 'reading the transcript failed', 'read failed']
  ])
  expect(fake.subscriptions).toHaveLength(1)
  expect(result.settled()).toBe(false)
  clock.advanceTo(clock.nowMs + 1_000)
  await settleReal()
  expect(fake.subscriptions).toHaveLength(2)
  expect(result.settled()).toBe(false)
  await transcript.close()
})

test('done resolves to undefined when reading fails and the next SUBSCRIBE cannot follow', async () => {
  // Arrange
  const clock = fakeTimers()
  const fake = new FakeTextTrackSession()
  const transcript = await subscribeTranscript(fake.session, ROOM, () => {})
  const result = watchDone(transcript.done)
  fake.subscriptions[0].fail(new Error('read failed'))
  await settleReal()
  fake.refuseNextSubscribe(RequestErrorCode.TrackDoesNotExist)

  // Act
  clock.advanceTo(clock.nowMs + 1_000)
  await settleReal()

  // Assert
  expect(result.settled()).toBe(true)
  expect(result.value()).toBeUndefined()
  expect(fake.subscriptions).toHaveLength(1)
})

test('the session ending does not subscribe again', async () => {
  // Arrange
  const clock = fakeTimers()
  const fake = new FakeTextTrackSession()
  const transcript = await subscribeTranscript(fake.session, ROOM, () => {})
  const result = watchDone(transcript.done)

  // Act
  fake.subscriptions[0].end(undefined)
  await settleReal()
  clock.advanceTo(clock.nowMs + 1_000)
  await settleReal()

  // Assert
  expect(result.settled()).toBe(true)
  expect(result.value()).toBeUndefined()
  expect(fake.subscriptions).toHaveLength(1)
})

test('a session closed while reading ends done without a warning or a new subscription', async () => {
  // Arrange
  const clock = fakeTimers()
  const fake = new FakeTextTrackSession()
  const logged: LogRecord[] = []
  setSdkLogSink((record) => logged.push(record), 'warn')
  const transcript = await subscribeTranscript(fake.session, ROOM, () => {})
  const result = watchDone(transcript.done)

  // Act
  fake.subscriptions[0].fail(new SessionClosedError({ code: undefined, reason: 'closed' }))
  await settleReal()
  fake.subscriptions[0].end(undefined)
  await settleReal()
  clock.advanceTo(clock.nowMs + 1_000)
  await settleReal()

  // Assert
  expect(result.settled()).toBe(true)
  expect(result.value()).toBeUndefined()
  expect(logged).toEqual([])
  expect(fake.subscriptions).toHaveLength(1)
})

test('close of a live subscription resolves done to undefined', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const transcript = await subscribeTranscript(fake.session, ROOM, () => {})

  // Act
  await transcript.close()

  // Assert
  expect(await transcript.done).toBeUndefined()
  expect(fake.subscriptions).toHaveLength(1)
})

test('close during the 1 s wait cancels it, resolves done and does not subscribe again', async () => {
  // Arrange
  const clock = fakeTimers()
  const fake = new FakeTextTrackSession()
  const transcript = await subscribeTranscript(fake.session, ROOM, () => {})
  const result = watchDone(transcript.done)
  fake.subscriptions[0].end({ code: 'GOING_AWAY', reason: 'away' })
  await settleReal()

  // Act: close resolves without advancing the clock, and stays idempotent
  await transcript.close()
  await transcript.close()
  await settleReal()

  // Assert
  expect(result.settled()).toBe(true)
  expect(result.value()).toBeUndefined()
  clock.advanceTo(clock.nowMs + 1_000)
  await settleReal()
  expect(fake.subscriptions).toHaveLength(1)
})

test('close while a SUBSCRIBE is in flight waits for it and unsubscribes it if accepted', async () => {
  // Arrange
  const clock = fakeTimers()
  const fake = new FakeTextTrackSession()
  const transcript = await subscribeTranscript(fake.session, ROOM, () => {})
  const result = watchDone(transcript.done)
  fake.subscriptions[0].end({ code: 'GOING_AWAY', reason: 'away' })
  await settleReal()
  fake.holdNextSubscribe()
  clock.advanceTo(clock.nowMs + 1_000)
  await settleReal()
  expect(fake.heldSubscribeCount).toBe(1)

  // Act
  let closed = false
  const closing = transcript.close().then(() => {
    closed = true
  })
  await settleReal()
  expect(closed).toBe(false)
  fake.releaseSubscribe()
  await closing

  // Assert: the accepted subscription is unsubscribed before close resolves
  expect(closed).toBe(true)
  expect(fake.subscriptions).toHaveLength(2)
  expect(fake.subscriptions[1].closed).toBe(true)
  expect(result.settled()).toBe(true)
  expect(result.value()).toBeUndefined()
})

test('close while a SUBSCRIBE in flight is rejected resolves without retrying', async () => {
  // Arrange
  const clock = fakeTimers()
  const fake = new FakeTextTrackSession()
  const transcript = await subscribeTranscript(fake.session, ROOM, () => {})
  const result = watchDone(transcript.done)
  fake.subscriptions[0].end({ code: 'GOING_AWAY', reason: 'away' })
  await settleReal()
  fake.holdNextSubscribe()
  clock.advanceTo(clock.nowMs + 1_000)
  await settleReal()
  expect(fake.heldSubscribeCount).toBe(1)

  // Act
  const closing = transcript.close()
  await settleReal()
  fake.releaseSubscribe(RequestErrorCode.InternalError)
  await closing
  await settleReal()

  // Assert
  expect(fake.subscriptions).toHaveLength(1)
  expect(result.settled()).toBe(true)
  expect(result.value()).toBeUndefined()
  clock.advanceTo(clock.nowMs + 1_000)
  await settleReal()
  expect(fake.subscriptions).toHaveLength(1)
})

test('the timeline is kept across subscriptions without duplicates and live is against each subscription largest', async () => {
  // Arrange
  const clock = fakeTimers()
  const fake = new FakeTextTrackSession()
  fake.largest = { groupId: 10n, objectId: 1n }
  const heard: TranscriptRecord[][] = []
  const transcript = await subscribeTranscript(fake.session, ROOM, (records) => heard.push(records))
  const [first] = fake.subscriptions
  first.deliver(10n, record(1_000, 'alice', 'こんにちは'), 0n)
  first.deliver(10n, record(2_000, 'bob', 'どうも'), 1n)
  await settleReal()

  // Act: the transcriber wrote an object before the subscription resumed
  fake.largest = { groupId: 10n, objectId: 2n }
  first.end({ code: 'GOING_AWAY', reason: 'away' })
  await settleReal()
  clock.advanceTo(clock.nowMs + 1_000)
  await settleReal()
  const second = fake.subscriptions[1]
  second.deliver(10n, record(1_000, 'alice', 'こんにちは'), 0n)
  second.deliver(10n, record(2_000, 'bob', 'どうも'), 1n)
  second.deliver(10n, record(3_000, 'carol', 'gap'), 2n)
  second.deliver(10n, record(4_000, 'dave', 'new'), 3n)
  await settleReal()
  second.deliver(11n, record(5_000, 'eve', 'next group'), 0n)
  await settleReal()

  // Assert: repeated objects are ignored, the gap object is history and a larger group replaces the old one
  expect(heard.map((records) => records.map(({ speaker, live }) => `${speaker}:${live}`))).toEqual([
    ['alice:false'],
    ['alice:false', 'bob:false'],
    ['alice:false', 'bob:false', 'carol:false'],
    ['alice:false', 'bob:false', 'carol:false', 'dave:true'],
    ['eve:true']
  ])
  await transcript.close()
})

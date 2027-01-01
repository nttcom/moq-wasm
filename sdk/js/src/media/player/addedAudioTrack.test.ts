import { expect, test } from '@playwright/test'
import type { PublishDone } from '../../core/session'
import type { MediaCatalogTrack } from '../catalog'
import { AddedAudioTrack, type AddedAudioTrackListener } from './addedAudioTrack'
import { LivePlayout } from './livePlayout'
import { FakeMediaEnvironment, fakeAudioData } from './testing/fakeMediaEnvironment'
import { FakeSession, receivedObject } from './testing/fakeSession'
import { type FakeWorker, collectFakeWorkers } from './testing/fakeWorker'
import { collectReportedErrors } from '../internal/testing/reportedErrors'

const ENGLISH: MediaCatalogTrack = { name: 'audio_en', label: 'en' }
const ENDED: PublishDone = { code: 'TRACK_ENDED', reason: 'time limit' }
const OUTPUT_LATENCY_MS = 40
const SAMPLE_RATE = 48_000
const CHUNK_FRAMES = 960
const CHUNK_MICROS = 20_000
const LIVE_CAPTURE_MICROS = 1_000_000_000
const LATE_CAPTURE_MICROS = LIVE_CAPTURE_MICROS - 1_000_000

const reported = collectReportedErrors()
const workers = collectFakeWorkers()
let environment: FakeMediaEnvironment

test.beforeEach(() => {
  environment = FakeMediaEnvironment.install({ outputLatencySeconds: OUTPUT_LATENCY_MS / 1_000 })
})

test.afterEach(() => {
  environment.uninstall()
})

function playout(): LivePlayout {
  return new LivePlayout((frame) => frame.close())
}

function playingPlayout(): LivePlayout {
  const live = playout()
  live.playAudio(fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES), LIVE_CAPTURE_MICROS)
  return live
}

async function openOnPlayout(
  live: LivePlayout,
  listener: AddedAudioTrackListener = {}
): Promise<{ added: AddedAudioTrack; decoder: FakeWorker }> {
  const added = await AddedAudioTrack.open(new FakeSession(undefined, []).context(), live, ENGLISH, listener, () => {})
  return { added, decoder: workers.at(-1)! }
}

function decode(decoder: FakeWorker, captureTimestampMicros: number | undefined, silent = false): void {
  const audioData = fakeAudioData(SAMPLE_RATE, CHUNK_FRAMES)
  decoder.post({ type: 'audioData', audioData, captureTimestampMicros, silent })
}

test('an added audio track joins its current group, and closing it unsubscribes once', async () => {
  // Arrange
  const session = new FakeSession({ groupId: 3n, objectId: 0n }, [receivedObject(3n, 0n), receivedObject(3n, 1n)])

  // Act
  const added = await AddedAudioTrack.open(session.context(), playout(), ENGLISH, {}, () => {})
  await session.drained
  await added.close()
  await added.close()

  // Assert
  expect(session.calls).toEqual([{ method: 'subscribeCurrentGroup', track: 'audio_en', options: { priority: 32 } }])
  expect(added.receivedObjects).toBe(2)
  expect(session.updates).toEqual(['close audio_en'])
})

test("an added audio track is subscribed with the player's delivery timeout", async () => {
  // Arrange
  const session = new FakeSession(undefined, [])

  // Act
  await AddedAudioTrack.open(session.context(), playout(), ENGLISH, {}, () => {}, 2_000)

  // Assert
  expect(session.calls).toEqual([
    { method: 'subscribeCurrentGroup', track: 'audio_en', options: { priority: 32, deliveryTimeoutMs: 2_000 } }
  ])
})

test('closing an added audio track resolves when its UNSUBSCRIBE fails', async () => {
  // Arrange
  const session = new FakeSession(undefined, [])
  session.failedClose = new Error('session closing')
  const added = await AddedAudioTrack.open(session.context(), playout(), ENGLISH, {}, () => {})

  // Act / Assert
  await expect(added.close()).resolves.toBeUndefined()
})

test('the PUBLISH_DONE of an added audio track reaches the listener only while it is open', async () => {
  // Arrange
  const open = new FakeSession(undefined, [])
  const closed = new FakeSession(undefined, [])
  const ended: string[] = []
  await AddedAudioTrack.open(open.context(), playout(), ENGLISH, { onEnded: () => ended.push('open') }, () => {})
  const closedTrack = await AddedAudioTrack.open(
    closed.context(),
    playout(),
    ENGLISH,
    { onEnded: () => ended.push('closed') },
    () => {}
  )
  await closedTrack.close()

  // Act
  open.publishDone('audio_en', ENDED)
  closed.publishDone('audio_en', ENDED)
  await Promise.resolve()
  await Promise.resolve()

  // Assert
  expect(ended).toEqual(['open'])
})

test('an onEnded that throws is reported', async () => {
  // Arrange
  const session = new FakeSession(undefined, [])
  const error = new Error('onEnded bug')
  const onEnded = () => {
    throw error
  }
  await AddedAudioTrack.open(session.context(), playout(), ENGLISH, { onEnded }, () => {})

  // Act
  session.publishDone('audio_en', ENDED)
  await Promise.resolve()
  await Promise.resolve()

  // Assert
  expect(reported).toEqual([error])
})

test('the first chunk of an added audio track that arrives in time is played at its due time and reported once', async () => {
  // Arrange
  const live = playingPlayout()
  const scheduled: number[] = []
  const { added, decoder } = await openOnPlayout(live, { onFirstScheduled: (dueMs) => scheduled.push(dueMs) })
  const startsBefore = environment.sourceStarts.length

  // Act
  decode(decoder, LIVE_CAPTURE_MICROS)
  decode(decoder, LIVE_CAPTURE_MICROS + CHUNK_MICROS)

  // Assert
  expect(scheduled).toEqual([live.dueAt(LIVE_CAPTURE_MICROS)])
  expect(environment.sourceStarts.length - startsBefore).toBe(2)
  expect(added.droppedLate).toBe(0)
})

test('the capture time heard on an added audio track follows the chunk playing', async () => {
  // Arrange
  const live = playingPlayout()
  const { added, decoder } = await openOnPlayout(live)
  const silent = added.captureMicros
  decode(decoder, LIVE_CAPTURE_MICROS)

  // Act
  environment.advanceTo(live.dueAt(LIVE_CAPTURE_MICROS)! + 10)

  // Assert
  expect(silent).toBeUndefined()
  expect(added.captureMicros).toBe(LIVE_CAPTURE_MICROS + 10_000)
})

test('a chunk of an added audio track due sooner than the audio output can play it is dropped and counted late', async () => {
  // Arrange
  const live = playingPlayout()
  const { added, decoder } = await openOnPlayout(live)
  decode(decoder, LIVE_CAPTURE_MICROS)
  environment.advanceTo(live.dueAt(LIVE_CAPTURE_MICROS + CHUNK_MICROS)! - 20)
  const startsBefore = environment.sourceStarts.length

  // Act
  decode(decoder, LIVE_CAPTURE_MICROS + CHUNK_MICROS)

  // Assert
  expect(added.droppedLate).toBe(1)
  expect(environment.sourceStarts.length - startsBefore).toBe(0)
})

test('the first chunk of an added audio track due sooner than the audio output can play it is dropped and counted late', async () => {
  // Arrange
  const live = playingPlayout()
  const scheduled: number[] = []
  const { added, decoder } = await openOnPlayout(live, { onFirstScheduled: (dueMs) => scheduled.push(dueMs) })
  environment.advanceTo(live.dueAt(LIVE_CAPTURE_MICROS)! - 20)
  const startsBefore = environment.sourceStarts.length

  // Act
  decode(decoder, LIVE_CAPTURE_MICROS)

  // Assert
  expect(added.droppedLate).toBe(1)
  expect(environment.sourceStarts.length - startsBefore).toBe(0)
  expect(scheduled).toEqual([])
})

test("a late chunk of an added audio track from the relay's cache of the joined group is not counted late", async () => {
  // Arrange: objects 0 and 1 of the joined group are cached; object 2 is live
  const session = new FakeSession({ groupId: 3n, objectId: 1n }, [
    receivedObject(3n, 0n, LATE_CAPTURE_MICROS - CHUNK_MICROS),
    receivedObject(3n, 1n, LATE_CAPTURE_MICROS),
    receivedObject(3n, 2n, LATE_CAPTURE_MICROS + CHUNK_MICROS)
  ])
  const added = await AddedAudioTrack.open(session.context(), playingPlayout(), ENGLISH, {}, () => {})
  await session.drained
  const decoder = workers.at(-1)!

  // Act
  decode(decoder, LATE_CAPTURE_MICROS)
  decode(decoder, LATE_CAPTURE_MICROS + CHUNK_MICROS)

  // Assert: only the live object counts
  expect(added.droppedLate).toBe(1)
})

test('a chunk of an added audio track not newer than the last one is dropped without counting late', async () => {
  // Arrange
  const live = playingPlayout()
  const { added, decoder } = await openOnPlayout(live)
  decode(decoder, LIVE_CAPTURE_MICROS + 2 * CHUNK_MICROS)
  const startsBefore = environment.sourceStarts.length

  // Act
  decode(decoder, LIVE_CAPTURE_MICROS + 2 * CHUNK_MICROS)
  decode(decoder, LIVE_CAPTURE_MICROS + CHUNK_MICROS)
  decode(decoder, LATE_CAPTURE_MICROS)

  // Assert
  expect(environment.sourceStarts.length - startsBefore).toBe(0)
  expect(added.droppedLate).toBe(0)
})

test('an added audio track plays no chunk it cannot place on the live clock, nor counts it late', async () => {
  // Arrange
  const unstarted = await openOnPlayout(playout())
  const started = await openOnPlayout(playingPlayout())
  const startsBefore = environment.sourceStarts.length

  // Act
  decode(unstarted.decoder, LIVE_CAPTURE_MICROS)
  decode(started.decoder, undefined)

  // Assert
  expect(environment.sourceStarts.length - startsBefore).toBe(0)
  expect([unstarted.added.droppedLate, started.added.droppedLate]).toEqual([0, 0])
})

test('an added audio track starts silent and its volume moves to the one set', async () => {
  // Arrange
  const { added, decoder } = await openOnPlayout(playingPlayout())
  decode(decoder, LIVE_CAPTURE_MICROS)

  // Act
  added.setVolume(0.8, 0.25)

  // Assert
  expect(environment.gains).toContainEqual({ initial: 0, targets: [{ value: 0.8, timeConstant: 0.25 }] })
})

test('an added audio track silent when it is caught up with reports it, and starts no sound of its own', async () => {
  // Arrange
  const live = playingPlayout()
  const dueMs: number[] = []
  const { decoder } = await openOnPlayout(live, { onFirstScheduled: (due) => dueMs.push(due) })
  const startsBefore = environment.sourceStarts.length

  // Act
  decode(decoder, LIVE_CAPTURE_MICROS + CHUNK_MICROS, true)
  const startsInSilence = environment.sourceStarts.length
  decode(decoder, LIVE_CAPTURE_MICROS + 2 * CHUNK_MICROS)

  // Assert
  expect(dueMs).toEqual([live.dueAt(LIVE_CAPTURE_MICROS + CHUNK_MICROS)])
  expect(startsInSilence).toBe(startsBefore)
  expect(environment.sourceStarts).toHaveLength(startsBefore + 1)
})

test('what the audio decoder worker logs is written to the SDK log', async () => {
  // Arrange
  const { decoder } = await openOnPlayout(playout())
  const written: unknown[] = []
  const consoleError = console.error
  console.error = (line: unknown) => written.push(line)

  // Act
  try {
    decoder.post({ type: 'log', level: 'error', target: 'decoder', message: 'decode failed', fields: {} })
  } finally {
    console.error = consoleError
  }

  // Assert
  expect(written).toEqual(['[decoder] decode failed'])
})

import { expect, test } from '@playwright/test'
import type { MoqFetch, MoqFetchOptions, MoqLocation, ReceivedObject } from '../../core/session'
import { settle } from '../../testing/settle'
import { FakeSession } from './testing/fakeSession'
import { FakeTextTrackSession, textObject } from './testing/fakeTextTrackSession'
import { TextTracks } from './textTrack'

class ControlledFetchSession extends FakeSession {
  readonly fetchRanges: { track: string; start: MoqLocation; end: MoqLocation; options: MoqFetchOptions }[] = []
  fetchObjects: ReceivedObject[] | undefined
  failFetch: ((error: unknown) => void) | undefined

  override async fetch(
    _namespace: string[],
    track: string,
    start: MoqLocation,
    end: MoqLocation,
    options: MoqFetchOptions = {}
  ): Promise<MoqFetch> {
    this.fetchRanges.push({ track, start, end, options })
    if (!this.fetchObjects) {
      return new Promise<MoqFetch>((_resolve, reject) => {
        this.failFetch = reject
      })
    }
    const objects = this.fetchObjects
    return {
      async *[Symbol.asyncIterator]() {
        yield* objects
      }
    } as unknown as MoqFetch
  }
}

test('a failed UNSUBSCRIBE resolves, so the other text tracks are still unsubscribed', async () => {
  // Arrange
  const session = new FakeSession(undefined, [])
  const textTracks = new TextTracks(session.context())
  await textTracks.subscribe('catalog', () => {})
  await textTracks.subscribe('video_timeline', () => {})
  session.failedClose = new Error('connection lost')

  // Act
  await textTracks.unsubscribeAll()

  // Assert
  expect(session.updates).toEqual(['close catalog', 'close video_timeline'])
})

test('a text track is subscribed ahead of audio and video, and the catalog ahead of it', async () => {
  // Arrange
  const session = new FakeSession(undefined, [])
  const textTracks = new TextTracks(session.context())

  // Act
  await textTracks.subscribe('captions', () => {})
  await textTracks.subscribe('catalog', () => {}, { currentGroup: true, priority: 0 })

  // Assert
  expect(session.calls).toEqual([
    { method: 'subscribe', track: 'captions', options: { priority: 16 } },
    { method: 'subscribeCurrentGroup', track: 'catalog', options: { priority: 0 } }
  ])
})

test('a text track whose objects replace each other takes the delivery options it is given', async () => {
  // Arrange
  const session = new FakeSession(undefined, [])
  const textTracks = new TextTracks(session.context())

  // Act
  await textTracks.subscribe('video_timeline', () => {}, {
    delivery: { deliveryTimeoutMs: 2_000, groupOrder: 'descending' }
  })

  // Assert
  expect(session.calls).toEqual([
    {
      method: 'subscribe',
      track: 'video_timeline',
      options: { priority: 16, deliveryTimeoutMs: 2_000, groupOrder: 'descending' }
    }
  ])
})

test('a current-group text track with a missing callback fetches the largest group and delivers its objects', async () => {
  // Arrange
  const session = new ControlledFetchSession({ groupId: 7n, objectId: 2n }, [])
  session.fetchObjects = [textObject(7n, 'hello')]
  const textTracks = new TextTracks(session.context())
  const received: [bigint, string][] = []
  const missing: unknown[] = []

  // Act
  await textTracks.subscribe(
    'timeline',
    (text, groupId) => {
      received.push([groupId, text])
    },
    {
      currentGroup: true,
      onCurrentGroupMissing: (error) => missing.push(error)
    }
  )
  await settle()

  // Assert
  expect(session.calls).toEqual([{ method: 'subscribe', track: 'timeline', options: { priority: 16 } }])
  expect(session.fetchRanges).toEqual([
    {
      track: 'timeline',
      start: { groupId: 7n, objectId: 0n },
      end: { groupId: 7n, objectId: 3n },
      options: { keys: undefined }
    }
  ])
  expect(received).toEqual([[7n, 'hello']])
  expect(missing).toEqual([])
})

test('a current-group FETCH that fails after unsubscribing calls no missing callback', async () => {
  // Arrange: the FETCH stays pending until after the text track is unsubscribed
  const session = new ControlledFetchSession({ groupId: 1n, objectId: 0n }, [])
  const textTracks = new TextTracks(session.context())
  const missing: unknown[] = []
  const unsubscribe = await textTracks.subscribe('timeline', () => {}, {
    currentGroup: true,
    onCurrentGroupMissing: (error) => missing.push(error)
  })
  await settle()

  // Act
  await unsubscribe()
  session.failFetch?.(new Error('fetch refused'))
  await settle()

  // Assert
  expect(missing).toEqual([])
})

test('a live object that overtakes the FETCH of its group is delivered after it', async () => {
  // Arrange: the FETCH of object 0 is still pending when object 1 arrives live
  const session = new FakeTextTrackSession()
  session.largest = { groupId: 1n, objectId: 0n }
  let answerFetch = () => {}
  const fetch = new Promise<MoqFetch>((resolve) => {
    answerFetch = () =>
      resolve({
        async *[Symbol.asyncIterator]() {
          yield textObject(1n, 'older')
        }
      } as unknown as MoqFetch)
  })
  Object.assign(session, { fetch: () => fetch })
  const textTracks = new TextTracks({ ...new FakeSession(undefined, []).context(), session: session.session })
  const received: string[] = []
  await textTracks.subscribe('timeline', (text) => received.push(text), {
    currentGroup: true,
    onCurrentGroupMissing: () => {}
  })

  // Act
  session.open('timeline')[0].deliver(1n, 'newer', 1n)
  await settle()
  answerFetch()
  await settle()

  // Assert
  expect(received).toEqual(['older', 'newer'])
})

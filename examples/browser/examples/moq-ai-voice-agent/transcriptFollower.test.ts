import { expect, test } from '@playwright/test'
import type { MoqSubscription, ReceivedObject } from 'moq-wasm'
import { TranscriptFollower } from './transcriptFollower'

const NAMESPACE = ['anon', 'room', 'bots', 'voice-agent']
const TRACK = 'transcript'

class FakeSubscription {
  closed = false
  private readonly objects: ReceivedObject[] = []
  private wake = () => {}

  deliver(text: string): void {
    this.objects.push({ objectPayload: new TextEncoder().encode(text) } as ReceivedObject)
    this.wake()
  }

  async *[Symbol.asyncIterator](): AsyncIterator<ReceivedObject> {
    for (;;) {
      const object = this.objects.shift()
      if (object) {
        yield object
        continue
      }
      if (this.closed) {
        return
      }
      await new Promise<void>((resolve) => {
        this.wake = resolve
      })
    }
  }

  async close(): Promise<void> {
    this.closed = true
    this.wake()
  }
}

class FakeSession {
  readonly live = new Map<string, number>()
  readonly peak = new Map<string, number>()
  readonly subscriptions: FakeSubscription[] = []
  readonly isOpen = true

  async subscribe(_namespace: string[], track: string): Promise<MoqSubscription> {
    const count = (this.live.get(track) ?? 0) + 1
    this.live.set(track, count)
    this.peak.set(track, Math.max(this.peak.get(track) ?? 0, count))
    const subscription = new FakeSubscription()
    const originalClose = subscription.close.bind(subscription)
    subscription.close = async () => {
      if (!subscription.closed) {
        this.live.set(track, (this.live.get(track) ?? 1) - 1)
      }
      await originalClose()
    }
    this.subscriptions.push(subscription)
    return subscription as unknown as MoqSubscription
  }
}

function settle(): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, 10))
}

test('following the transcript again replaces the live subscription', async () => {
  // Arrange
  const session = new FakeSession()
  const received: string[] = []
  const follower = new TranscriptFollower(
    session,
    NAMESPACE,
    TRACK,
    (object) => received.push(new TextDecoder().decode(object.objectPayload)),
    (error) => {
      throw error
    }
  )
  follower.follow()
  await settle()
  expect(session.live.get(TRACK)).toBe(1)

  // Act
  follower.follow()
  await settle()

  // Assert
  expect(session.peak.get(TRACK)).toBe(1)
  expect(session.live.get(TRACK)).toBe(1)
  session.subscriptions[1].deliver('new')
  await settle()
  expect(received).toEqual(['new'])
  await follower.close()
  expect(session.live.get(TRACK)).toBe(0)
})

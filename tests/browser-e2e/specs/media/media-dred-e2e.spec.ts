import { expect, test } from '@playwright/test'
import {
  type SubscriberPageModel,
  arrangeMediaE2ESession,
  expectHeardAudioAdvance,
  expectSubscriberPlayback,
  mediaE2EConfig,
  startPublisherBroadcast,
  subscribeForPlayback
} from '../../media-e2e-arrange'

/** The audio the subscriber's player rebuilt from DRED so far, in ms. */
function recoveredAudioMs(subscriber: SubscriberPageModel): Promise<number | undefined> {
  return subscriber.stage.evaluate(
    (element) => (element as HTMLElementTagNameMap['moq-player']).player?.stats().audioRecoveredMs
  )
}

test('a subscriber rebuilds from DRED the audio a publisher lost on its way to the relay', async ({ browser }) => {
  // Arrange: the publisher sends DRED audio in datagrams through the lossy proxy
  const session = await arrangeMediaE2ESession(browser, undefined, {
    publisherMoqtUrl: mediaE2EConfig.lossyMoqtUrl
  })
  const { publisher, subscriber } = session

  try {
    await publisher.audioDatagramCheckbox.check()
    await publisher.audioDredCheckbox.check()
    await startPublisherBroadcast(publisher)

    // Act
    await subscribeForPlayback(subscriber, 'video=2, audio=1')

    // Assert: the catalog marks the audio as DRED, the sound moves on, and part of it is rebuilt from DRED
    await expect(subscriber.audioTrackSelect.locator('option:checked')).toContainText('DRED')
    await expectSubscriberPlayback(subscriber)
    await expectHeardAudioAdvance(subscriber)
    await expect.poll(() => recoveredAudioMs(subscriber), { timeout: 30_000 }).toBeGreaterThan(0)
  } finally {
    await session.context.close()
  }
})

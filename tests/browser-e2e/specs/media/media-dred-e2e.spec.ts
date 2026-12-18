import { expect, test } from '@playwright/test'
import {
  type SubscriberPageModel,
  arrangeMediaE2ESession,
  expectSubscriberPlayback,
  heardAudioCaptureMicros,
  startPublisherBroadcast,
  subscribeForPlayback
} from '../../media-e2e-arrange'

// run-media-dred-e2e.mjs: a proxy in front of the relay that loses 10% of the UDP packets sent to it.
const lossyMoqtUrl = process.env.MEDIA_E2E_LOSSY_MOQT_URL ?? 'https://127.0.0.1:4443'

/** The audio the subscriber's player rebuilt from DRED so far, in ms. */
function recoveredAudioMs(subscriber: SubscriberPageModel): Promise<number | undefined> {
  return subscriber.stage.evaluate(
    (element) => (element as HTMLElementTagNameMap['moq-player']).player?.stats().audioRecoveredMs
  )
}

test('a subscriber rebuilds from DRED the audio a publisher lost on its way to the relay', async ({ browser }) => {
  // Arrange: the publisher sends DRED audio in datagrams through the lossy proxy
  const session = await arrangeMediaE2ESession(browser, undefined, { publisherMoqtUrl: lossyMoqtUrl })
  const { publisher, subscriber } = session

  try {
    await publisher.audioDatagramCheckbox.check()
    await publisher.audioDredCheckbox.check()
    await startPublisherBroadcast(publisher)

    // Act
    await subscribeForPlayback(subscriber)

    // Assert: the catalog marks the audio as DRED, the sound moves on, and part of it is rebuilt from DRED
    await expect(subscriber.audioTrackSelect.locator('option:checked')).toContainText('DRED')
    await expectSubscriberPlayback(subscriber)
    await expect.poll(() => heardAudioCaptureMicros(subscriber)).toBeGreaterThan(0)
    const heardMicros = (await heardAudioCaptureMicros(subscriber)) ?? 0
    await expect.poll(() => heardAudioCaptureMicros(subscriber)).toBeGreaterThan(heardMicros + 1_000_000)
    await expect.poll(() => recoveredAudioMs(subscriber), { timeout: 30_000 }).toBeGreaterThan(0)
  } finally {
    await session.context.close()
  }
})

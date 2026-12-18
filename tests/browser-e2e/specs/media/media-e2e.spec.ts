import { expect, test } from '@playwright/test'
import {
  arrangeMediaE2ESession,
  expectSubscriberPlayback,
  heardAudioCaptureMicros,
  mediaE2EConfig,
  startPublisherBroadcast,
  subscribeForPlayback,
  type PublisherPageModel,
  type SubscriberPageModel
} from '../../media-e2e-arrange'

async function expectInitialConfiguration(
  publisher: PublisherPageModel,
  subscriber: SubscriberPageModel
): Promise<void> {
  // Assert
  await expect(publisher.urlInput).toHaveValue(mediaE2EConfig.moqtUrl)
  await expect(subscriber.urlInput).toHaveValue(mediaE2EConfig.moqtUrl)
  await expect(publisher.namespaceInput).toHaveValue(mediaE2EConfig.namespace)
  await expect(subscriber.namespaceInput).toHaveValue(mediaE2EConfig.namespace)
}

async function expectVideoMuteToLeaveAndRejoinTheCatalog(
  publisher: PublisherPageModel,
  subscriber: SubscriberPageModel
): Promise<void> {
  // Act
  await publisher.muteVideoButton.click()
  // Assert
  await expect(subscriber.catalogStatus).toContainText('video=0')

  // Act
  await publisher.muteVideoButton.click()
  // Assert: wait 2 s to ensure no send error overwrites the unmuted status.
  await expect(subscriber.catalogStatus).toContainText('video=2')
  await publisher.sendStatus.page().waitForTimeout(2_000)
  await expect(publisher.sendStatus).toHaveText('映像のミュートを解除しました')
}

async function expectScreenShareToJoinAndLeaveTheCatalog(
  publisher: PublisherPageModel,
  subscriber: SubscriberPageModel
): Promise<void> {
  // Act
  await publisher.shareScreenButton.click()
  // Assert
  await expect(subscriber.catalogStatus).toContainText('video=3')

  // Act
  await publisher.shareScreenButton.click()
  // Assert
  await expect(subscriber.catalogStatus).toContainText('video=2')
}

test('publisher streams video to subscriber over local MoQT server', async ({ browser }) => {
  // Arrange
  const session = await arrangeMediaE2ESession(browser)

  try {
    // Assert
    await expectInitialConfiguration(session.publisher, session.subscriber)

    // Act / Assert
    await startPublisherBroadcast(session.publisher)
    await subscribeForPlayback(session.subscriber)

    // Assert
    await expectSubscriberPlayback(session.subscriber)

    // Assert: only the subscribed rendition encodes; unsubscribed camera stays at 0 kbps.
    await expect(session.publisher.encodeStatus).toHaveText(/camera 0 kbps \/ low [1-9]\d* kbps/)

    // Act / Assert
    await expectVideoMuteToLeaveAndRejoinTheCatalog(session.publisher, session.subscriber)
    await expectScreenShareToJoinAndLeaveTheCatalog(session.publisher, session.subscriber)
  } finally {
    await session.context.close()
  }
})

test('a subscriber plays the audio a publisher sends in datagrams', async ({ browser }) => {
  // Arrange: the publisher asks for datagram audio before it publishes
  const session = await arrangeMediaE2ESession(browser)
  const { publisher, subscriber } = session

  try {
    await publisher.audioDatagramCheckbox.check()
    await startPublisherBroadcast(publisher)

    // Act
    await subscribeForPlayback(subscriber)

    // Assert: the catalog marks the audio as datagrams, and the sound the player plays moves on
    await expect(subscriber.audioTrackSelect.locator('option:checked')).toContainText('datagram')
    await expectSubscriberPlayback(subscriber)
    await expect.poll(() => heardAudioCaptureMicros(subscriber)).toBeGreaterThan(0)
    const heardMicros = (await heardAudioCaptureMicros(subscriber)) ?? 0
    await expect.poll(() => heardAudioCaptureMicros(subscriber)).toBeGreaterThan(heardMicros + 1_000_000)
    await expect(publisher.sendStatus).toContainText('Publish を開始しました')
  } finally {
    await session.context.close()
  }
})

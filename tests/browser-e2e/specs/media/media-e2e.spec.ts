import { expect, test } from '@playwright/test'
import {
  arrangeMediaE2ESession,
  mediaE2EConfig,
  type PublisherPageModel,
  type SubscriberPageModel
} from '../../media-e2e-arrange'
import { expectPlayerStatus } from '../../player-status-e2e-arrange'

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

async function startPublisherBroadcast(publisher: PublisherPageModel): Promise<void> {
  // Act
  await publisher.connectButton.click()
  // Assert: WebTransport by default, WebSocket through the TCP proxy.
  await expect(publisher.connectionStatus).toContainText('接続しました:')
  await expect.poll(() => publisher.sessionTransports).toEqual([mediaE2EConfig.expectedTransport])

  // Act
  await publisher.getUserMediaButton.click()
  // Assert
  await expect(publisher.captureStatus).toContainText('メディア準備完了')

  // Act
  await publisher.sendButton.click()
  // Assert
  await expect(publisher.sendStatus).toContainText(`Publish を開始しました: ${mediaE2EConfig.namespace}`)
}

async function subscribeForPlayback(subscriber: SubscriberPageModel): Promise<void> {
  // Act
  await subscriber.connectButton.click()
  // Assert
  await expect(subscriber.connectionStatus).toContainText('接続しました:')
  await expect.poll(() => subscriber.sessionTransports).toEqual([mediaE2EConfig.expectedTransport])

  // Act
  await subscriber.catalogSubscribeButton.click()
  // Assert
  await expect(subscriber.catalogStatus).toContainText('catalog を取得しました: video=2')

  // Act
  await subscriber.videoTrackSelect.selectOption('camera_low')
  await subscriber.trackSubscribeButton.click()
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

async function expectSubscriberPlayback(subscriber: SubscriberPageModel): Promise<void> {
  // Assert
  await expect(subscriber.receiveStatus).toHaveText(/受信した映像 Object: [1-9]/)
  await expectPlayerStatus(subscriber.playbackStatus, 'playing')
  await expect.poll(async () => subscriber.video.evaluate((video) => video.readyState)).toBeGreaterThanOrEqual(2)
  await expect.poll(async () => subscriber.video.evaluate((video) => video.currentTime)).toBeGreaterThan(0)
  await expect.poll(async () => subscriber.video.evaluate((video) => video.paused)).toBe(false)

  const playback = await subscriber.video.evaluate((video) => ({
    currentTime: video.currentTime,
    readyState: video.readyState
  }))
  expect(playback.readyState).toBeGreaterThanOrEqual(2)
  expect(playback.currentTime).toBeGreaterThan(0)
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

/** The capture timestamp of the sound the subscriber's player plays now; undefined while none plays. */
function heardAudioCaptureMicros(subscriber: SubscriberPageModel): Promise<number | undefined> {
  return subscriber.stage.evaluate(
    (element) => (element as HTMLElementTagNameMap['moq-player']).player?.stats().audioCaptureMicros
  )
}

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

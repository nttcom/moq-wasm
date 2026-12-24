import { type Browser, type BrowserContext, type Page, expect } from '@playwright/test'
import { MEDIA_PUBLISHER_PATH, MEDIA_SUBSCRIBER_PATH } from './playwright.helpers'
import { expectPlayerStatus } from './player-status-e2e-arrange'

const moqtUrl = process.env.MEDIA_E2E_MOQT_URL ?? 'https://127.0.0.1:4433'
const namespace = process.env.MEDIA_E2E_NAMESPACE ?? 'anon/e2e/moqt-media'
const videoCodec = process.env.MEDIA_E2E_VIDEO_CODEC ?? 'avc1.42001F'
const videoEncoderHardwareAcceleration = process.env.MEDIA_E2E_VIDEO_HARDWARE_ACCELERATION ?? 'prefer-software'
// `run-media-e2e.mjs --through-tcp-proxy` sets `websocket`.
const expectedTransport = process.env.MEDIA_E2E_EXPECTED_TRANSPORT ?? 'webtransport'
// `run-media-dred-e2e.mjs` sets this to its lossy UDP proxy; only the DRED spec reads it.
const lossyMoqtUrl = process.env.MEDIA_E2E_LOSSY_MOQT_URL

export const mediaE2EConfig = {
  moqtUrl,
  namespace,
  videoCodec,
  videoEncoderHardwareAcceleration,
  expectedTransport,
  get lossyMoqtUrl(): string {
    if (!lossyMoqtUrl) {
      throw new Error(
        'MEDIA_E2E_LOSSY_MOQT_URL is not set: run the DRED E2E via tests/browser-e2e/run-media-dred-e2e.mjs'
      )
    }
    return lossyMoqtUrl
  }
}

const SESSION_TRANSPORT_LOG = /^\[moq-wasm::core::session\] session established transport=(\w+) /

/** Fills as `MoqSession` logs each established session. */
function recordSessionTransports(page: Page): string[] {
  const transports: string[] = []
  page.on('console', (message) => {
    const match = SESSION_TRANSPORT_LOG.exec(message.text())
    if (match) {
      transports.push(match[1])
    }
  })
  return transports
}

type TelemetryReport = {
  page: string
  logs: { timeMs: number; level: string; target: string; message: string; fields: Record<string, unknown> }[]
}

/** Prints the pages' client telemetry logs, the wasm module's included, and answers 202 in place of the observability server, which the E2E does not run. */
async function printClientTelemetry(context: BrowserContext): Promise<void> {
  await context.route('**/api/client-telemetry', async (route) => {
    const report = JSON.parse(route.request().postData() ?? '{}') as TelemetryReport
    for (const { timeMs, level, target, message, fields } of report.logs ?? []) {
      const values = Object.entries(fields).map(([key, value]) => ` ${key}=${value}`)
      console.log(
        `[telemetry ${report.page}] ${new Date(timeMs).toISOString()} ${level} [${target}] ${message}${values.join('')}`
      )
    }
    await route.fulfill({ status: 202 })
  })
}

function buildPagePath(path: string, relayUrl: string): string {
  const params = new URLSearchParams({
    moqtUrl: relayUrl,
    trackNamespace: namespace,
    videoCodec,
    videoEncoderHardwareAcceleration
  })
  return `${path}?${params.toString()}`
}

async function openExamplePage(page: Page, path: string, relayUrl = moqtUrl): Promise<void> {
  await page.goto(buildPagePath(path, relayUrl), { waitUntil: 'domcontentloaded' })
}

function createPublisherPageModel(page: Page) {
  return {
    sessionTransports: recordSessionTransports(page),
    urlInput: page.getByTestId('publisher-url-input'),
    namespaceInput: page.getByTestId('publisher-namespace-input'),
    connectButton: page.getByTestId('publisher-connect-button'),
    connectionStatus: page.getByTestId('publisher-connection-status'),
    getUserMediaButton: page.getByTestId('publisher-get-user-media-button'),
    captureStatus: page.getByTestId('publisher-capture-status'),
    sendButton: page.getByTestId('publisher-send-button'),
    muteVideoButton: page.getByTestId('publisher-mute-video-button'),
    shareScreenButton: page.getByTestId('publisher-share-screen-button'),
    audioDatagramCheckbox: page.getByTestId('publisher-audio-datagram-checkbox'),
    audioDredCheckbox: page.getByTestId('publisher-audio-dred-checkbox'),
    closeButton: page.getByTestId('publisher-close-button'),
    sendStatus: page.getByTestId('publisher-send-status'),
    encodeStatus: page.getByTestId('publisher-encode-status')
  }
}

function createSubscriberPageModel(page: Page) {
  return {
    sessionTransports: recordSessionTransports(page),
    urlInput: page.getByTestId('subscriber-url-input'),
    namespaceInput: page.getByTestId('subscriber-namespace-input'),
    connectButton: page.getByTestId('subscriber-connect-button'),
    connectionStatus: page.getByTestId('subscriber-connection-status'),
    catalogSubscribeButton: page.getByTestId('subscriber-catalog-subscribe-button'),
    catalogStatus: page.getByTestId('subscriber-catalog-status'),
    videoTrackSelect: page.getByTestId('subscriber-video-track-select'),
    audioTrackSelect: page.getByTestId('subscriber-audio-track-select'),
    trackSubscribeButton: page.getByTestId('subscriber-track-subscribe-button'),
    receiveStatus: page.getByTestId('subscriber-receive-status'),
    playbackStatus: page.getByTestId('subscriber-playback-status'),
    stage: page.getByTestId('subscriber-stage'),
    video: page.getByTestId('live-player-video')
  }
}

export type PublisherPageModel = ReturnType<typeof createPublisherPageModel>
export type SubscriberPageModel = ReturnType<typeof createSubscriberPageModel>

/// `publisherMoqtUrl` is the relay URL the publisher page opens with, the
/// subscriber's by default.
export async function arrangeMediaE2ESession(
  browser: Browser,
  paths = { publisher: MEDIA_PUBLISHER_PATH, subscriber: MEDIA_SUBSCRIBER_PATH },
  { publisherMoqtUrl = moqtUrl } = {}
) {
  const context = await browser.newContext({
    ignoreHTTPSErrors: true,
    permissions: ['camera', 'microphone']
  })
  await printClientTelemetry(context)
  const publisherPage = await context.newPage()
  const subscriberPage = await context.newPage()

  await Promise.all([
    openExamplePage(publisherPage, paths.publisher, publisherMoqtUrl),
    openExamplePage(subscriberPage, paths.subscriber)
  ])

  return {
    context,
    publisher: createPublisherPageModel(publisherPage),
    subscriber: createSubscriberPageModel(subscriberPage)
  }
}

export async function startPublisherBroadcast(publisher: PublisherPageModel): Promise<void> {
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

/// `expectedCatalogText` is the catalog status the subscriber waits for before it
/// picks its tracks, so a spec with audio waits for the audio track too.
export async function subscribeForPlayback(
  subscriber: SubscriberPageModel,
  expectedCatalogText = 'video=2'
): Promise<void> {
  // Act
  await subscriber.connectButton.click()
  // Assert
  await expect(subscriber.connectionStatus).toContainText('接続しました:')
  await expect.poll(() => subscriber.sessionTransports).toEqual([mediaE2EConfig.expectedTransport])

  // Act
  await subscriber.catalogSubscribeButton.click()
  // Assert
  await expect(subscriber.catalogStatus).toContainText(`catalog を取得しました: ${expectedCatalogText}`)

  // Act
  await subscriber.videoTrackSelect.selectOption('camera_low')
  await subscriber.trackSubscribeButton.click()
}

export async function expectSubscriberPlayback(subscriber: SubscriberPageModel): Promise<void> {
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

/** The capture timestamp of the sound the subscriber's player plays now; undefined while none plays. */
function heardAudioCaptureMicros(subscriber: SubscriberPageModel): Promise<number | undefined> {
  return subscriber.stage.evaluate(
    (element) => (element as HTMLElementTagNameMap['moq-player']).player?.stats().audioCaptureMicros
  )
}

/** Waits until the subscriber's player plays some sound and then a second more of it. */
export async function expectHeardAudioAdvance(subscriber: SubscriberPageModel): Promise<void> {
  // Assert
  await expect.poll(() => heardAudioCaptureMicros(subscriber)).toBeGreaterThan(0)
  const heardMicros = (await heardAudioCaptureMicros(subscriber)) ?? 0
  await expect.poll(() => heardAudioCaptureMicros(subscriber)).toBeGreaterThan(heardMicros + 1_000_000)
}

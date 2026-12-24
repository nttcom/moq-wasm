import { type BrowserContext, expect, test, type Page } from '@playwright/test'
import { withholdCameraFrames } from '../../meeting-e2e-arrange'
import { LIVE_TRANSLATE_STREAMER_PATH } from '../../playwright.helpers'

type ViewerStats = {
  language: string
  forwardedAudioObjects: Record<string, number>
  frameSize: { width: number; height: number } | undefined
  droppedLateAudio: number
  playingAudioMicros: number | undefined
  syncOffsetMs: number | undefined
  translationOffsetMs: number | undefined
  viewerDelayMs: number | undefined
}

const relayUrl = process.env.MEDIA_E2E_MOQT_URL ?? 'https://127.0.0.1:4433'
const videoCodec = process.env.MEDIA_E2E_VIDEO_CODEC ?? 'vp8'
const PLAYBACK_DELAY_MS = 5_000
const BACK_TO_ORIGINAL_MAX_MS = 1_000

function viewerStats(viewer: Page): Promise<ViewerStats> {
  return viewer.evaluate(() => window.liveTranslateViewer!.stats())
}

async function startStreamer(context: BrowserContext): Promise<string> {
  const streamer = await context.newPage()
  await streamer.goto(
    `${LIVE_TRANSLATE_STREAMER_PATH}?relayUrl=${encodeURIComponent(relayUrl)}&videoCodec=${videoCodec}&videoEncoderHardwareAcceleration=prefer-software`
  )
  await streamer.getByTestId('streamer-start-button').click()
  const viewerLink = streamer.getByTestId('streamer-viewer-link')
  await expect(viewerLink).toHaveAttribute('href', /id=[a-z]+-[a-z]+/)
  return (await viewerLink.getAttribute('href'))!
}

async function watch(context: BrowserContext, viewerHref: string): Promise<Page> {
  const viewer = await context.newPage()
  await viewer.goto(viewerHref)
  await viewer.getByTestId('viewer-watch-button').click()
  await expect(viewer.getByTestId('viewer-language-option')).toHaveCount(6, { timeout: 30_000 })
  return viewer
}

function languageButton(viewer: Page, lang: string) {
  return viewer.locator(`[data-testid="viewer-language-option"][data-lang="${lang}"]`)
}

async function listenTo(viewer: Page, lang: string): Promise<void> {
  await languageButton(viewer, lang).click()
  await expect.poll(async () => (await viewerStats(viewer)).language, { timeout: 30_000 }).toBe(lang)
}

test('a viewer switches from the original audio to English, hears it with the picture and returns at once', async ({
  browser
}) => {
  // Arrange
  const context = await browser.newContext()
  const viewer = await watch(context, await startStreamer(context))
  await expect
    .poll(async () => (await viewerStats(viewer)).playingAudioMicros !== undefined, { timeout: 30_000 })
    .toBe(true)

  try {
    // Act
    await languageButton(viewer, 'en').click()

    // Assert
    await expect.poll(async () => (await viewerStats(viewer)).language, { timeout: 30_000 }).toBe('en')
    await expect
      .poll(async () => (await viewerStats(viewer)).forwardedAudioObjects['audio_en'] ?? 0, { timeout: 30_000 })
      .toBeGreaterThan(100)
    const before = (await viewerStats(viewer)).playingAudioMicros ?? 0
    await expect
      .poll(async () => ((await viewerStats(viewer)).playingAudioMicros ?? 0) - before, { timeout: 10_000 })
      .toBeGreaterThan(1_000_000)
    await expect(viewer.getByTestId('viewer-language-status')).toHaveText('聞いている言語: en')

    // Assert: the picture runs the fixed playback delay behind the streamer and the translation plays with it.
    // The first picture shows a few seconds after the sound: the video waits for a keyframe and is held
    // until just before its time, so the A/V offset is read once a frame has been shown.
    await expect
      .poll(async () => (await viewerStats(viewer)).viewerDelayMs ?? 0, { timeout: 30_000 })
      .toBeGreaterThan(PLAYBACK_DELAY_MS - 200)
    await expect
      .poll(async () => (await viewerStats(viewer)).syncOffsetMs !== undefined, { timeout: 30_000 })
      .toBe(true)
    const stats = await viewerStats(viewer)
    expect(stats.viewerDelayMs).toBeLessThan(PLAYBACK_DELAY_MS + 1_000)
    expect(Math.abs(stats.syncOffsetMs ?? Number.POSITIVE_INFINITY)).toBeLessThan(50)
    expect(Math.abs(stats.translationOffsetMs ?? Number.POSITIVE_INFINITY)).toBeLessThan(50)

    // Act
    const switchedBackAt = Date.now()
    await languageButton(viewer, 'ja').click()

    // Assert
    await expect.poll(async () => (await viewerStats(viewer)).language, { timeout: 5_000 }).toBe('ja')
    expect(Date.now() - switchedBackAt).toBeLessThan(BACK_TO_ORIGINAL_MAX_MS)

    // Act: back to English, then away and back before its retired subscription closes
    await listenTo(viewer, 'en')
    const forwarded = (await viewerStats(viewer)).forwardedAudioObjects['audio_en'] ?? 0
    await viewer.evaluate(() => {
      for (const lang of ['ja', 'en']) {
        document
          .querySelector<HTMLButtonElement>(`[data-testid="viewer-language-option"][data-lang="${lang}"]`)!
          .click()
      }
    })

    // Assert
    await expect
      .poll(async () => (await viewerStats(viewer)).forwardedAudioObjects['audio_en'] ?? 0, { timeout: 30_000 })
      .toBeGreaterThan(forwarded + 100)
  } finally {
    await context.close()
  }
})

test('a language chosen as soon as its button can be pressed stays chosen', async ({ browser }) => {
  // Arrange: the viewer joins while the catalog lists only audio
  const context = await browser.newContext()
  await context.addInitScript(withholdCameraFrames, 4_000)
  const viewer = await watch(context, await startStreamer(context))

  try {
    // Act
    await listenTo(viewer, 'en')

    // Assert
    await expect.poll(async () => (await viewerStats(viewer)).frameSize !== undefined, { timeout: 30_000 }).toBe(true)
    expect((await viewerStats(viewer)).language).toBe('en')
  } finally {
    await context.close()
  }
})

test('a viewer of the original gets Japanese captions whenever someone has it translated', async ({ browser }) => {
  // Arrange: the viewer of the original joins while nothing is translated
  const context = await browser.newContext()
  const viewerHref = await startStreamer(context)
  const original = await watch(context, viewerHref)
  const translated = await watch(context, viewerHref)
  const captions = original.getByTestId('viewer-captions')
  await expect(languageButton(translated, 'en')).toBeEnabled({ timeout: 30_000 })
  await expect(captions).toBeHidden()

  try {
    // Act / Assert: a translation starts
    await listenTo(translated, 'en')
    await expect(captions).toHaveText('source', { timeout: 20_000 })

    // Act / Assert: the last translation stops
    await languageButton(translated, 'ja').click()
    await expect(captions).toBeHidden({ timeout: 30_000 })

    // Act / Assert: a translation starts again
    await listenTo(translated, 'en')
    await expect(captions).toHaveText('source', { timeout: 20_000 })
  } finally {
    await context.close()
  }
})

test('a viewer who joins after the translation started hears the original audio', async ({ browser }) => {
  // Arrange
  const context = await browser.newContext()
  const viewerHref = await startStreamer(context)
  await listenTo(await watch(context, viewerHref), 'en')

  try {
    // Act
    const lateViewer = await watch(context, viewerHref)

    // Assert
    await expect
      .poll(async () => (await viewerStats(lateViewer)).forwardedAudioObjects['camera_audio'] ?? 0, { timeout: 30_000 })
      .toBeGreaterThan(100)
    await expect
      .poll(async () => (await viewerStats(lateViewer)).playingAudioMicros !== undefined, { timeout: 10_000 })
      .toBe(true)
    await expect
      .poll(async () => (await viewerStats(lateViewer)).viewerDelayMs ?? 0, { timeout: 30_000 })
      .toBeGreaterThan(PLAYBACK_DELAY_MS - 200)
    expect((await viewerStats(lateViewer)).viewerDelayMs).toBeLessThan(PLAYBACK_DELAY_MS + 1_000)
  } finally {
    await context.close()
  }
})

test('a broadcast of a temporary app is translated once the streamer hands its token over', async ({ browser }) => {
  // Arrange: the examples' temporary mode, which a page on this machine does not start in
  const context = await browser.newContext()
  await context.addInitScript(() => localStorage.setItem('moqt.accessMode', 'temporary'))
  // Arrange: a slow temporary-apps service, so the start button is clicked only once the page script ran
  await context.route('**/tokens', async (route) => {
    await new Promise((resolve) => setTimeout(resolve, 1_000))
    await route.continue()
  })
  const viewerHref = await startStreamer(context)

  try {
    // Act
    const viewer = await watch(context, viewerHref)
    await listenTo(viewer, 'en')

    // Assert: the viewer link carries the app's token, and the translator reached the app
    expect(viewerHref).toContain('#jwt=')
    await expect
      .poll(async () => (await viewerStats(viewer)).forwardedAudioObjects['audio_en'] ?? 0, { timeout: 30_000 })
      .toBeGreaterThan(100)
  } finally {
    await context.close()
  }
})

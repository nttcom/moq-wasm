import { type Browser, type Page, expect, test } from '@playwright/test'
import { startPausableTcpProxy } from '../../pausable-tcp-proxy'
import { arrangeMediaE2ESession, mediaE2EConfig, type PublisherPageModel } from '../../media-e2e-arrange'
import type { ViewSnapshot } from '../../../../examples/browser/test-pages/remote-broadcast/main'

const PAGE_PATH = '/moq-wasm/test-pages/remote-broadcast/index.html'
/// Long enough for a 15 fps camera to deliver several video objects.
const DELIVERY_WAIT_MS = 1_500
/// Twice the 3 s a player waits before a repeated still picture counts as stalled.
const STILL_WAIT_MS = 6_000
/// Well above what a still 1080p picture repeated once a second encodes to.
const STILL_MAX_KBPS = 100
/// The shortest a repeated still picture can stand before it stalls: three
/// 1 s repeats, less the second since the last repeat at most.
const STILL_STALL_MIN_MS = 2_000
/// Well under the relay's idle timeout, after which it withdraws the
/// namespaces of a session that went silent.
const WITHDRAW_TIMEOUT_MS = 5_000

/// A namespace beside the media E2E's, not under it. The relay sends a SUBSCRIBE to every session
/// that published a prefix of its namespace (draft-18 §9.5), and a session of an earlier test can
/// stay until the QUIC idle timeout without answering: a SUBSCRIBE sent after the publisher left
/// would wait 10 s for it instead of failing at once.
function namespaceBeside(name: string): string[] {
  return `${mediaE2EConfig.namespace}-${name}`.split('/')
}

/// Publishes under `namespace`, or the namespace the media E2E opens the publisher with.
async function startPublishing(publisher: PublisherPageModel, namespace?: string[]): Promise<void> {
  if (namespace) {
    await publisher.namespaceInput.fill(namespace.join('/'))
  }
  await publisher.connectButton.click()
  await expect(publisher.connectionStatus).toContainText('接続しました:')
  await publisher.getUserMediaButton.click()
  await expect(publisher.captureStatus).toContainText('メディア準備完了')
  await publisher.sendButton.click()
  await expect(publisher.sendStatus).toContainText('Publish を開始しました')
}

function views(page: Page): Promise<ViewSnapshot[]> {
  return page.evaluate(() => window.remoteBroadcastE2E.snapshot())
}

async function camera(page: Page): Promise<ViewSnapshot | undefined> {
  return (await views(page)).find(({ name }) => name === 'camera')
}

test('a remote broadcast shows each source the catalog lists, in a view the page may move', async ({ browser }) => {
  // Arrange: the media publisher publishes its camera
  const session = await arrangeMediaE2ESession(browser)
  const page = await session.context.newPage()
  await page.goto(PAGE_PATH)
  await startPublishing(session.publisher)

  try {
    // Act: the page plays the broadcast
    await page.evaluate(({ url, namespace }) => window.remoteBroadcastE2E.start(url, namespace), {
      url: mediaE2EConfig.moqtUrl,
      namespace: mediaE2EConfig.namespace.split('/')
    })

    // Assert
    await expect
      .poll(() => views(page), { timeout: 20_000 })
      .toEqual([expect.objectContaining({ name: 'camera', video: 'playing', audio: 'playing', hasVideoSize: true })])

    // Act / Assert: a muted video turns the view's video off and an unmuted one plays again
    await session.publisher.muteVideoButton.click()
    await expect.poll(async () => (await camera(page))?.video, { timeout: 20_000 }).toBe('off')
    await session.publisher.muteVideoButton.click()
    await expect.poll(async () => (await camera(page))?.video, { timeout: 20_000 }).toBe('playing')

    // Act: move the view to another slot in one task
    await page.evaluate(() => window.remoteBroadcastE2E.move('camera', 'second'))
    const moved = await camera(page)
    await page.waitForTimeout(DELIVERY_WAIT_MS)
    const afterMove = await camera(page)

    // Assert: the moved view keeps receiving its video
    expect(afterMove).toEqual(expect.objectContaining({ parent: 'second', video: 'playing' }))
    expect(afterMove?.videoObjects).toBeGreaterThan(moved?.videoObjects ?? 0)

    // Act
    await page.evaluate(() => window.remoteBroadcastE2E.move('camera', 'off-screen'))
    await page.waitForTimeout(DELIVERY_WAIT_MS)
    const hidden = await camera(page)
    await page.waitForTimeout(DELIVERY_WAIT_MS)
    const stillHidden = await camera(page)

    // Assert: a view off screen receives no video
    expect(stillHidden?.videoObjects).toBe(hidden?.videoObjects)

    // Act: bring the view back on screen
    await page.evaluate(() => window.remoteBroadcastE2E.move('camera', 'first'))

    // Assert: its video is subscribed again
    await expect
      .poll(async () => (await camera(page))?.videoObjects, { timeout: 20_000 })
      .toBeGreaterThan(stillHidden?.videoObjects ?? 0)
    await expect.poll(async () => (await camera(page))?.video, { timeout: 20_000 }).toBe('playing')

    // Act / Assert: a shared screen adds a view without audio, and stopping it removes the view
    await session.publisher.shareScreenButton.click()
    await expect
      .poll(async () => (await views(page)).map(({ name, audio }) => `${name}:${audio}`), {
        timeout: 20_000
      })
      .toEqual(['camera:playing', 'screen:off'])
    await session.publisher.shareScreenButton.click()
    await expect.poll(async () => (await views(page)).map(({ name }) => name), { timeout: 20_000 }).toEqual(['camera'])

    // Assert: each source was added once, and the screen's element left the page before onSourceRemove
    await expect
      .poll(() => page.evaluate(() => window.remoteBroadcastE2E.events()))
      .toEqual(['add camera', 'add screen', 'remove screen attached=false'])
  } finally {
    await session.context.close()
  }
})

test('watchBroadcasts plays the broadcasts under a prefix but its own and the filtered ones', async ({ browser }) => {
  // Arrange: the page publishes its own broadcast and a bot's next to the media publisher's, under a prefix of their own
  const session = await arrangeMediaE2ESession(browser)
  const page = await session.context.newPage()
  await page.goto(PAGE_PATH)
  const prefix = namespaceBeside('watch')
  const publisher = [...prefix, 'publisher']
  const own = [...prefix, 'own']
  const bot = [...prefix, 'bot']

  try {
    // Act
    await page.evaluate(({ url, prefix, own, bot }) => window.remoteBroadcastE2E.startWatching(url, prefix, own, bot), {
      url: mediaE2EConfig.moqtUrl,
      prefix,
      own,
      bot
    })
    await startPublishing(session.publisher, publisher)

    // Assert
    await expect
      .poll(() => page.evaluate(() => window.remoteBroadcastE2E.watched()), { timeout: 20_000 })
      .toEqual([`add ${publisher.join('/')}`])

    // Act
    await session.publisher.closeButton.click()

    // Assert: the closed publisher's namespace is withdrawn and its broadcast removed
    await expect
      .poll(() => page.evaluate(() => window.remoteBroadcastE2E.watched()), { timeout: 20_000 })
      .toEqual([`add ${publisher.join('/')}`, `remove ${publisher.join('/')}`])
  } finally {
    await session.context.close()
  }
})

test('a page that closes withdraws its broadcast at once', async ({ browser }) => {
  // Arrange: the page watches the media publisher's broadcast, under a prefix of its own
  const session = await arrangeMediaE2ESession(browser)
  const page = await session.context.newPage()
  await page.goto(PAGE_PATH)
  const prefix = namespaceBeside('close')
  const publisher = [...prefix, 'publisher']

  try {
    await page.evaluate(({ url, prefix, own, bot }) => window.remoteBroadcastE2E.startWatching(url, prefix, own, bot), {
      url: mediaE2EConfig.moqtUrl,
      prefix,
      own: [...prefix, 'own'],
      bot: [...prefix, 'bot']
    })
    await startPublishing(session.publisher, publisher)
    await expect
      .poll(() => page.evaluate(() => window.remoteBroadcastE2E.watched()), { timeout: 20_000 })
      .toEqual([`add ${publisher.join('/')}`])

    // Act
    await session.publisher.connectButton.page().close()

    // Assert: the browser closed the publisher's WebTransport with its page, so the relay withdrew its namespace
    await expect
      .poll(() => page.evaluate(() => window.remoteBroadcastE2E.watched()), { timeout: WITHDRAW_TIMEOUT_MS })
      .toEqual([`add ${publisher.join('/')}`, `remove ${publisher.join('/')}`])
  } finally {
    await session.context.close()
  }
})

test('a broadcast closed on a session that stays open is withdrawn at once', async ({ browser }) => {
  // Arrange: the page watches a prefix of its own and publishes under it on another session
  const session = await arrangeMediaE2ESession(browser)
  const page = await session.context.newPage()
  await page.goto(PAGE_PATH)
  const prefix = [...mediaE2EConfig.namespace.split('/'), 'withdraw']
  const published = [...prefix, 'published']

  try {
    await page.evaluate(({ url, prefix, own, bot }) => window.remoteBroadcastE2E.startWatching(url, prefix, own, bot), {
      url: mediaE2EConfig.moqtUrl,
      prefix,
      own: [...prefix, 'own'],
      bot: [...prefix, 'bot']
    })
    await page.evaluate(({ url, namespace }) => window.remoteBroadcastE2E.publish(url, namespace), {
      url: mediaE2EConfig.moqtUrl,
      namespace: published
    })
    await expect
      .poll(() => page.evaluate(() => window.remoteBroadcastE2E.watched()), { timeout: 20_000 })
      .toEqual([`add ${published.join('/')}`])

    // Act
    await page.evaluate(() => window.remoteBroadcastE2E.closePublished())

    // Assert
    await expect
      .poll(() => page.evaluate(() => window.remoteBroadcastE2E.watched()), { timeout: WITHDRAW_TIMEOUT_MS })
      .toEqual([`add ${published.join('/')}`, `remove ${published.join('/')}`])
  } finally {
    await session.context.close()
  }
})

test("callbacks of the page that throw are reported and leave the broadcast's and the player's playback going", async ({
  browser
}) => {
  // Arrange: the media publisher publishes its camera
  const session = await arrangeMediaE2ESession(browser)
  const page = await session.context.newPage()
  await page.goto(PAGE_PATH)
  await startPublishing(session.publisher)
  const throwing = () => page.evaluate(() => window.remoteBroadcastE2E.throwing())
  /// Counters that grow while the broadcast and the player play.
  const counts = async () => {
    const { heard, playerVideoObjects } = await throwing()
    const { audioLevels, liveFrames, playerAudioLevels } = heard
    return { audioLevels, liveFrames, playerAudioLevels, playerVideoObjects }
  }

  try {
    // Act: the page plays the broadcast through callbacks that throw
    await page.evaluate(({ url, namespace }) => window.remoteBroadcastE2E.startThrowing(url, namespace), {
      url: mediaE2EConfig.moqtUrl,
      namespace: mediaE2EConfig.namespace.split('/')
    })

    // Assert: the view plays, and the listener after the throwing one and the throwing player callbacks have run
    await expect.poll(async () => (await camera(page))?.video, { timeout: 20_000 }).toBe('playing')
    await expect.poll(async () => Math.min(...Object.values(await counts())), { timeout: 20_000 }).toBeGreaterThan(0)
    const before = await counts()

    // Assert: after the callbacks threw, the broadcast and the player go on reading audio and showing frames
    await expect
      .poll(
        async () => {
          const now = await counts()
          return (Object.keys(now) as (keyof typeof now)[]).filter((key) => now[key] <= before[key])
        },
        { timeout: 20_000 }
      )
      .toEqual([])
    expect((await throwing()).heard.events).toEqual(['add camera'])

    // Act / Assert: a shared screen is added and removed past the throwing listener
    await session.publisher.shareScreenButton.click()
    await expect
      .poll(async () => (await throwing()).heard.events, { timeout: 20_000 })
      .toEqual(['add camera', 'add screen'])
    await session.publisher.shareScreenButton.click()
    await expect
      .poll(async () => (await throwing()).heard.events, { timeout: 20_000 })
      .toEqual(['add camera', 'add screen', 'remove screen'])

    // Assert: every callback that threw was reported
    expect(Object.keys((await throwing()).reported).sort()).toEqual([
      'LivePlayer.onAudioLevel',
      'LivePlayer.onLiveFrame',
      'LivePlayer.onLog',
      'LivePlayer.onStateChange',
      'RemoteBroadcastOptions.onLog',
      'onAudioLevel',
      'onChange',
      'onPlayerChange',
      'onSourceAdd',
      'onSourceRemove'
    ])
  } finally {
    await session.context.close()
  }
})

/// Publishes a 1080p still picture captured by `capture` through a pausable
/// proxy on one page and plays it on another.
async function arrangeStill(browser: Browser, capture: 'canvas' | 'generator') {
  const session = await arrangeMediaE2ESession(browser)
  const publisherPage = await session.context.newPage()
  const page = await session.context.newPage()
  await Promise.all([publisherPage.goto(PAGE_PATH), page.goto(PAGE_PATH)])
  const namespace = [...mediaE2EConfig.namespace.split('/'), `still-${capture}`]
  const proxy = await startPausableTcpProxy(Number(new URL(mediaE2EConfig.moqtUrl).port))
  await publisherPage.evaluate(
    ({ url, namespace, capture }) => window.remoteBroadcastE2E.publishStill(url, namespace, capture),
    { url: `https://127.0.0.1:${proxy.port}`, namespace, capture }
  )
  await page.evaluate(({ url, namespace }) => window.remoteBroadcastE2E.playStill(url, namespace), {
    url: mediaE2EConfig.moqtUrl,
    namespace
  })
  if (capture === 'generator') {
    await publisherPage.evaluate(() => window.remoteBroadcastE2E.writeGenerated())
  }
  return {
    proxy,
    playback: () => page.evaluate(() => window.remoteBroadcastE2E.stillPlayback()),
    published: () => publisherPage.evaluate(() => window.remoteBroadcastE2E.stillPublished()),
    close: async () => {
      await session.context.close()
      proxy.close()
    }
  }
}

test('a still canvas plays without stalling, and objects held up on the path stall it after three repeats', async ({
  browser
}) => {
  // Arrange
  const still = await arrangeStill(browser, 'canvas')

  try {
    // Act
    await expect.poll(async () => (await still.playback()).videoObjects, { timeout: 20_000 }).toBeGreaterThan(0)
    const playing = await still.playback()
    await new Promise((resolve) => setTimeout(resolve, STILL_WAIT_MS))
    const after = await still.playback()

    // Assert: the publisher repeats the picture about once a second, cheaply, so the player never stalls
    expect(after).toEqual(expect.objectContaining({ stalls: playing.stalls, stalled: false }))
    expect(after.videoObjects).toBeGreaterThan(playing.videoObjects)
    const { encodedKbps, encodedFramesPerSecond } = await still.published()
    expect(encodedKbps).toBeLessThan(STILL_MAX_KBPS)
    expect(encodedFramesPerSecond).toBeLessThanOrEqual(2)

    // Act
    const pausedAt = Date.now()
    still.proxy.pause()

    // Assert
    await expect.poll(async () => (await still.playback()).stalled, { timeout: 8_000 }).toBe(true)
    expect(Date.now() - pausedAt).toBeGreaterThanOrEqual(STILL_STALL_MIN_MS)

    // Act / Assert: the player recovers once the publisher sends again
    still.proxy.resume()
    await expect.poll(async () => (await still.playback()).stalled, { timeout: 10_000 }).toBe(false)
  } finally {
    await still.close()
  }
})

test('a picture that stops coming from a source other than a screen or a canvas is not repeated and stalls', async ({
  browser
}) => {
  // Arrange
  const still = await arrangeStill(browser, 'generator')

  try {
    // Act
    await expect.poll(async () => (await still.playback()).stalled, { timeout: 20_000 }).toBe(true)
    const stalled = await still.playback()
    await new Promise((resolve) => setTimeout(resolve, STILL_WAIT_MS / 2))

    // Assert
    expect(stalled.videoObjects).toBeGreaterThan(0)
    expect(await still.playback()).toEqual(stalled)
    expect((await still.published()).encodedFramesPerSecond).toBe(0)
  } finally {
    await still.close()
  }
})

test('a phone call that hangs up ends its control track after the hangup', async ({ page }) => {
  // Arrange: the page joins a call no gateway answers and follows its control track on another session
  await page.goto(PAGE_PATH)
  const room = namespaceBeside('phone')
  await page.evaluate(({ url, call, local }) => window.remoteBroadcastE2E.joinCall(url, call, local), {
    url: mediaE2EConfig.moqtUrl,
    call: [...room, 'phone', 'call-1'],
    local: [...room, 'alice', 'call', 'call-1']
  })

  // Act
  await page.evaluate(() => window.remoteBroadcastE2E.hangUp())

  // Assert
  await expect
    .poll(() => page.evaluate(() => window.remoteBroadcastE2E.control()), { timeout: 10_000 })
    .toEqual(['{"event":"hangup"}', 'done TRACK_ENDED'])
})

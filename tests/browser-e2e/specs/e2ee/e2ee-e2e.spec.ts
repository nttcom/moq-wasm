import { expect, test } from '@playwright/test'
import { mediaE2EConfig } from '../../media-e2e-arrange'

const PAGE_PATH = '/moq-wasm/test-pages/e2ee/index.html'
const namespace = mediaE2EConfig.namespace.split('/')

test('an encrypted broadcast decrypts for keyed pages, rotates keys, and stays opaque without keys', async ({
  browser
}) => {
  const context = await browser.newContext({
    ignoreHTTPSErrors: true,
    permissions: ['camera', 'microphone']
  })
  const publisher = await context.newPage()
  const subscriber = await context.newPage()
  const keyless = await context.newPage()
  const wrongKey = await context.newPage()
  await Promise.all([
    publisher.goto(PAGE_PATH, { waitUntil: 'domcontentloaded' }),
    subscriber.goto(PAGE_PATH, { waitUntil: 'domcontentloaded' }),
    keyless.goto(PAGE_PATH, { waitUntil: 'domcontentloaded' }),
    wrongKey.goto(PAGE_PATH, { waitUntil: 'domcontentloaded' })
  ])

  try {
    // Arrange: publish encrypted video, audio, and chat
    await publisher.evaluate(({ url, ns }) => window.e2eeE2E.publish(url, ns), {
      url: mediaE2EConfig.moqtUrl,
      ns: namespace
    })
    const validation = await publisher.evaluate(() => window.e2eeE2E.validateKeyRing())
    expect(validation[0]).toContain('short:')
    expect(validation[1]).toContain('unknown:')
    expect(validation[2]).toContain('active:')
    expect(validation[3]).toBe('unsubscribed:0')
    await publisher.evaluate(() => window.e2eeE2E.sendChat('before rotation'))

    // Act: the keyed subscriber decrypts the catalog, media, audio level, and chat
    await subscriber.evaluate(({ url, ns }) => window.e2eeE2E.startSubscriber(url, ns), {
      url: mediaE2EConfig.moqtUrl,
      ns: namespace
    })
    await subscriber.evaluate((ns) => window.e2eeE2E.subscribeChat(ns), namespace)
    await subscriber.evaluate((ns) => window.e2eeE2E.subscribeRaw(ns), namespace)
    await publisher.evaluate(() => window.e2eeE2E.sendRaw('before rotation'))
    const snapshot = () => subscriber.evaluate(() => window.e2eeE2E.subscriberSnapshot())

    // Assert: media plays from decrypted LOC headers, including audio level
    await expect.poll(async () => (await snapshot()).sources, { timeout: 30_000 }).toEqual(['camera'])
    await expect
      .poll(
        async () => {
          const current = await snapshot()
          return [current.video, current.audio]
        },
        { timeout: 30_000 }
      )
      .toEqual(['playing', 'playing'])
    await expect.poll(async () => (await snapshot()).audioLevels, { timeout: 30_000 }).toBeGreaterThan(0)
    await expect.poll(async () => (await snapshot()).playingAudioLevel, { timeout: 30_000 }).toBeDefined()
    await expect.poll(async () => (await snapshot()).chatTexts, { timeout: 30_000 }).toContain('before rotation')
    await expect.poll(async () => (await snapshot()).rawPayloads, { timeout: 30_000 }).toEqual(['before rotation'])
    const before = await snapshot()
    expect(before.videoSize).toBeDefined()
    expect(before.videoObjects).toBeGreaterThan(0)
    expect(before.audioObjects).toBeGreaterThan(0)
    expect(before.chatErrors).toEqual([])
    expect(before.rawErrors).toEqual([])

    // Act: a page with the wrong key and a page without keys see only ciphertext
    await wrongKey.evaluate(({ url, ns }) => window.e2eeE2E.startWrongKey(url, ns), {
      url: mediaE2EConfig.moqtUrl,
      ns: namespace
    })
    await keyless.evaluate(({ url, ns }) => window.e2eeE2E.startKeyless(url, ns), {
      url: mediaE2EConfig.moqtUrl,
      ns: namespace
    })
    const wrongKeySnapshot = () => wrongKey.evaluate(() => window.e2eeE2E.wrongKeySnapshot())
    const keylessSnapshot = () => keyless.evaluate(() => window.e2eeE2E.keylessSnapshot())
    const wire = await keyless.evaluate((ns) => window.e2eeE2E.probeWire(ns), namespace)
    await keyless.waitForTimeout(1_000)
    const opaque = await wrongKeySnapshot()

    // Assert: nothing decoded, each viewer is told why, and wire objects are not catalog JSON, chat records, or LOC levels
    expect(opaque.sources).toEqual([])
    expect(opaque.catalogs).toBe(0)
    expect(opaque.audioLevels).toBe(0)
    await expect
      .poll(async () => (await wrongKeySnapshot()).decryptionErrors, { timeout: 30_000 })
      .toEqual(['wrong-key'])
    await expect
      .poll(async () => (await keylessSnapshot()).decryptionErrors, { timeout: 30_000 })
      .toEqual(['missing-key'])
    expect(wire.catalogCount).toBe(1)
    expect(wire.catalogParsed).toBe(false)
    expect(wire.catalogHasTracks).toBe(false)
    expect(wire.chatCount).toBeGreaterThanOrEqual(1)
    expect(wire.chatRecords).toEqual([])
    expect(wire.chatPlain.join('\n')).not.toContain('before rotation')
    expect(wire.audioCount).toBe(1)
    expect(wire.audioProtectedHeaders).toBe(false)
    expect(wire.rawCount).toBe(1)
    expect(wire.rawPlain.join('\n')).not.toContain('before rotation')

    // Act: both sides add key 2, then the publisher switches its send key
    await publisher.evaluate(() => window.e2eeE2E.prepareKey2())
    await subscriber.evaluate(() => window.e2eeE2E.prepareSubscriberKey2())
    await publisher.evaluate(() => window.e2eeE2E.useKey2())
    await publisher.evaluate(() => window.e2eeE2E.sendChat('after rotation'))
    await publisher.evaluate(() => window.e2eeE2E.sendRaw('after rotation'))

    // Assert: media, audio level, chat, and the raw track keep decrypting under key 2
    await expect.poll(async () => (await snapshot()).chatTexts, { timeout: 30_000 }).toContain('after rotation')
    await expect
      .poll(async () => (await snapshot()).rawPayloads, { timeout: 30_000 })
      .toEqual(['before rotation', 'after rotation'])
    await expect
      .poll(async () => (await snapshot()).videoObjects, { timeout: 30_000 })
      .toBeGreaterThan(before.videoObjects)
    await expect
      .poll(async () => (await snapshot()).audioObjects, { timeout: 30_000 })
      .toBeGreaterThan(before.audioObjects)
    await expect
      .poll(async () => (await snapshot()).audioLevels, { timeout: 30_000 })
      .toBeGreaterThan(before.audioLevels)
    const after = await snapshot()
    expect(after.video).toBe('playing')
    expect(after.audio).toBe('playing')
    expect(after.chatErrors).toEqual([])
    expect(after.rawErrors).toEqual([])
    const wireAfter = await keyless.evaluate((ns) => window.e2eeE2E.probeWire(ns), namespace)
    expect(wireAfter.rawCount).toBe(1)
    expect(wireAfter.rawPlain.join('\n')).not.toContain('after rotation')
  } finally {
    await context.close()
  }
})

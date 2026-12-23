import { expect, test } from '@playwright/test'
import { mediaE2EConfig } from '../../media-e2e-arrange'

const PAGE_PATH = '/moq-wasm/test-pages/skip-silence/index.html'
const TURNS = 5
const SPOKEN_MS = 700
const PERIOD_MS = 2_700
/// What the microphone still sends of a silence: 200 ms, and the encoder's delay.
const SILENCE_SETTLED_MS = 500
/// A listener's poll, its window, and one frame the speech may start earlier in.
const HEARD_TOLERANCE_MS = 60
/// A player speeds up by this much to shed the margin it opens with.
const CATCH_UP_RATE = 1.1
/// Two players' buffers settle this far apart, 10 s after they opened.
const LATER_TOLERANCE_MS = 120
/// Until then a player keeps the margin it opened with, which grows with the
/// delays a busy machine gives its first audio.
const OPENING_LATER_TOLERANCE_MS = 250

test('a microphone that skips its silence sends little of it and every word is heard in full and on time', async ({
  browser
}) => {
  // Arrange: one microphone, sent whole, and skipping its silence in streams and in datagrams
  const variants = {
    whole: { options: {} },
    stream: { options: { skipSilence: true } },
    datagram: { options: { skipSilence: true, audioDelivery: 'datagram' as const } }
  }
  const names = Object.keys(variants) as (keyof typeof variants)[]
  const namespaceOf = (name: string) => [...mediaE2EConfig.namespace.split('/'), 'skip-silence', name]
  const context = await browser.newContext({ ignoreHTTPSErrors: true })
  const [publisher, ...listeners] = await Promise.all([undefined, ...names].map(() => context.newPage()))
  await Promise.all([publisher, ...listeners].map((page) => page.goto(PAGE_PATH, { waitUntil: 'domcontentloaded' })))
  await publisher.evaluate(([url, published, turns]) => window.skipSilenceE2E.publish(url, published, turns), [
    mediaE2EConfig.moqtUrl,
    names.map((name) => ({ namespace: namespaceOf(name), options: variants[name].options })),
    { turns: TURNS, spokenMs: SPOKEN_MS, periodMs: PERIOD_MS }
  ] as const)

  // Act
  await Promise.all(
    listeners.map((page, index) =>
      page.evaluate(([url, namespace]) => window.skipSilenceE2E.listen(url, namespace), [
        mediaE2EConfig.moqtUrl,
        namespaceOf(names[index])
      ] as const)
    )
  )
  const snapshots = () => Promise.all(listeners.map((page) => page.evaluate(() => window.skipSilenceE2E.snapshot())))
  await expect
    .poll(
      async () => (await snapshots()).every(({ heard }) => heard.length >= TURNS && heard.at(-1)!.endMs < Infinity),
      {
        timeout: 40_000
      }
    )
    .toBe(true)
  const [whole, ...skipping] = await snapshots()

  // Assert
  const silences = whole.heard.slice(0, -1).map(({ endMs }, index) => ({
    startMs: endMs + SILENCE_SETTLED_MS,
    endMs: whole.heard[index + 1].startMs - SILENCE_SETTLED_MS
  }))
  const bytesInSilence = ({ received }: typeof whole) =>
    received
      .filter(({ atMs }) => silences.some(({ startMs, endMs }) => atMs >= startMs && atMs < endMs))
      .reduce((sum, { bytes }) => sum + bytes, 0)
  for (const snapshot of skipping) {
    expect(bytesInSilence(snapshot)).toBeLessThan(bytesInSilence(whole) * 0.02)
    expect(snapshot.heard).toHaveLength(TURNS)
    // A silence taken for lost audio is a break each time.
    expect(snapshot.audioBreaks).toBeLessThan(silences.length)
    snapshot.heard.forEach(({ startMs, endMs }, turn) => {
      expect(endMs - startMs).toBeGreaterThan(SPOKEN_MS / CATCH_UP_RATE - HEARD_TOLERANCE_MS)
      expect(endMs - startMs).toBeLessThan(SPOKEN_MS + HEARD_TOLERANCE_MS)
      expect(startMs - whole.heard[turn].startMs).toBeLessThan(
        turn === TURNS - 1 ? LATER_TOLERANCE_MS : OPENING_LATER_TOLERANCE_MS
      )
    })
  }
  await context.close()
})

import { type Page, expect, test } from '@playwright/test'
import { resolve } from 'node:path'
import { mediaE2EConfig } from '../../media-e2e-arrange'
import type { draft23Filters } from './draft23-filters-page'

/// A test page that does nothing by itself, to run the page module in.
const PAGE_PATH = '/moq-wasm/test-pages/remote-broadcast/index.html'
const MODULE_PATH = `/moq-wasm/@fs${resolve(import.meta.dirname, 'draft23-filters-page.ts')}`
const namespace = `${mediaE2EConfig.namespace}-draft23`.split('/')

type Harness = Window & { draft23Filters: typeof draft23Filters }

async function openHarness(page: Page): Promise<void> {
  page.on('console', (message) => console.log(`[page ${message.type()}] ${message.text()}`))
  await page.goto(PAGE_PATH)
  await page.evaluate(async (path) => {
    const module = await import(/* @vite-ignore */ path)
    ;(window as unknown as Harness).draft23Filters = module.draft23Filters
  }, MODULE_PATH)
}

function take(page: Page) {
  return page.evaluate(() => (window as unknown as Harness).draft23Filters.take())
}

test('keyframes only over draft-23 receives and decodes keyframes alone, and every frame once off', async ({
  page
}) => {
  // Arrange: a camera with a keyframe every second
  await openHarness(page)
  await page.evaluate(({ url, namespace }) => (window as unknown as Harness).draft23Filters.publish(url, namespace), {
    url: mediaE2EConfig.moqtUrl,
    namespace
  })

  // Act
  await page.evaluate(({ url, namespace }) => (window as unknown as Harness).draft23Filters.play(url, namespace), {
    url: mediaE2EConfig.moqtUrl,
    namespace
  })
  const filtered = { received: [] as number[], shown: [] as number[] }
  await expect
    .poll(
      async () => {
        const taken = await take(page)
        filtered.received.push(...taken.received)
        filtered.shown.push(...taken.shown)
        return Math.min(filtered.received.length, filtered.shown.length)
      },
      { timeout: 30_000 }
    )
    .toBeGreaterThanOrEqual(3)

  // Assert: only the first object of each group arrives and is shown
  expect(filtered.received.filter((objectId) => objectId !== 0)).toEqual([])
  expect(filtered.shown.filter((objectId) => objectId !== 0)).toEqual([])

  // Act
  await page.evaluate(() => (window as unknown as Harness).draft23Filters.setKeyframesOnly(false))
  await take(page)

  // Assert: delta frames arrive and are shown again
  const full = { received: false, shown: false }
  await expect
    .poll(
      async () => {
        const taken = await take(page)
        full.received ||= taken.received.some((objectId) => objectId > 0)
        full.shown ||= taken.shown.some((objectId) => objectId > 0)
        return full
      },
      { timeout: 30_000 }
    )
    .toEqual({ received: true, shown: true })
})

test('a range filter wasm refuses rejects the SUBSCRIBE with a RangeError', async ({ page }) => {
  // Arrange
  await openHarness(page)

  // Act: each passes the number checks in TypeScript and is refused by the conversion in wasm
  const errors = await page.evaluate(
    ({ url, namespace }) =>
      (window as unknown as Harness).draft23Filters.refusals(url, namespace, [
        [{ on: { objectProperty: 11 }, ranges: [[0, 0]] }],
        [{ on: 'objectId', ranges: [] }],
        [
          {
            on: 'objectId',
            ranges: [
              [5, 9],
              [0, 1]
            ]
          }
        ],
        [{ on: 'priority', ranges: [[256]] }],
        [
          { on: 'objectId', ranges: [[0, 0]] },
          { on: 'objectId', ranges: [[1, 1]] }
        ]
      ]),
    { url: mediaE2EConfig.moqtUrl, namespace }
  )

  // Assert
  expect(errors).toEqual(Array(5).fill(expect.stringMatching(/^RangeError: invalid range filters: /)))
})

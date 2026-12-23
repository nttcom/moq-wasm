import { execFileSync } from 'node:child_process'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'

import { expect, test, type Locator } from '@playwright/test'
import { MESSAGE_INDEX_PATH } from '../../playwright.helpers'
import { arrangeMessageE2ESession, messageE2EConfig, type MessagePageModel } from '../../message-e2e-arrange'

const TRACK_NAME = 'e2e_track'
const PAYLOAD = 'e2e-hello'
const REPO_ROOT = resolve(import.meta.dirname, '..', '..', '..', '..')
const REFRESH_APP_ID = process.env.MESSAGE_E2E_REFRESH_APP_ID!
// Each token outlives the one before it, and the keeper asks for them in turn.
const TOKEN_TTLS_SECONDS = [8, 16, 24, 40, 60, 90, 120, 180]

function mintToken(ttlSeconds: number): string {
  const apps = JSON.parse(readFileSync(resolve(REPO_ROOT, 'services/vts/apps.example.json'), 'utf8')) as {
    appId: string
    secret: string
  }[]
  const secret = apps.find((app) => app.appId === REFRESH_APP_ID)!.secret
  return execFileSync(
    resolve(REPO_ROOT, 'target/debug/auth-token'),
    ['--app-id', REFRESH_APP_ID, '--publish', '', '--subscribe', '', '--ttl', `${ttlSeconds}s`],
    { encoding: 'utf8', env: { ...process.env, AUTH_TOKEN_SECRET: secret } }
  ).trim()
}

function expiryOf(token: string): number {
  const payload = token.split('.')[1]
  return (JSON.parse(Buffer.from(payload, 'base64url').toString()) as { exp: number }).exp
}

async function send(client: MessagePageModel, button: Locator, label: string): Promise<void> {
  await button.click()
  await expect(client.sendStatus).toHaveText(`${label} を送信しました`)
}

async function arrangeTrackFields(client: MessagePageModel): Promise<void> {
  const namespace = messageE2EConfig.namespace
  for (const input of [
    client.announceNamespaceInput,
    client.watchPrefixInput,
    client.publishNamespaceInput,
    client.subscribeNamespaceInput,
    client.fetchNamespaceInput,
    client.trackStatusNamespaceInput
  ]) {
    await input.fill(namespace)
  }
  for (const input of [
    client.publishTrackInput,
    client.subscribeTrackInput,
    client.fetchTrackNameInput,
    client.trackStatusTrackInput
  ]) {
    await input.fill(TRACK_NAME)
  }
  await client.writePayloadInput.fill(PAYLOAD)
}

test.describe('MoqSession requests through the relay', () => {
  test('every request round-trips through the relay without dropping the session', async ({ browser }) => {
    const { context, client } = await arrangeMessageE2ESession(browser)

    try {
      // Assert
      await expect(client.urlInput).toHaveValue(messageE2EConfig.moqtUrl)

      // Act
      await client.connectButton.click()
      // Assert
      await expect(client.sendStatus).toHaveText('接続しました')
      await arrangeTrackFields(client)

      await send(client, client.announceButton, 'PUBLISH_NAMESPACE')
      await send(client, client.watchButton, 'SUBSCRIBE_NAMESPACE')
      // Act
      await client.publishTrackButton.click()
      // Assert
      await expect(client.sendStatus).toHaveText(`publishTrack しました: ${messageE2EConfig.namespace}/${TRACK_NAME}`)

      // The relay forwards SUBSCRIBE back to this session as publisher, and TrackWriter answers.
      await send(client, client.subscribeButton, 'SUBSCRIBE')
      await send(client, client.writeGroupButton, 'OBJECT')
      // Assert
      await expect(client.received).toContainText(new RegExp(`\\[subscribe\\] \\d+/0: ${PAYLOAD}`))

      await send(client, client.trackStatusButton, 'TRACK_STATUS')
      // Assert
      await expect(client.received).toContainText(/\[track status\] largest \d+\/\d+/)

      // Arrange: writeGroup aligns the FETCH range with that group.
      await send(client, client.fetchButton, 'FETCH')
      // Assert
      await expect(client.received).toContainText(new RegExp(`\\[fetch\\] \\d+/0: ${PAYLOAD}`))

      // Act
      await client.subscribeForwardCheckbox.uncheck()
      await send(client, client.setForwardButton, 'SUBSCRIBE_UPDATE')
      await send(client, client.unsubscribeButton, 'UNSUBSCRIBE')
      await send(client, client.withdrawButton, 'PUBLISH_NAMESPACE_DONE')
      await send(client, client.unwatchButton, 'UNSUBSCRIBE_NAMESPACE')
      // Send SUBSCRIBE_NAMESPACE once more; receiving a reply confirms the session is still alive.
      await send(client, client.watchButton, 'SUBSCRIBE_NAMESPACE')

      // Assert
      await expect(client.logPanel).not.toContainText('connection closed')
    } finally {
      await context.close()
    }
  })

  test('a failed connect closes its WebTransport', async ({ browser }) => {
    // Arrange: record every WebTransport and when its ready and closed promises settle.
    const context = await browser.newContext()
    await context.addInitScript(() => {
      const NativeWebTransport = window.WebTransport
      type TransportRecord = { ready: Promise<boolean>; closed: Promise<void> }
      const transports: TransportRecord[] = []
      ;(window as unknown as { __webTransports: TransportRecord[] }).__webTransports = transports
      ;(window as unknown as { WebTransport: typeof WebTransport }).WebTransport = class extends NativeWebTransport {
        constructor(...args: ConstructorParameters<typeof WebTransport>) {
          super(...args)
          const ready = this.ready.then(
            () => true,
            () => false
          )
          const closed = this.closed.then(
            () => undefined,
            () => undefined
          )
          transports.push({ ready, closed })
        }
      } as unknown as typeof WebTransport
    })
    const page = await context.newPage()
    const moduleUrl = `/moq-wasm/@fs${resolve(REPO_ROOT, 'sdk/js/src/core/index.ts')}`

    try {
      await page.goto(`${MESSAGE_INDEX_PATH}`, { waitUntil: 'domcontentloaded' })

      // Act: the token provider rejects after the transport has opened
      const result = await page.evaluate(
        async ({ relay, moduleUrl }) => {
          const { MoqSession } = await import(/* @vite-ignore */ moduleUrl)
          let error: string | null = null
          try {
            await MoqSession.connect(relay, {
              token: async () => {
                throw new Error('no token')
              }
            })
          } catch (connectError) {
            error = String(connectError)
          }
          const transports = (
            window as unknown as { __webTransports: { ready: Promise<boolean>; closed: Promise<void> }[] }
          ).__webTransports
          const ready = await Promise.all(transports.map((transport) => transport.ready))
          const allClosed = await Promise.race([
            Promise.all(transports.map((transport) => transport.closed)).then(() => true),
            new Promise<boolean>((resolve) => setTimeout(() => resolve(false), 3_000))
          ])
          return { error, ready, allClosed }
        },
        { relay: messageE2EConfig.moqtUrl, moduleUrl }
      )

      // Assert: the connect rejected after a transport opened, and every transport closed well
      // before the relay's own 10 s CLIENT_SETUP timeout could close it
      expect(result.error).toContain('no token')
      expect(result.ready.length).toBeGreaterThan(0)
      expect(result.ready).toContain(true)
      expect(result.allClosed).toBe(true)
    } finally {
      await context.close()
    }
  })

  test('a short-lived function token is refreshed across its expiry on the same connection', async ({ browser }) => {
    // Arrange: the message page's temporary access renews its token through the temporary-apps
    // service, which the route stands in for with short-lived tokens.
    const context = await browser.newContext()
    const tokens = TOKEN_TTLS_SECONDS.map((ttlSeconds) => {
      const token = mintToken(ttlSeconds)
      return { token, expiresAt: expiryOf(token) }
    })
    const servedExpiries: number[] = []
    await context.route('http://127.0.0.1:8083/**', async (route) => {
      const next = tokens.shift()
      if (!next) {
        await route.fulfill({ status: 500, json: { error: 'no token left' } })
        return
      }
      servedExpiries.push(next.expiresAt)
      await route.fulfill({ json: { token: next.token, appId: REFRESH_APP_ID, expiresAt: next.expiresAt } })
    })
    await context.addInitScript(() => {
      localStorage.setItem('moqt.accessMode', 'temporary')
      const NativeWebTransport = window.WebTransport
      let connections = 0
      Object.defineProperty(window, '__webTransportConnections', { get: () => connections })
      ;(window as unknown as { WebTransport: typeof WebTransport }).WebTransport = class extends NativeWebTransport {
        constructor(...args: ConstructorParameters<typeof WebTransport>) {
          super(...args)
          connections += 1
        }
      } as unknown as typeof WebTransport
    })
    const page = await context.newPage()
    const closedLogs: string[] = []
    page.on('console', (message) => {
      if (message.text().includes('connection closed')) {
        closedLogs.push(message.text())
      }
    })

    try {
      const params = new URLSearchParams({
        moqtUrl: messageE2EConfig.moqtUrl,
        temporaryAppsUrl: 'http://127.0.0.1:8083'
      })
      await page.goto(`${MESSAGE_INDEX_PATH}?${params.toString()}`, { waitUntil: 'domcontentloaded' })
      const sendStatus = page.locator('#send-status')

      // Act: connect, then wait past the expiry of the token the session connected with
      await page.locator('#connectBtn').click()
      await expect(sendStatus).toHaveText('接続しました')
      const connectedExpiresAt = servedExpiries.at(-1)!
      await page.waitForFunction((expiresAt) => Date.now() / 1000 > expiresAt + 1, connectedExpiresAt, {
        timeout: 120_000,
        polling: 1_000
      })
      await page.locator('#watch-prefix').fill(`${REFRESH_APP_ID}/e2e`)
      await page.locator('#watchBtn').click()

      // Assert: the relay session stayed on its one transport connection with a newer token
      await expect(sendStatus).toHaveText('SUBSCRIBE_NAMESPACE を送信しました')
      const connections = await page.evaluate(
        () => (window as unknown as { __webTransportConnections: number }).__webTransportConnections
      )
      expect(connections).toBe(1)
      expect(servedExpiries.length).toBeGreaterThanOrEqual(3)
      expect(Math.max(...servedExpiries)).toBeGreaterThan(connectedExpiresAt)
      expect(closedLogs).toEqual([])
    } finally {
      await context.close()
    }
  })
})

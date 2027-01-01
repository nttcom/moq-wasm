import { createHmac } from 'node:crypto'
import { expect, type BrowserContext, type Locator, type Page } from '@playwright/test'
import { jsonRequest } from './playwright.helpers'

const verifyUrl = process.env.CONSOLE_E2E_VERIFY_URL ?? 'http://127.0.0.1:8081/verify'
const botDispatcherUrl = process.env.CONSOLE_E2E_BOT_DISPATCHER_URL ?? 'http://127.0.0.1:8098'

export type Verification = {
  status: number
  appId?: string
  publish?: unknown
  error?: string
}

export async function verifyWithVts(token: string): Promise<Verification> {
  const response = await fetch(verifyUrl, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ token })
  })
  const body = (await response.json()) as {
    appId?: string
    claims?: { publish?: unknown }
    error?: string
  }
  return {
    status: response.status,
    appId: body.appId,
    publish: body.claims?.publish,
    error: body.error
  }
}

/** Waits, because the VTS notices a deleted app or a replaced secret only on its next registry read (every 5 s). */
export async function expectVtsToReject(token: string, error: string): Promise<void> {
  await expect.poll(() => verifyWithVts(token), { timeout: 15_000 }).toMatchObject({ status: 401, error })
}

const base64url = (data: string) => Buffer.from(data).toString('base64url')

function signClaims(appId: string, secret: string, claims: Record<string, unknown>, ttlSeconds: number): string {
  const now = Math.floor(Date.now() / 1000)
  const signingInput = `${base64url('{"alg":"HS256"}')}.${base64url(JSON.stringify({ appId, ...claims, iat: now, exp: now + ttlSeconds }))}`
  const signature = createHmac('sha256', secret).update(signingInput).digest('base64url')
  return `${signingInput}.${signature}`
}

export function signWithSecret(appId: string, secret: string, publish: string): string {
  return signClaims(appId, secret, { publish }, 3600)
}

/// A `bot-dispatcher` launch token, which requires the `bots` claim and accepts at most 5 minutes.
export function signBotToken(appId: string, secret: string, bots = ''): string {
  return signClaims(appId, secret, { bots }, 240)
}

/// Opens the browser examples publisher in a new page and publishes a camera and microphone broadcast.
export async function startPublisher(context: BrowserContext, token: string, namespace: string): Promise<Page> {
  const publisherUrl = new URL(
    process.env.CONSOLE_E2E_PUBLISHER_URL ?? 'http://127.0.0.1:4173/moq-wasm/examples/media/publisher/index.html'
  )
  publisherUrl.searchParams.set('moqtUrl', process.env.CONSOLE_E2E_MOQT_URL ?? 'https://127.0.0.1:4433')
  publisherUrl.searchParams.set('trackNamespace', namespace)
  publisherUrl.searchParams.set('jwt', token)
  const publisher = await context.newPage()
  await publisher.goto(publisherUrl.toString(), { waitUntil: 'domcontentloaded' })
  await publisher.getByTestId('publisher-connect-button').click()
  await expect(publisher.getByTestId('publisher-connection-status')).toContainText('接続しました:')
  await publisher.getByTestId('publisher-get-user-media-button').click()
  await expect(publisher.getByTestId('publisher-capture-status')).toContainText('メディア準備完了')
  await publisher.getByTestId('publisher-send-button').click()
  await expect(publisher.getByTestId('publisher-send-status')).toContainText('Publish を開始しました')
  return publisher
}

/// Starts a MoQ recording of `room` through `bot-dispatcher` and returns the bot ID.
export async function startMoqRecording(room: string, launchToken: string): Promise<string> {
  const bot = await jsonRequest<{ id: string }>(`${botDispatcherUrl}/bots/recorder`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${launchToken}` },
    body: JSON.stringify({
      namespace_prefix: room,
      options: { layout: 'combined', composite: false, format: 'moq' }
    })
  })
  return bot.id
}

export async function stopRecorderBot(botId: string, launchToken: string): Promise<void> {
  await jsonRequest(`${botDispatcherUrl}/bots/recorder/${botId}`, {
    method: 'DELETE',
    headers: { Authorization: `Bearer ${launchToken}` }
  })
}

export function appIdOf(token: string): string {
  return JSON.parse(Buffer.from(token.split('.')[1], 'base64url').toString()).appId
}

export async function keepShownSecret(page: Page): Promise<string> {
  const dialog = page.getByRole('dialog')
  const secret = (await dialog.locator('code').textContent()) ?? ''
  await dialog.getByLabel('secret を安全な場所に保存しました').check()
  await dialog.getByRole('button', { name: '閉じる' }).click()
  await expect(dialog).toBeHidden()
  return secret
}

const sidebar = (page: Page) => page.locator('aside')

export const appPages = ['概要', '認証（secret）', 'トークン発行'] as const

type AppPage = (typeof appPages)[number]

export async function openAppPage(page: Page, label: AppPage | '配信' | '録画'): Promise<void> {
  await sidebar(page).getByRole('navigation', { name: 'メニュー' }).getByRole('button', { name: label }).click()
}

export async function openAppSwitcher(page: Page): Promise<Locator> {
  await sidebar(page).getByRole('button', { name: 'app を切り替え' }).click()
  return page.getByRole('menu')
}

export const projectSwitcher = (page: Page) => sidebar(page).getByRole('button', { name: 'プロジェクトを切り替え' })

export async function openProjectSwitcher(page: Page): Promise<Locator> {
  await projectSwitcher(page).click()
  return page.getByRole('menu')
}

export async function createProject(page: Page, name: string): Promise<void> {
  const menu = await openProjectSwitcher(page)
  await menu.getByRole('menuitem', { name: 'プロジェクトを作成' }).click()
  await page.getByLabel('プロジェクト名').fill(name)
  await page.getByRole('dialog').getByRole('button', { name: '作成' }).click()
  await expect(page.getByRole('dialog')).toBeHidden()
  await expect(projectSwitcher(page)).toContainText(name)
}

export const projectPages = ['すべての app', 'メンバー', 'プロジェクト設定'] as const

export async function openProjectPage(page: Page, label: (typeof projectPages)[number]): Promise<void> {
  await sidebar(page).getByRole('navigation', { name: 'メニュー' }).getByRole('button', { name: label }).click()
}

export async function selectApp(page: Page, appId: string): Promise<void> {
  const menu = await openAppSwitcher(page)
  await menu.getByRole('menuitem', { name: appId }).click()
}

export async function createApp(page: Page, name: string): Promise<string> {
  const menu = await openAppSwitcher(page)
  await menu.getByRole('menuitem', { name: 'app を作成' }).click()
  await page.getByLabel('app 名').fill(name)
  await page.getByRole('button', { name: '作成して secret を表示' }).click()
  return keepShownSecret(page)
}

export async function issueToken(page: Page, path: string): Promise<string> {
  await openAppPage(page, 'トークン発行')
  await page.getByPlaceholder('live/room-1').fill(path)
  await page.getByRole('button', { name: 'トークンを発行' }).click()
  const dialog = page.getByRole('dialog', { name: 'トークンを発行しました' })
  const token = (await dialog.locator('code').textContent()) ?? ''
  await dialog.getByRole('button', { name: '閉じる' }).click()
  return token
}

export async function rotateSecret(page: Page): Promise<string> {
  await openAppPage(page, '認証（secret）')
  await page.getByRole('button', { name: '作り直す' }).click()
  await page.getByRole('dialog').getByRole('button', { name: '作り直す' }).click()
  await expect(page.getByRole('dialog', { name: '新しい secret' })).toBeVisible()
  return keepShownSecret(page)
}

export async function deleteApp(page: Page): Promise<void> {
  await openAppPage(page, '概要')
  await page.getByRole('button', { name: 'app を削除' }).click()
  await page.getByRole('dialog').getByRole('button', { name: '削除する' }).click()
}

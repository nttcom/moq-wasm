import { expect, test } from '@playwright/test'
import {
  appIdOf,
  appPages,
  createApp,
  createProject,
  deleteApp,
  issueToken,
  openAppPage,
  openAppSwitcher,
  openProjectPage,
  openProjectSwitcher,
  projectSwitcher,
  rotateSecret,
  selectApp,
  signWithSecret,
  verifyWithVts
} from '../../console-e2e-arrange'

test('tokens of an app pass the VTS until its secret is rotated or the app is deleted', async ({ page }) => {
  // Arrange
  await page.goto('/')
  await createProject(page, 'e2e')
  const secret = await createApp(page, 'e2e')

  // Act
  const issued = await issueToken(page, 'site1')
  const appId = appIdOf(issued)
  const selfSigned = signWithSecret(appId, secret, 'site1')

  // Assert: both the console's token and one signed with the secret shown once are accepted
  expect(await verifyWithVts(issued)).toEqual({
    status: 200,
    appId,
    publish: 'site1',
    error: undefined
  })
  expect((await verifyWithVts(selfSigned)).status).toBe(200)

  // Act
  const rotated = await rotateSecret(page)

  // Assert: tokens signed with the old secret stop working, the new secret's do not
  expect(rotated).not.toBe(secret)
  expect(await verifyWithVts(issued)).toMatchObject({
    status: 401,
    error: 'invalid_signature'
  })
  expect(await verifyWithVts(selfSigned)).toMatchObject({
    status: 401,
    error: 'invalid_signature'
  })
  const signedAfterRotation = signWithSecret(appId, rotated, 'site1')
  expect((await verifyWithVts(signedAfterRotation)).status).toBe(200)

  // Act
  await deleteApp(page)

  // Assert
  await expect(page.getByRole('heading', { name: '最初の app を作成' })).toBeVisible()
  expect(await verifyWithVts(signedAfterRotation)).toMatchObject({
    status: 401,
    error: 'unknown_app'
  })
})

test('apps of one project keep their own appId, secret and tokens', async ({ page }) => {
  // Arrange
  await page.goto('/')
  await createProject(page, 'e2e-apps')
  const firstSecret = await createApp(page, 'e2e-first')
  const firstToken = await issueToken(page, 'site1')
  const firstId = appIdOf(firstToken)
  const secondSecret = await createApp(page, 'e2e-second')
  const secondToken = await issueToken(page, 'site2')
  const secondId = appIdOf(secondToken)

  // Act
  const menu = await openAppSwitcher(page)

  // Assert
  await expect(menu.getByRole('menuitem')).toHaveText([
    new RegExp(firstId),
    new RegExp(secondId),
    'すべての app',
    'app を作成'
  ])
  await page.keyboard.press('Escape')

  for (const [shown, other] of [
    [firstId, secondId],
    [secondId, firstId]
  ]) {
    // Act
    await selectApp(page, shown)

    // Assert
    for (const label of appPages) {
      await openAppPage(page, label)
      await expect(page.locator('main')).toContainText(shown)
      await expect(page.locator('main')).not.toContainText(other)
    }
  }

  // Act / Assert
  expect(await verifyWithVts(firstToken)).toMatchObject({
    status: 200,
    appId: firstId
  })
  expect(await verifyWithVts(secondToken)).toMatchObject({
    status: 200,
    appId: secondId
  })
  expect(await verifyWithVts(signWithSecret(secondId, firstSecret, 'site1'))).toMatchObject({
    status: 401,
    error: 'invalid_signature'
  })
  expect(await verifyWithVts(signWithSecret(firstId, secondSecret, 'site2'))).toMatchObject({
    status: 401,
    error: 'invalid_signature'
  })

  // Act: rotate the second app's secret
  const rotated = await rotateSecret(page)

  // Assert
  expect(await verifyWithVts(secondToken)).toMatchObject({
    status: 401,
    error: 'invalid_signature'
  })
  expect((await verifyWithVts(firstToken)).status).toBe(200)
  const signedAfterRotation = signWithSecret(secondId, rotated, 'site2')
  expect((await verifyWithVts(signedAfterRotation)).status).toBe(200)

  // Act
  await selectApp(page, firstId)
  await deleteApp(page)

  // Assert
  await expect((await openAppSwitcher(page)).getByRole('menuitem')).toHaveText([
    new RegExp(secondId),
    'すべての app',
    'app を作成'
  ])
  expect(await verifyWithVts(firstToken)).toMatchObject({
    status: 401,
    error: 'unknown_app'
  })
  expect((await verifyWithVts(signedAfterRotation)).status).toBe(200)
})

test('an owner adds a member by email and loses the owner controls after stepping down', async ({ page }) => {
  // Arrange
  await page.goto('/')
  await createProject(page, 'e2e-members')
  await openProjectPage(page, 'メンバー')
  const main = page.locator('main')
  const ownRole = main.getByLabel('e2e-employee@example.com の役割')
  const teammateRole = main.getByLabel('teammate@example.com の役割')

  // Act
  await main.getByLabel('メールアドレス').fill(' Teammate@Example.com ')
  await main.getByRole('button', { name: '追加' }).click()

  // Assert: the email is stored trimmed and lowercased, as a member
  await expect(teammateRole).toHaveValue('member')

  // Act
  await ownRole.selectOption('member')

  // Assert: the only owner cannot step down
  await expect(main.getByText('オーナーが 1 人だけのため', { exact: false })).toBeVisible()
  await expect(ownRole).toHaveValue('owner')

  // Act
  await teammateRole.selectOption('owner')
  await expect(teammateRole).toHaveValue('owner')
  await ownRole.selectOption('member')

  // Assert: a member sees the list without the owner controls
  await expect(main.getByRole('button', { name: '追加' })).toBeHidden()
  await expect(main.getByRole('combobox')).toHaveCount(0)
  await expect(main.getByRole('button', { name: '外す' })).toHaveCount(0)
  await openProjectPage(page, 'プロジェクト設定')
  await expect(main.getByRole('button', { name: 'プロジェクトを削除' })).toBeHidden()
  await expect(main.getByRole('button', { name: '保存' })).toBeHidden()
})

test('the 配信 page previews a live broadcast and again after it is republished', async ({ page, context }) => {
  // Arrange
  const pageErrors: string[] = []
  page.on('console', (message) => {
    if (message.type() === 'error') pageErrors.push(message.text())
  })
  page.on('pageerror', (error) => pageErrors.push(error.message))
  await page.goto('/')
  await createProject(page, 'e2e-broadcast')
  await createApp(page, 'e2e-broadcast')
  const token = await issueToken(page, 'live')
  const appId = appIdOf(token)
  const main = page.locator('main')
  await openAppPage(page, '配信')
  await expect(main.getByRole('heading', { name: '配信', level: 1 })).toBeVisible()
  await expect(main.getByText('現在配信中のストリームはありません。')).toBeVisible({ timeout: 30_000 })

  // Act: publish a camera broadcast from the browser examples publisher
  const namespace = `${appId}/live/e2e`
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

  // Assert: the card appears with the path and renders video frames
  await expect(main.getByText('live/e2e', { exact: true })).toBeVisible({ timeout: 30_000 })
  const player = main.locator('moq-player')
  await expect(player).toHaveCount(1)
  const video = player.locator('video[data-testid="live-player-video"]')
  await expect
    .poll(async () => video.evaluate((element) => (element as HTMLVideoElement).readyState), { timeout: 30_000 })
    .toBeGreaterThanOrEqual(2)
  await expect
    .poll(async () => video.evaluate((element) => (element as HTMLVideoElement).videoWidth), { timeout: 30_000 })
    .toBeGreaterThan(0)
  expect(pageErrors.filter((message) => /Content Security Policy|Refused to/i.test(message))).toEqual([])

  // Act: unmute from the button over the video
  await main.getByRole('button', { name: '音声を出す' }).click()
  await expect(main.getByRole('button', { name: 'ミュート' })).toBeVisible()

  // Act: wait for something to rewind to, then skip back
  await player.hover()
  const seekbar = main.getByRole('slider', { name: '再生位置' })
  await expect
    .poll(
      async () =>
        seekbar.evaluate((input) => Number((input as HTMLInputElement).max) - Number((input as HTMLInputElement).min)),
      { timeout: 60_000 }
    )
    .toBeGreaterThan(10)
  await main.getByRole('button', { name: '−5秒' }).click()

  // Assert: the card shows the past until it is taken back to live
  const reviewCanvas = player.getByTestId('live-player-review-canvas')
  const backToLive = main.getByRole('button', { name: 'ライブへ' })
  await expect(reviewCanvas).toBeVisible()
  await backToLive.click()
  await expect(reviewCanvas).toBeHidden()
  await expect(video).toBeVisible()

  // Act / Assert: the left end of the seek bar, chosen with the keyboard
  await player.hover()
  await seekbar.press('Home')
  await expect(reviewCanvas).toBeVisible()
  await backToLive.click()
  await expect(reviewCanvas).toBeHidden()

  // Act / Assert: a position chosen with the pointer
  await player.hover()
  await seekbar.click()
  await expect(reviewCanvas).toBeVisible()
  await backToLive.click()
  await expect(main.getByText('LIVE', { exact: true })).toBeVisible()

  // Act: stop the publisher
  await publisher.getByTestId('publisher-close-button').click()
  await expect(publisher.getByTestId('publisher-connection-status')).toContainText('切断しました')

  // Assert: the card disappears and the empty state returns
  await expect(player).toHaveCount(0, { timeout: 30_000 })
  await expect(main.getByText('現在配信中のストリームはありません。')).toBeVisible({ timeout: 30_000 })

  // Act: publish the same namespace again
  await publisher.getByTestId('publisher-connect-button').click()
  await expect(publisher.getByTestId('publisher-connection-status')).toContainText('接続しました:')
  await publisher.getByTestId('publisher-send-button').click()
  await expect(publisher.getByTestId('publisher-send-status')).toContainText('Publish を開始しました')

  // Assert: the card and its video render again
  await expect(main.getByText('live/e2e', { exact: true })).toBeVisible({ timeout: 30_000 })
  await expect(player).toHaveCount(1)
  await expect
    .poll(async () => video.evaluate((element) => (element as HTMLVideoElement).readyState), { timeout: 30_000 })
    .toBeGreaterThanOrEqual(2)
  await expect
    .poll(async () => video.evaluate((element) => (element as HTMLVideoElement).videoWidth), { timeout: 30_000 })
    .toBeGreaterThan(0)
  expect(pageErrors.filter((message) => /Content Security Policy|Refused to/i.test(message))).toEqual([])

  // Act: stop the publisher again
  await publisher.getByTestId('publisher-close-button').click()
  await expect(publisher.getByTestId('publisher-connection-status')).toContainText('切断しました')
  await expect(player).toHaveCount(0, { timeout: 30_000 })
  await publisher.close()
})

test('recording tiles show covers and retry a failed cover after 再読み込み', async ({ page }) => {
  // Arrange
  await page.goto('/')
  await createProject(page, 'e2e-recordings')
  await createApp(page, 'e2e-recordings')
  const token = await issueToken(page, 'site1')
  const appId = appIdOf(token)
  const main = page.locator('main')
  const recordingsPath = `/api/apps/${encodeURIComponent(appId)}/recordings`
  const recording = (id: string, room: string, coverFrame: string | null) => ({
    id,
    requested_at_ms: 1700000000000,
    namespace_prefix: `${appId}/${room}`,
    state: 'finished',
    error: null,
    members: [],
    files: [{ name: 'composite.mp4', size_bytes: 1000 }],
    transcript: null,
    cover_frame: coverFrame
  })
  let listRequests = 0
  let laterCoverRequests = 0
  let laterCoverAvailable = false
  await page.route(
    (url) => url.pathname === recordingsPath || url.pathname.startsWith(`${recordingsPath}/`),
    async (route) => {
      const { pathname } = new URL(route.request().url())
      if (pathname === recordingsPath) {
        listRequests += 1
        await route.fulfill({
          json: {
            recordings: [
              recording('1700000000000-000001', 'room-with-cover', '1000-camera.jpg'),
              recording('1700000001000-000002', 'room-without-cover', null),
              recording('1700000002000-000003', 'room-later-cover', '1000-camera.jpg')
            ]
          }
        })
        return
      }
      if (pathname.endsWith('/frames/1000-camera.jpg')) {
        if (pathname.includes('/1700000002000-000003/')) {
          laterCoverRequests += 1
          if (!laterCoverAvailable) {
            await route.fulfill({
              status: 404,
              headers: { 'cache-control': 'no-store' },
              json: { error: 'no_frame' }
            })
            return
          }
        }
        await route.fulfill({
          status: 200,
          contentType: 'image/svg+xml',
          body: '<svg xmlns="http://www.w3.org/2000/svg" width="16" height="9"><rect width="16" height="9" fill="#3366cc"/></svg>'
        })
        return
      }
      await route.fulfill({ status: 404, json: { error: 'not_found' } })
    }
  )

  // Act
  await openAppPage(page, '録画')
  await expect(main.getByRole('heading', { name: '録画', level: 1 })).toBeVisible()
  const withCover = main.locator('#recording-tile-1700000000000-000001')
  const withoutCover = main.locator('#recording-tile-1700000001000-000002')
  const laterCover = main.locator('#recording-tile-1700000002000-000003')
  await expect(withCover).toBeVisible()
  await expect(withoutCover).toBeVisible()
  await expect(laterCover).toBeVisible()

  // Assert: the tile with a cover loads it, and the tile without a cover renders no image
  await expect(withCover.locator('img')).toHaveCount(1)
  await expect
    .poll(async () => withCover.locator('img').evaluate((element) => (element as HTMLImageElement).naturalWidth))
    .toBeGreaterThan(0)
  await expect(withoutCover.locator('img')).toHaveCount(0)

  // Assert: a failed cover leaves the box empty until 再読み込み returns a new list and retries
  await expect.poll(() => laterCoverRequests).toBe(1)
  await expect(laterCover.locator('img')).toHaveCount(0)
  laterCoverAvailable = true
  await main.getByRole('button', { name: '再読み込み' }).click()
  await expect.poll(() => listRequests).toBeGreaterThanOrEqual(2)
  await expect(laterCover.locator('img')).toHaveCount(1)
  await expect
    .poll(async () => laterCover.locator('img').evaluate((element) => (element as HTMLImageElement).naturalWidth))
    .toBeGreaterThan(0)
})

test('an owner renames a project and deletes it once its apps are gone', async ({ page }) => {
  // Arrange
  await page.goto('/')
  await createProject(page, 'e2e-kept')
  await createProject(page, 'e2e-settings')
  await createApp(page, 'e2e-doomed')
  await openProjectPage(page, 'プロジェクト設定')
  const main = page.locator('main')

  // Act
  await main.getByLabel('プロジェクト名').fill('e2e-renamed')
  await main.getByRole('button', { name: '保存' }).click()

  // Assert
  await expect(projectSwitcher(page)).toContainText('e2e-renamed')
  await expect(main.getByRole('button', { name: 'プロジェクトを削除' })).toBeDisabled()

  // Act
  await deleteApp(page)
  await openProjectPage(page, 'プロジェクト設定')
  await main.getByRole('button', { name: 'プロジェクトを削除' }).click()
  await page.getByRole('dialog').getByRole('button', { name: '削除する' }).click()

  // Assert: only the deleted project leaves the switcher
  await expect(page.getByRole('dialog')).toBeHidden()
  const menu = await openProjectSwitcher(page)
  await expect(menu.getByRole('menuitem', { name: /e2e-renamed/ })).toHaveCount(0)
  await expect(menu.getByRole('menuitem', { name: /e2e-kept/ })).toHaveCount(1)
})

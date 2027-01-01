import { expect, test, type Locator, type Page, type Request } from '@playwright/test'
import { setTimeout as sleep } from 'node:timers/promises'
import {
  appIdOf,
  appPages,
  createApp,
  createProject,
  deleteApp,
  expectVtsToReject,
  issueToken,
  keepShownSecret,
  openAppPage,
  openAppSwitcher,
  openProjectPage,
  openProjectSwitcher,
  projectSwitcher,
  rotateSecret,
  selectApp,
  signBotToken,
  signWithSecret,
  startMoqRecording,
  startPublisher,
  stopRecorderBot,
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
  await expectVtsToReject(issued, 'invalid_signature')
  await expectVtsToReject(selfSigned, 'invalid_signature')
  const signedAfterRotation = signWithSecret(appId, rotated, 'site1')
  expect((await verifyWithVts(signedAfterRotation)).status).toBe(200)

  // Act
  await deleteApp(page)

  // Assert
  await expect(page.getByRole('heading', { name: '最初の app を作成' })).toBeVisible()
  await expectVtsToReject(signedAfterRotation, 'unknown_app')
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

  // Act
  const recordingSearch = page.locator('main').getByLabel('録画を検索')
  await openAppPage(page, '録画')
  await recordingSearch.fill('typed for the second app')
  await selectApp(page, firstId)

  // Assert: switching the app remounts the open page
  await expect(page.locator('main')).toContainText('app: e2e-first')
  await expect(recordingSearch).toHaveValue('')
  await selectApp(page, secondId)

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
  await expectVtsToReject(secondToken, 'invalid_signature')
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
  await expectVtsToReject(firstToken, 'unknown_app')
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
  const publisher = await startPublisher(context, token, `${appId}/live/e2e`)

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

test('a MoQ recording plays in the browser and releases its replay when closed', async ({ page, context }) => {
  test.setTimeout(180_000)
  // Arrange: collect CSP console errors, uncaught page errors, and the replay request's outcome
  const consoleErrors: string[] = []
  const pageErrors: string[] = []
  page.on('console', (message) => {
    if (message.type() === 'error') consoleErrors.push(message.text())
  })
  page.on('pageerror', (error) => pageErrors.push(error.message))
  const publishOutcomes: string[] = []
  let publishRequested = false
  const isPublishRequest = (request: Request) => {
    const { pathname } = new URL(request.url())
    return request.method() === 'POST' && /^\/api\/apps\/[^/]+\/recordings\/[^/]+\/publish$/.test(pathname)
  }
  page.on('request', (request) => {
    if (isPublishRequest(request)) publishRequested = true
  })
  page.on('requestfailed', (request) => {
    if (isPublishRequest(request)) publishOutcomes.push(request.failure()?.errorText ?? 'failed')
  })
  page.on('requestfinished', (request) => {
    if (isPublishRequest(request)) publishOutcomes.push('finished')
  })
  await page.goto('/')
  await createProject(page, 'e2e-moq-recording')
  const secret = await createApp(page, 'e2e-moq-recording')
  const token = await issueToken(page, 'live')
  const appId = appIdOf(token)
  const main = page.locator('main')
  await openAppPage(page, '配信')
  await expect(main.getByRole('heading', { name: '配信', level: 1 })).toBeVisible()
  await expect(main.getByText('現在配信中のストリームはありません。')).toBeVisible({ timeout: 30_000 })

  // Act: publish camera and microphone under <appId>/live/e2e, so the recorded room is <appId>/live with member e2e
  const room = `${appId}/live`
  const publisher = await startPublisher(context, token, `${room}/e2e`)
  // Wait for the live preview to render, so the publisher's catalog is settled before recording starts.
  const liveVideo = main.locator('moq-player video[data-testid="live-player-video"]')
  await expect
    .poll(async () => liveVideo.evaluate((element) => (element as HTMLVideoElement).videoWidth), { timeout: 30_000 })
    .toBeGreaterThan(0)

  // Act: record the room as MoQ for about 15 s, then stop and wait for the recording to finish
  const launchToken = signBotToken(appId, secret)
  const botId = await startMoqRecording(room, launchToken)
  await expect
    .poll(async () => (await consoleRecordingOfRoom(page, appId, room))?.state, { timeout: 60_000 })
    .toBe('recording')
  const recording = await consoleRecordingOfRoom(page, appId, room)
  if (!recording) throw new Error('the room recording disappeared')
  expect(recording.format).toBe('moq')
  await sleep(15_000)
  await stopRecorderBot(botId, launchToken)
  await expect
    .poll(async () => (await consoleRecordingOfRoom(page, appId, room))?.state, { timeout: 30_000 })
    .toBe('finished')
  await publisher.getByTestId('publisher-close-button').click()
  await expect(publisher.getByTestId('publisher-connection-status')).toContainText('切断しました')
  await publisher.close()

  // Arrange: the recording has a transcript with two speakers' lines both 5 s in (no speech service runs here)
  await page.route(`**/api/apps/${appId}/recordings`, async (route) => {
    const response = await route.fetch()
    const answer = (await response.json()) as { recordings: { id: string; transcript: unknown }[] }
    for (const each of answer.recordings) {
      if (each.id === recording.id) each.transcript = { state: 'done' }
    }
    await route.fulfill({ response, json: answer })
  })
  await page.route(`**/api/apps/${appId}/recordings/${recording.id}/transcript`, (route) =>
    route.fulfill({
      json: {
        version: 1,
        asr: 'e2e',
        origin_unix_us: 0,
        segments: [
          { speaker: `${room}/e2e`, start_ms: 5000, end_ms: 6000, text: 'first speaker line' },
          { speaker: `${room}/other`, start_ms: 5000, end_ms: 6000, text: 'second speaker line' }
        ]
      }
    })
  )

  // Act: open the recording in the console
  await openAppPage(page, '録画')
  await expect(main.getByRole('heading', { name: '録画', level: 1 })).toBeVisible()
  const tile = main.locator(`#recording-tile-${recording.id}`)
  await expect(tile).toBeVisible({ timeout: 30_000 })

  // Assert: the tile marks the MoQ format and shows no file count
  await expect(tile).toContainText('MoQ')
  await expect(tile).not.toContainText('ファイル')
  await tile.click()
  const detail = main.locator(`#recording-${recording.id}`)
  await expect(detail).toBeVisible()
  await expect(detail).toContainText('MoQ')
  await expect(detail).not.toContainText('ファイル')

  // Act: start playback
  await detail.getByRole('button', { name: '再生', exact: true }).click()
  const status = detail.getByRole('status')
  await expect(status).toHaveText('再生中', { timeout: 60_000 })
  expect(publishRequested).toBe(true)

  // Assert: the picture has a size, advances, and changes while the position moves
  const slider = detail.getByRole('slider', { name: '再生位置' })
  const canvas = detail.locator('canvas[data-testid="live-player-review-canvas"]:visible')
  await expect(canvas).toBeVisible({ timeout: 30_000 })
  await expect
    .poll(
      async () =>
        canvas.evaluate((element) => {
          const canvas = element as HTMLCanvasElement
          return canvas.width * canvas.height
        }),
      { timeout: 30_000 }
    )
    .toBeGreaterThan(0)
  const firstPicture = await pictureSignature(canvas)
  const startPosition = Number(await slider.inputValue())
  await expect
    .poll(async () => Number(await slider.inputValue()), { timeout: 30_000 })
    .toBeGreaterThan(startPosition + 0.5)
  await expect.poll(() => pictureSignature(canvas), { timeout: 30_000 }).not.toBe(firstPicture)

  // Act: seek with the slider
  const max = Number(await slider.getAttribute('max'))
  expect(max).toBeGreaterThan(10)
  const target = max * 0.6
  await slider.evaluate((element, value) => {
    const input = element as HTMLInputElement
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')?.set
    setter?.call(input, String(value))
    input.dispatchEvent(new Event('input', { bubbles: true }))
    input.dispatchEvent(new Event('change', { bubbles: true }))
  }, target)

  // Assert: the position moves to the target and playback goes on
  await expect
    .poll(async () => Math.abs(Number(await slider.inputValue()) - target), { timeout: 15_000 })
    .toBeLessThan(1)
  const seekedTo = Number(await slider.inputValue())
  await expect.poll(async () => Number(await slider.inputValue()), { timeout: 15_000 }).toBeGreaterThan(seekedTo + 0.5)
  await expect(status).toHaveText('再生中')

  // Act: drag across the first line's text
  const firstLine = detail.getByRole('listitem').filter({ hasText: 'first speaker line' })
  const secondLine = detail.getByRole('listitem').filter({ hasText: 'second speaker line' })
  const firstText = firstLine.getByText('first speaker line')
  await firstText.scrollIntoViewIfNeeded()
  const textBox = await firstText.boundingBox()
  if (!textBox) throw new Error('the transcript line has no box')
  await page.mouse.move(textBox.x + 1, textBox.y + textBox.height / 2)
  await page.mouse.down()
  await page.mouse.move(textBox.x + textBox.width - 1, textBox.y + textBox.height / 2, { steps: 5 })
  await page.mouse.up()

  // Assert: the text is selected and the drag did not seek, which would highlight the line
  expect(await page.evaluate(() => window.getSelection()?.toString())).toContain('speaker')
  await expect(firstLine).not.toHaveClass(/bg-brand-50/)

  // Act: click the first of the two lines, with that text still selected
  await firstLine.getByRole('button').click()

  // Assert: the clicked line is highlighted, not the other one that starts at the same time
  await expect(firstLine).toHaveClass(/bg-brand-50/)
  await expect(secondLine).not.toHaveClass(/bg-brand-50/)

  // Assert: playback goes back from past the slider target to the line's start and goes on
  await expect.poll(async () => Number(await slider.inputValue()), { timeout: 15_000 }).toBeLessThan(6)
  const linePosition = Number(await slider.inputValue())
  expect(linePosition).toBeGreaterThan(2.5)
  await expect
    .poll(async () => Number(await slider.inputValue()), { timeout: 15_000 })
    .toBeGreaterThan(linePosition + 0.5)
  await expect(status).toHaveText('再生中')

  // Act: pause
  await detail.getByRole('button', { name: '一時停止' }).click()
  await expect(status).toHaveText('一時停止中')
  const pausedAt = Number(await slider.inputValue())
  await waitAnimationFrames(page, 60)

  // Assert: the position does not move while paused
  expect(Number(await slider.inputValue())).toBe(pausedAt)

  // Act: close the recording detail
  await detail.getByRole('button', { name: '閉じる' }).click()

  // Assert: the player is removed and the recorder's publish request is aborted
  await expect(detail).toHaveCount(0)
  await expect(main.locator('canvas[data-testid="live-player-review-canvas"]')).toHaveCount(0)
  await expect.poll(() => publishOutcomes.length, { timeout: 15_000 }).toBeGreaterThan(0)
  expect(publishOutcomes.some((outcome) => outcome === 'finished' || outcome.includes('ABORTED'))).toBe(true)

  // Assert: no Content Security Policy console errors and no uncaught page errors
  expect(consoleErrors.filter((message) => /Content Security Policy|Refused to/i.test(message))).toEqual([])
  expect(pageErrors).toEqual([])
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

test('pressing Enter twice in the create dialog creates one app', async ({ page }) => {
  // Arrange: a create request that stays unanswered until released
  await page.goto('/')
  await createProject(page, 'e2e-double-enter')
  const created: Request[] = []
  let releaseCreate!: () => void
  const createHeld = new Promise<void>((resolve) => {
    releaseCreate = resolve
  })
  await page.route('**/api/projects/*/apps', async (route) => {
    if (route.request().method() === 'POST') {
      created.push(route.request())
      await createHeld
    }
    await route.continue()
  })
  const menu = await openAppSwitcher(page)
  await menu.getByRole('menuitem', { name: 'app を作成' }).click()
  const name = page.getByLabel('app 名')
  await name.fill('e2e-double-enter-app')

  // Act
  await name.press('Enter')
  await expect(page.getByRole('button', { name: '作成して secret を表示' })).toBeDisabled()
  await name.press('Enter')
  releaseCreate()
  await keepShownSecret(page)

  // Assert
  expect(created).toHaveLength(1)
})

test('a late app rename answer does not overwrite another project', async ({ page }) => {
  // Arrange
  await page.goto('/')
  await createProject(page, 'e2e-rename-first')
  await createApp(page, 'e2e-rename-first-app')
  await createProject(page, 'e2e-rename-second')
  await createApp(page, 'e2e-rename-second-app')
  const secondAppId = appIdOf(await issueToken(page, 'site1'))
  const projectMenu = await openProjectSwitcher(page)
  await projectMenu.getByRole('menuitem', { name: /e2e-rename-first/ }).click()
  await expect(projectSwitcher(page)).toContainText('e2e-rename-first')
  await openAppPage(page, '概要')
  const main = page.locator('main')
  await expect(main.getByLabel('app 名')).toHaveValue('e2e-rename-first-app')

  let releaseRename!: () => void
  const renameHeld = new Promise<void>((resolve) => {
    releaseRename = resolve
  })
  let renameAnswered!: () => void
  const renameResponseHeld = new Promise<void>((resolve) => {
    renameAnswered = resolve
  })
  await page.route('**/api/apps/*', async (route) => {
    if (route.request().method() !== 'PATCH') {
      await route.continue()
      return
    }
    const response = await route.fetch()
    renameAnswered()
    await renameHeld
    await route.fulfill({ response })
  })

  // Act: save a rename, then switch projects before the answer reaches the page
  await main.getByLabel('app 名').fill('e2e-renamed-app')
  await main.getByRole('button', { name: '保存' }).click()
  await renameResponseHeld
  const menu = await openProjectSwitcher(page)
  await menu.getByRole('menuitem', { name: /e2e-rename-second/ }).click()
  await expect(projectSwitcher(page)).toContainText('e2e-rename-second')
  await expect(main.getByLabel('app 名')).toHaveValue('e2e-rename-second-app')
  const patched = page.waitForResponse(
    (response) => response.request().method() === 'PATCH' && response.url().includes('/api/apps/')
  )
  releaseRename()
  await patched

  // Assert: the second project's app is still shown
  await openAppPage(page, '認証（secret）')
  await expect(main).toContainText(secondAppId)
})

type ConsoleRecording = {
  id: string
  namespace_prefix: string
  format?: 'mp4' | 'moq'
  state: string
}

async function consoleRecordingOfRoom(page: Page, appId: string, room: string): Promise<ConsoleRecording | undefined> {
  const response = await page.request.get(`/api/apps/${encodeURIComponent(appId)}/recordings`)
  if (!response.ok()) return undefined
  const body = (await response.json()) as { recordings: ConsoleRecording[] }
  return body.recordings.find((recording) => recording.namespace_prefix === room)
}

/// A hash of sampled canvas pixels, to tell whether the presented frame changed.
function pictureSignature(canvas: Locator): Promise<string> {
  return canvas.evaluate((element) => {
    const canvas = element as HTMLCanvasElement
    const context = canvas.getContext('2d')
    if (!context || canvas.width === 0 || canvas.height === 0) return ''
    const { data } = context.getImageData(0, 0, canvas.width, canvas.height)
    let hash = 2166136261
    for (let index = 0; index < data.length; index += 4 * 101) {
      hash = Math.imul(hash ^ data[index] ^ (data[index + 1] << 8) ^ (data[index + 2] << 16), 16777619)
    }
    return `${canvas.width}x${canvas.height}:${hash >>> 0}`
  })
}

async function waitAnimationFrames(page: Page, frames: number): Promise<void> {
  await page.evaluate(
    (count) =>
      new Promise<void>((resolve) => {
        let remaining = count
        const step = () => {
          remaining -= 1
          if (remaining <= 0) {
            resolve()
          } else {
            requestAnimationFrame(step)
          }
        }
        requestAnimationFrame(step)
      }),
    frames
  )
}

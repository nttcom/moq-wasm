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

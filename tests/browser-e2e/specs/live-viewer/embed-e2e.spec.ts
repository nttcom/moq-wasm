import { expect, test } from '@playwright/test'
import { EMBED_PATH } from '../../playwright.helpers'
import { expectVideoDecoded, liveViewerE2EConfig } from '../../live-viewer-e2e-arrange'

test('<moq-player> plays the ingested stream, shows controls on its attribute, plays on when moved and stops when removed', async ({
  browser
}) => {
  // Arrange
  const context = await browser.newContext({ ignoreHTTPSErrors: true })
  const page = await context.newPage()
  const params = new URLSearchParams({
    moqtUrl: liveViewerE2EConfig.moqtUrl,
    trackNamespace: liveViewerE2EConfig.namespace
  })
  await page.goto(`${EMBED_PATH}?${params.toString()}`, { waitUntil: 'domcontentloaded' })
  const player = page.getByTestId('embed-player')
  const seekbar = player.getByTestId('live-player-seekbar')

  try {
    // Act
    await page.getByTestId('embed-play-button').click()

    // Assert
    await expectVideoDecoded(player.getByTestId('live-player-video'))
    await expect(seekbar).toHaveCount(1)

    // Assert: titles and labels follow the page's `lang="ja"`
    const fullscreenButton = player.getByTestId('live-player-fullscreen-button')
    await expect(fullscreenButton).toHaveAttribute('title', '全画面')
    await expect(fullscreenButton).toHaveAttribute('aria-label', '全画面')

    // Act
    await player.evaluate((element) => element.removeAttribute('controls'))

    // Assert: the controls leave, the picture stays
    await expect(seekbar).toHaveCount(0)
    await expect(player).not.toHaveClass(/viewer-stage/)
    await expectVideoDecoded(player.getByTestId('live-player-video'))

    // Act: the page moves the player to another parent within one task
    const keptPlayer = await player.evaluate((element) => {
      const moqPlayer = element as HTMLElementTagNameMap['moq-player']
      const playing = moqPlayer.player
      const parent = document.createElement('div')
      document.body.append(parent)
      parent.append(moqPlayer)
      return new Promise<boolean>((resolve) => setTimeout(() => resolve(moqPlayer.player === playing), 0))
    })

    // Assert: the same player plays on
    expect(keptPlayer).toBe(true)
    await expectVideoDecoded(player.getByTestId('live-player-video'))

    // Act: the page removes the player and adds it back a task later
    const stoppedWhileRemoved = await player.evaluate(async (element) => {
      const moqPlayer = element as HTMLElementTagNameMap['moq-player']
      const parent = moqPlayer.parentElement
      moqPlayer.remove()
      await new Promise((resolve) => setTimeout(resolve, 0))
      const stopped = moqPlayer.player === undefined
      parent?.append(moqPlayer)
      return stopped
    })

    // Assert: it stopped while removed and plays again once back
    expect(stoppedWhileRemoved).toBe(true)
    await expectVideoDecoded(player.getByTestId('live-player-video'))

    // Act
    await page.getByTestId('embed-stop-button').click()

    // Assert: without `src` the player is disposed and its pictures removed
    await expect(player.getByTestId('live-player-video')).toHaveCount(0)
    await expect
      .poll(() => player.evaluate((element) => (element as HTMLElementTagNameMap['moq-player']).player))
      .toBeUndefined()
  } finally {
    await context.close()
  }
})

import { expect, test } from '@playwright/test'
import { processAlive, relayAPid } from '../../goaway-e2e-arrange'
import {
  arrangeMeetingClient,
  decodedFrames,
  enableMedia,
  expectCatalogStatus,
  expectVideoPlaying,
  getMemberCard,
  getMemberVideo,
  joinRoom,
  subscribeMedia
} from '../../meeting-e2e-arrange'

const RELAY_EXIT_TIMEOUT_MS = 20_000
/// Below the 15 fps fake camera's one second of frames.
const FRAMES_AFTER_EXIT = 10

test.setTimeout(120_000)

test('two meeting participants keep seeing each other when the relay drains with GOAWAY', async ({ browser }) => {
  // Arrange: alice and bob join relay A and both see each other's video
  expect(Number.isInteger(relayAPid)).toBe(true)
  const alice = await arrangeMeetingClient(browser)
  const bob = await arrangeMeetingClient(browser)

  try {
    const roomName = `meeting-goaway-${Date.now()}`
    await joinRoom(alice.page, roomName, 'alice', 'a')
    await enableMedia(alice.page)
    await joinRoom(bob.page, roomName, 'bob', 'a')
    await enableMedia(bob.page)
    await expectCatalogStatus(alice.page.page, 'bob', 'subscribed', 60_000)
    await expectCatalogStatus(bob.page.page, 'alice', 'subscribed', 60_000)
    await subscribeMedia(alice.page.page, 'bob')
    await subscribeMedia(bob.page.page, 'alice')
    const bobVideo = getMemberVideo(alice.page.page, 'bob')
    const aliceVideo = getMemberVideo(bob.page.page, 'alice')
    await expectVideoPlaying(bobVideo)
    await expectVideoPlaying(aliceVideo)

    // Act: relay A stops and sends GOAWAY naming relay B
    process.kill(relayAPid, 'SIGINT')
    await expect.poll(() => processAlive(relayAPid), { timeout: RELAY_EXIT_TIMEOUT_MS }).toBe(false)
    const bobFrames = await decodedFrames(bobVideo)
    const aliceFrames = await decodedFrames(aliceVideo)

    // Assert: after relay A exited both still show each other and their videos keep decoding frames
    await expect(getMemberCard(alice.page.page, 'bob')).toBeVisible()
    await expect(getMemberCard(bob.page.page, 'alice')).toBeVisible()
    await expectCatalogStatus(alice.page.page, 'bob', 'subscribed')
    await expectCatalogStatus(bob.page.page, 'alice', 'subscribed')
    await expect.poll(() => decodedFrames(bobVideo), { timeout: 10_000 }).toBeGreaterThan(bobFrames + FRAMES_AFTER_EXIT)
    await expect
      .poll(() => decodedFrames(aliceVideo), { timeout: 10_000 })
      .toBeGreaterThan(aliceFrames + FRAMES_AFTER_EXIT)
  } finally {
    await alice.context.close()
    await bob.context.close()
  }
})

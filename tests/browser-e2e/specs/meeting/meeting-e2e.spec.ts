import { expect, test, type Browser, type Page } from '@playwright/test'
import {
  MEETING_JWT,
  arrangeMeetingClient,
  arrangeRecaptureMeeting,
  decodedFrames,
  enableMedia,
  expectCatalogStatus,
  expectTrackStatus,
  expectVideoPlaying,
  getChatMessageByText,
  getLocalScreenShareVideo,
  getMemberCard,
  getMemberScreenShareVideo,
  getMemberStats,
  getMemberVideo,
  getTrackSelect,
  joinRoom,
  openChat,
  openMemberDetails,
  readBobRecapturedStatuses,
  readCapturedTracks,
  sendChatMessage,
  startScreenShare,
  subscribeMedia,
  throttleCpu
} from '../../meeting-e2e-arrange'

// 4:3, unlike the 16:9 screen share renditions, so a share stretched to a rendition changes the aspect ratio bob decodes.
const SHARED_TAB_VIEWPORT = { width: 960, height: 720 }

// Assert that inter-frames decode too: the publisher sends a keyframe every 30 seconds and when
// a viewer asks for one, so ten more frames within the timeout are mostly inter-frames.
async function expectInterFramesDecoded(video: import('@playwright/test').Locator): Promise<void> {
  const initialFrames = await decodedFrames(video)
  await expect.poll(() => decodedFrames(video), { timeout: 30_000 }).toBeGreaterThanOrEqual(initialFrames + 10)
}

// Assert that the member's audio plays: the A/V offset is only reported while audio chunks are
// being scheduled on a running AudioContext alongside shown frames.
async function expectAudioPlaying(stats: import('@playwright/test').Locator): Promise<void> {
  await expect(stats).toHaveAttribute('data-sync-offset-ms', /\d/, { timeout: 30_000 })
}

// Widest polyline across all stats charts, as a fraction of its chart's width; 1 means a line spans the whole chart.
function widestPlotRatio(page: Page): Promise<number> {
  return page.getByTestId('stats-chart').evaluateAll((charts) =>
    Math.max(
      0,
      ...charts.map((chart) => {
        const lineWidths = [...chart.querySelectorAll('polyline')].map((line) => line.getBoundingClientRect().width)
        return Math.max(0, ...lineWidths) / chart.getBoundingClientRect().width
      })
    )
  )
}

function videoWidth(video: import('@playwright/test').Locator): Promise<number> {
  return video.evaluate((element) => (element as HTMLVideoElement).videoWidth)
}

function videoAspectRatio(video: import('@playwright/test').Locator): Promise<number> {
  return video.evaluate((element) => {
    const { videoWidth, videoHeight } = element as HTMLVideoElement
    return videoWidth / videoHeight
  })
}

// Wait until a remote member's catalog is fully subscribed on the viewer's screen.
async function expectCatalogSubscribed(viewer: import('@playwright/test').Page, memberName: string): Promise<void> {
  await expectCatalogStatus(viewer, memberName, 'subscribed', 60_000)
}

// Assert a remote member's video is playing and audio is being heard.
async function expectMediaFlowing(viewer: import('@playwright/test').Page, memberName: string): Promise<void> {
  await expectVideoPlaying(getMemberVideo(viewer, memberName))
  await expectAudioPlaying(getMemberStats(viewer, memberName))
}

// Subscribe to a remote member's video+audio and assert both are actually flowing.
async function subscribeAndExpectMedia(viewer: import('@playwright/test').Page, memberName: string): Promise<void> {
  await subscribeMedia(viewer, memberName)
  await expectMediaFlowing(viewer, memberName)
}

async function expectTrioExchangesMedia(browser: Browser, roomPrefix: string, bobRelay: 'a' | 'b'): Promise<void> {
  // Arrange
  const alice = await arrangeMeetingClient(browser)
  const bob = await arrangeMeetingClient(browser)
  const carol = await arrangeMeetingClient(browser)

  try {
    const roomName = `${roomPrefix}-${Date.now()}`

    // Act
    await joinRoom(alice.page, roomName, 'alice', 'a')
    await enableMedia(alice.page)
    await joinRoom(bob.page, roomName, 'bob', bobRelay)
    await enableMedia(bob.page)
    await joinRoom(carol.page, roomName, 'carol', 'a')
    await enableMedia(carol.page)

    // Assert
    await Promise.all([
      expectCatalogSubscribed(alice.page.page, 'bob'),
      expectCatalogSubscribed(alice.page.page, 'carol'),
      expectCatalogSubscribed(bob.page.page, 'alice'),
      expectCatalogSubscribed(bob.page.page, 'carol'),
      expectCatalogSubscribed(carol.page.page, 'alice'),
      expectCatalogSubscribed(carol.page.page, 'bob')
    ])

    // Act: subscribe all 6 paths up front to catch the initial keyframes.
    await subscribeMedia(alice.page.page, 'bob')
    await subscribeMedia(alice.page.page, 'carol')
    await subscribeMedia(bob.page.page, 'alice')
    await subscribeMedia(bob.page.page, 'carol')
    await subscribeMedia(carol.page.page, 'alice')
    await subscribeMedia(carol.page.page, 'bob')

    // Assert
    await expectMediaFlowing(alice.page.page, 'bob')
    await expectMediaFlowing(alice.page.page, 'carol')
    await expectMediaFlowing(bob.page.page, 'alice')
    await expectMediaFlowing(bob.page.page, 'carol')
    await expectMediaFlowing(carol.page.page, 'alice')
    await expectMediaFlowing(carol.page.page, 'bob')
  } finally {
    await alice.context.close()
    await bob.context.close()
    await carol.context.close()
  }
}

test('cross-relay: two clients on different relays see each other and receive video+audio', async ({ browser }) => {
  // Arrange
  const client1 = await arrangeMeetingClient(browser)
  const client2 = await arrangeMeetingClient(browser)

  try {
    const roomName = `e2e-cross-relay-${Date.now()}`

    // Act
    await joinRoom(client1.page, roomName, 'alice', 'a')
    await enableMedia(client1.page)
    // Assert
    await expect(client1.page.roomName).toHaveText(roomName)

    // Act
    await joinRoom(client2.page, roomName, 'bob', 'b')
    await enableMedia(client2.page)
    // Assert
    await expect(client2.page.roomName).toHaveText(roomName)
    await expectCatalogStatus(client1.page.page, 'bob', 'subscribed', 60_000)
    await expectCatalogStatus(client2.page.page, 'alice', 'subscribed', 60_000)

    // Act
    await subscribeMedia(client1.page.page, 'bob')
    await subscribeMedia(client2.page.page, 'alice')

    // Assert
    await expectVideoPlaying(getMemberVideo(client1.page.page, 'bob'))
    await expectAudioPlaying(getMemberStats(client1.page.page, 'bob'))
    await expectVideoPlaying(getMemberVideo(client2.page.page, 'alice'))
    await expectAudioPlaying(getMemberStats(client2.page.page, 'alice'))

    // Assert: both directions decode inter-frames, not only keyframes.
    await expectInterFramesDecoded(getMemberVideo(client1.page.page, 'bob'))
    await expectInterFramesDecoded(getMemberVideo(client2.page.page, 'alice'))
  } finally {
    await client1.context.close()
    await client2.context.close()
  }
})

test('a viewer who joins long after the last keyframe sees the camera without waiting for the next one', async ({
  browser
}) => {
  // Arrange: alice's camera sent its last keyframe at least 12 s before bob subscribes; bob fetches that group or asks for a new one
  const alice = await arrangeMeetingClient(browser)
  const bob = await arrangeMeetingClient(browser)
  try {
    const roomName = `e2e-late-join-${Date.now()}`
    await joinRoom(alice.page, roomName, 'alice', 'a')
    await enableMedia(alice.page)
    await alice.page.page.waitForTimeout(12_000)
    await joinRoom(bob.page, roomName, 'bob', 'b')
    await expectCatalogStatus(bob.page.page, 'alice', 'subscribed', 60_000)

    // Act
    await subscribeMedia(bob.page.page, 'alice')

    // Assert: the next periodic keyframe is up to 18 s away
    const video = getMemberVideo(bob.page.page, 'alice')
    await expect
      .poll(() => video.evaluate((el) => (el as HTMLVideoElement).readyState), { timeout: 5_000 })
      .toBeGreaterThanOrEqual(2)
    await expectInterFramesDecoded(video)
  } finally {
    await alice.context.close()
    await bob.context.close()
  }
})

// NaN while the stats line shows no delays yet, so a poll on them keeps waiting.
async function arrivalDelaysMs(stats: import('@playwright/test').Locator): Promise<{ audio: number; video: number }> {
  const audio = await stats.getAttribute('data-arrival-delay-audio-ms')
  const video = await stats.getAttribute('data-arrival-delay-video-ms')
  return { audio: Number(audio ?? Number.NaN), video: Number(video ?? Number.NaN) }
}

test('a camera whose first frame comes seconds after it is turned on stays in step with the audio', async ({
  browser
}) => {
  // Arrange: alice's camera sends no frame for 2.4 s after it is turned on
  const alice = await arrangeMeetingClient(browser, { cameraWarmupMs: 2_400 })
  const bob = await arrangeMeetingClient(browser)

  try {
    const roomName = `e2e-camera-warmup-${Date.now()}`
    await joinRoom(alice.page, roomName, 'alice', 'a')
    await joinRoom(bob.page, roomName, 'bob', 'a')

    // Act
    await enableMedia(alice.page)
    await subscribeAndExpectMedia(bob.page.page, 'alice')

    // Assert: alice's video arrives at bob as far behind its capture as her audio does
    const stats = getMemberStats(bob.page.page, 'alice')
    await expect
      .poll(
        async () => {
          const { audio, video } = await arrivalDelaysMs(stats)
          return Math.abs(audio - video)
        },
        { timeout: 30_000 }
      )
      .toBeLessThan(300)
  } finally {
    await alice.context.close()
    await bob.context.close()
  }
})

test('unmuting a member microphone keeps their picture on the viewer page', async ({ browser }) => {
  // Arrange: alice plays bob's video and audio, then bob turns his microphone off
  const alice = await arrangeMeetingClient(browser)
  const bob = await arrangeMeetingClient(browser)

  try {
    const roomName = `e2e-unmute-picture-${Date.now()}`
    await joinRoom(alice.page, roomName, 'alice', 'a')
    await joinRoom(bob.page, roomName, 'bob', 'a')
    await enableMedia(bob.page)
    await subscribeAndExpectMedia(alice.page.page, 'bob')
    await bob.page.toggleMicrophoneButton.click()
    await expect(alice.page.page.getByTestId('member-chip-bob')).not.toHaveAttribute(
      'data-audio-status',
      'subscribed',
      {
        timeout: 15_000
      }
    )
    const bobVideo = getMemberVideo(alice.page.page, 'bob')
    await bobVideo.evaluate((element) => {
      const video = element as HTMLVideoElement & { emptySamples?: number }
      video.emptySamples = 0
      setInterval(() => {
        if (!video.srcObject || video.readyState < HTMLMediaElement.HAVE_CURRENT_DATA) {
          video.emptySamples! += 1
        }
      }, 50)
    })

    // Act
    await bob.page.toggleMicrophoneButton.click()
    await expectTrackStatus(alice.page.page, 'audio', 'bob', 'subscribed', 30_000)
    const framesAtUnmute = await bobVideo.evaluate(
      (element) => (element as HTMLVideoElement).getVideoPlaybackQuality().totalVideoFrames
    )
    // 2 s of bob's 15 fps camera, which spans the audio joining the picture
    await expect
      .poll(
        async () =>
          bobVideo.evaluate((element) => (element as HTMLVideoElement).getVideoPlaybackQuality().totalVideoFrames),
        { timeout: 15_000 }
      )
      .toBeGreaterThanOrEqual(framesAtUnmute + 30)

    // Assert: the picture never went blank while bob's audio joined it
    expect(
      await bobVideo.evaluate((element) => (element as HTMLVideoElement & { emptySamples: number }).emptySamples)
    ).toBe(0)
  } finally {
    await alice.context.close()
    await bob.context.close()
  }
})

test('applying new audio processing recaptures a running microphone without dropping its track', async ({
  browser
}) => {
  // Arrange: bob's page records every microphone it captures; alice watches bob's audio status
  const { alice, bob } = await arrangeRecaptureMeeting(browser, 'e2e-audio-constraints', 'audio')

  try {
    // Act
    await bob.page.page.getByTestId('microphone-options-button').click()
    await bob.page.page.getByRole('menuitem', { name: '設定' }).click()
    await bob.page.page.getByRole('checkbox', { name: 'エコーキャンセル', exact: true }).uncheck()
    await bob.page.page.getByRole('button', { name: '適用' }).click()

    // Assert: the old microphone is released and alice never sees bob's audio leave subscribed
    await expect
      .poll(() => readCapturedTracks(bob.page.page), { timeout: 15_000 })
      .toMatchObject([
        { live: false, settings: { echoCancellation: true } },
        { live: true, settings: { echoCancellation: false } }
      ])
    await expect(bob.page.toggleMicrophoneButton).toHaveAccessibleName('マイクをオフ')
    await expectTrackStatus(alice.page.page, 'audio', 'bob', 'subscribed')
    const statuses = await readBobRecapturedStatuses(alice.page.page)
    expect(statuses.filter((status) => status !== 'subscribed')).toEqual([])
  } finally {
    await alice.context.close()
    await bob.context.close()
  }
})

test('applying capture settings leaves a camera that was turned off off', async ({ browser }) => {
  // Arrange: bob turns his camera off while his microphone keeps running
  const { alice, bob } = await arrangeRecaptureMeeting(browser, 'e2e-apply-camera-off', 'audio')

  try {
    await bob.page.toggleCameraButton.click()
    await expect(bob.page.toggleCameraButton).toHaveAccessibleName('カメラをオン')

    // Act
    await bob.page.page.getByTestId('microphone-options-button').click()
    await bob.page.page.getByRole('menuitem', { name: '設定' }).click()
    await bob.page.page.getByRole('checkbox', { name: 'エコーキャンセル', exact: true }).uncheck()
    await bob.page.page.getByRole('button', { name: '適用' }).click()

    // Assert: only the microphone is recaptured; the camera stays off
    await expect
      .poll(() => readCapturedTracks(bob.page.page), { timeout: 15_000 })
      .toMatchObject([{ live: false }, { live: true, settings: { echoCancellation: false } }])
    await expect(bob.page.toggleCameraButton).toHaveAccessibleName('カメラをオン')
  } finally {
    await alice.context.close()
    await bob.context.close()
  }
})

test('switching the microphone device recaptures it without dropping its track', async ({ browser }) => {
  // Arrange: bob's page records every microphone it captures; alice watches bob's audio status
  const { alice, bob } = await arrangeRecaptureMeeting(browser, 'e2e-audio-device-switch', 'audio')

  try {
    // Act
    await bob.page.page.getByTestId('microphone-options-button').click()
    const otherDevice = bob.page.page.getByRole('menuitemradio', { checked: false }).first()
    await expect(otherDevice).toBeVisible()
    const deviceLabel = await otherDevice.innerText()
    await otherDevice.click()

    // Assert: the old microphone is released, the new one is live on the chosen device, and alice never sees bob's audio leave subscribed
    await expect
      .poll(() => readCapturedTracks(bob.page.page), { timeout: 15_000 })
      .toMatchObject([{ live: false }, { live: true, label: deviceLabel }])
    const [previousMicrophone] = await readCapturedTracks(bob.page.page)
    expect(previousMicrophone.label).not.toBe(deviceLabel)
    await expect(bob.page.toggleMicrophoneButton).toHaveAccessibleName('マイクをオフ')
    await expectTrackStatus(alice.page.page, 'audio', 'bob', 'subscribed')
    const statuses = await readBobRecapturedStatuses(alice.page.page)
    expect(statuses.filter((status) => status !== 'subscribed')).toEqual([])
  } finally {
    await alice.context.close()
    await bob.context.close()
  }
})

test('applying new camera capture settings applies them to the running camera without dropping its track', async ({
  browser
}) => {
  // Arrange: bob's page records every camera it captures; alice plays bob's video
  const { alice, bob } = await arrangeRecaptureMeeting(browser, 'e2e-video-constraints', 'video')

  try {
    // Act
    await bob.page.page.getByTestId('camera-options-button').click()
    await bob.page.page.getByRole('menuitem', { name: '設定' }).click()
    await bob.page.page.getByLabel('解像度プリセット').selectOption('144p')
    await bob.page.page.getByRole('button', { name: '適用' }).click()

    // Assert: the running camera keeps its track with the new resolution, and alice keeps decoding bob's video without it leaving subscribed
    await expect
      .poll(() => readCapturedTracks(bob.page.page), { timeout: 15_000 })
      .toMatchObject([{ live: true, settings: { width: 256, height: 144 } }])
    await expect(bob.page.toggleCameraButton).toHaveAccessibleName('カメラをオフ')
    await expectTrackStatus(alice.page.page, 'video', 'bob', 'subscribed')
    await expectInterFramesDecoded(getMemberVideo(alice.page.page, 'bob'))
    const statuses = await readBobRecapturedStatuses(alice.page.page)
    expect(statuses.filter((status) => status !== 'subscribed')).toEqual([])
  } finally {
    await alice.context.close()
    await bob.context.close()
  }
})

test('leave and rejoin with same memberName succeeds without stale-member failure', async ({ browser }) => {
  // Arrange
  const client1 = await arrangeMeetingClient(browser)
  const client2 = await arrangeMeetingClient(browser)

  try {
    const roomName = `e2e-rejoin-${Date.now()}`

    // Act
    await joinRoom(client1.page, roomName, 'alice', 'a')
    await enableMedia(client1.page)
    await joinRoom(client2.page, roomName, 'bob', 'a')
    await enableMedia(client2.page)

    // Assert
    await expectCatalogSubscribed(client1.page.page, 'bob')
    await expectCatalogSubscribed(client2.page.page, 'alice')

    // Act / Assert
    await subscribeMedia(client2.page.page, 'alice')
    await expectVideoPlaying(getMemberVideo(client2.page.page, 'alice'))

    // Act
    await client2.page.leaveButton.click()
    // Assert
    await expect(client2.page.roomName).not.toBeVisible({ timeout: 15_000 })
    await expect(getMemberCard(client1.page.page, 'bob')).not.toBeVisible({ timeout: 15_000 })

    // Act
    await joinRoom(client2.page, roomName, 'bob', 'a')
    await enableMedia(client2.page)
    // Assert
    await expect(client2.page.roomName).toHaveText(roomName)
    await expectCatalogSubscribed(client1.page.page, 'bob')
    await expectCatalogSubscribed(client2.page.page, 'alice')
    await subscribeAndExpectMedia(client2.page.page, 'alice')
    await subscribeAndExpectMedia(client1.page.page, 'bob')
  } finally {
    await client1.context.close()
    await client2.context.close()
  }
})

test('three clients in the same room all see each other and receive video+audio', async ({ browser }) => {
  await expectTrioExchangesMedia(browser, 'e2e-trio', 'b')
})

test('repeated leave and rejoin keeps reconnecting with the same memberName', async ({ browser }) => {
  // Arrange
  const alice = await arrangeMeetingClient(browser)
  const bob = await arrangeMeetingClient(browser)

  try {
    const roomName = `e2e-rejoin-loop-${Date.now()}`

    // Act
    await joinRoom(alice.page, roomName, 'alice', 'a')
    await enableMedia(alice.page)
    await joinRoom(bob.page, roomName, 'bob', 'a')
    await enableMedia(bob.page)
    // Assert
    await expectCatalogSubscribed(alice.page.page, 'bob')
    await expectCatalogSubscribed(bob.page.page, 'alice')

    for (let attempt = 1; attempt <= 3; attempt++) {
      // Act
      await bob.page.leaveButton.click()
      // Assert
      await expect(bob.page.roomName).not.toBeVisible({ timeout: 15_000 })
      await expect(getMemberCard(alice.page.page, 'bob')).not.toBeVisible({ timeout: 15_000 })

      // Act
      await joinRoom(bob.page, roomName, 'bob', 'a')
      await enableMedia(bob.page)
      // Assert
      await expect(bob.page.roomName).toHaveText(roomName)
      await expectCatalogSubscribed(alice.page.page, 'bob')
      await expectCatalogSubscribed(bob.page.page, 'alice')
      await subscribeAndExpectMedia(bob.page.page, 'alice')
      await subscribeAndExpectMedia(alice.page.page, 'bob')
    }
  } finally {
    await alice.context.close()
    await bob.context.close()
  }
})

test('a viewer switches a member camera between renditions on the same picture', async ({ browser }) => {
  // Arrange: alice publishes a 160x90 and a 106x60 rendition of one codec; bob plays the first
  const params = { e2eVideoCodec: 'avc1.42001F', e2eVideoLowHeight: '60' }
  const alice = await arrangeMeetingClient(browser, { params })
  const bob = await arrangeMeetingClient(browser, { params })

  try {
    const roomName = `e2e-switch-${Date.now()}`
    await joinRoom(alice.page, roomName, 'alice', 'a')
    await enableMedia(alice.page)
    await joinRoom(bob.page, roomName, 'bob', 'a')
    await expectCatalogSubscribed(bob.page.page, 'alice')
    await subscribeMedia(bob.page.page, 'alice')
    const video = getMemberVideo(bob.page.page, 'alice')
    await expectVideoPlaying(video)
    await expect.poll(async () => videoWidth(video), { timeout: 30_000 }).toBe(160)
    await video.evaluate((element) => {
      element.dataset.beforeSwitch = 'true'
    })

    // Act
    await openMemberDetails(bob.page.page, 'alice')
    await getTrackSelect(bob.page.page, 'video', 'alice').selectOption('camera_low')

    // Assert: the same picture element plays the lower rendition, so the pipeline was kept
    await expect.poll(async () => videoWidth(video), { timeout: 30_000 }).toBe(106)
    await expect(video).toHaveAttribute('data-before-switch', 'true')
    await expectTrackStatus(bob.page.page, 'video', 'alice', 'subscribed')
    await expectInterFramesDecoded(video)

    // Act
    await getTrackSelect(bob.page.page, 'video', 'alice').selectOption('@auto')

    // Assert: the tile is taller than 90 px and delivery keeps up, so Auto steps back up after its calm spell
    await expect.poll(async () => videoWidth(video), { timeout: 45_000 }).toBe(160)
    await expect(video).toHaveAttribute('data-before-switch', 'true')
  } finally {
    await alice.context.close()
    await bob.context.close()
  }
})

// bob publishes 640x360 and 320x180, a filmstrip tile is 126 px tall, and carol speaks so she takes the focus;
// alice plays bob in the gallery at 640x360. VP8 starts a group only every 30 s or on request, while the H.264
// encoder of the test browser starts one every few seconds on its own.
async function arrangeTileSizeRoom(browser: Browser, roomPrefix: string) {
  const params = {
    e2eVideoCodec: 'vp8',
    e2eVideoWidth: '640',
    e2eVideoHeight: '360',
    e2eVideoLowHeight: '180',
    e2eVideoBitrate: '300000'
  }
  const alice = await arrangeMeetingClient(browser, { params })
  const bob = await arrangeMeetingClient(browser, { params })
  const carol = await arrangeMeetingClient(browser, { params })
  const close = async () => {
    await alice.context.close()
    await bob.context.close()
    await carol.context.close()
  }
  try {
    const roomName = `${roomPrefix}-${Date.now()}`
    await joinRoom(alice.page, roomName, 'alice', 'a')
    await joinRoom(bob.page, roomName, 'bob', 'a')
    await enableMedia(bob.page)
    await bob.page.toggleMicrophoneButton.click()
    await joinRoom(carol.page, roomName, 'carol', 'a')
    await enableMedia(carol.page)
    const bobVideo = getMemberVideo(alice.page.page, 'bob')
    await expect.poll(async () => videoWidth(bobVideo), { timeout: 30_000 }).toBe(640)
    await expect(alice.page.page.getByTestId('member-chip-carol')).toHaveClass(/ring-success/, { timeout: 20_000 })
    return { viewer: alice.page.page, bobVideo, close }
  } catch (error) {
    await close()
    throw error
  }
}

test('Auto follows the size of a member tile when the view changes', async ({ browser }) => {
  // Arrange
  const { viewer, bobVideo, close } = await arrangeTileSizeRoom(browser, 'e2e-tile-size')

  try {
    // Act
    await viewer.getByTestId('stage-view-button').click()

    // Assert: bob's filmstrip tile is shorter than 180 px, so Auto drops him to 320x180
    await expect.poll(async () => videoWidth(bobVideo), { timeout: 20_000 }).toBe(320)

    // Act
    await viewer.getByTestId('stage-view-button').click()

    // Assert: the gallery tile raises the ceiling and Auto takes it without the calm spell of a network step up
    await expect.poll(async () => videoWidth(bobVideo), { timeout: 8_000 }).toBe(640)
  } finally {
    await close()
  }
})

test('Auto follows a tile resized long after its last switch, though the publisher keyframes every 30 seconds', async ({
  browser
}) => {
  // Arrange: bob drops to 320x180, then plays past the up to 11 s of new-group requests that switch sends, so his next group comes only with the 30 s keyframe
  const { viewer, bobVideo, close } = await arrangeTileSizeRoom(browser, 'e2e-tile-size-later')

  try {
    await viewer.getByTestId('stage-view-button').click()
    await expect.poll(async () => videoWidth(bobVideo), { timeout: 20_000 }).toBe(320)
    await viewer.waitForTimeout(12_000)

    // Act
    await viewer.getByTestId('stage-view-button').click()

    // Assert: Auto takes 640x360 though the switch to 320x180 has not retired the outgoing rendition
    await expect.poll(async () => videoWidth(bobVideo), { timeout: 8_000 }).toBe(640)

    // Act
    await viewer.getByTestId('stage-view-button').click()

    // Assert: Auto drops to 320x180 while the switch to 640x360 still waits to retire 320x180
    await expect.poll(async () => videoWidth(bobVideo), { timeout: 8_000 }).toBe(320)
  } finally {
    await close()
  }
})

test('a member who starts the camera into a filmstrip tile plays on the low rendition from the first frame', async ({
  browser
}) => {
  // Arrange: carol speaks so she takes the focus, and alice watches in the stage view, where bob will get a 126 px filmstrip tile
  const params = {
    e2eVideoCodec: 'vp8',
    e2eVideoWidth: '640',
    e2eVideoHeight: '360',
    e2eVideoLowHeight: '180',
    e2eVideoBitrate: '300000'
  }
  const alice = await arrangeMeetingClient(browser, { params })
  const bob = await arrangeMeetingClient(browser, { params })
  const carol = await arrangeMeetingClient(browser, { params })
  try {
    const roomName = `e2e-filmstrip-start-${Date.now()}`
    await joinRoom(alice.page, roomName, 'alice', 'a')
    await joinRoom(carol.page, roomName, 'carol', 'a')
    await enableMedia(carol.page)
    await expect(alice.page.page.getByTestId('member-chip-carol')).toHaveClass(/ring-success/, { timeout: 20_000 })
    await alice.page.page.getByTestId('stage-view-button').click()
    await joinRoom(bob.page, roomName, 'bob', 'a')
    const widths = await recordVideoWidths(alice.page.page, 'bob')

    // Act
    await enableMedia(bob.page)
    await bob.page.toggleMicrophoneButton.click()

    // Assert
    await expect.poll(widths, { timeout: 30_000 }).toContain(320)
    expect(await widths()).toEqual([320])
  } finally {
    await alice.context.close()
    await bob.context.close()
    await carol.context.close()
  }
})

// Records each change of a member's decoded video width, sampled every 20 ms; the returned function reads the changes so far.
async function recordVideoWidths(viewer: Page, memberName: string): Promise<() => Promise<number[]>> {
  const key = `videoWidths-${memberName}`
  await viewer.evaluate(
    ({ key, selector }) => {
      const widths: number[] = []
      Reflect.set(window, key, widths)
      setInterval(() => {
        const width = document.querySelector<HTMLVideoElement>(selector)?.videoWidth ?? 0
        if (width > 0 && widths.at(-1) !== width) {
          widths.push(width)
        }
      }, 20)
    },
    { key, selector: `[data-testid="member-card-${memberName}"] [data-testid="live-player-video"]` }
  )
  return () => viewer.evaluate((key) => Reflect.get(window, key) as number[], key)
}

test('closing the filmstrip unsubscribes the video of the members it hid', async ({ browser }) => {
  // Arrange: carol turns her microphone off, so alice's speaker view focuses bob
  const alice = await arrangeMeetingClient(browser)
  const bob = await arrangeMeetingClient(browser)
  const carol = await arrangeMeetingClient(browser)

  try {
    const roomName = `e2e-filmstrip-${Date.now()}`
    await joinRoom(alice.page, roomName, 'alice', 'a')
    await joinRoom(bob.page, roomName, 'bob', 'a')
    await enableMedia(bob.page)
    await joinRoom(carol.page, roomName, 'carol', 'a')
    await enableMedia(carol.page)
    await carol.page.toggleMicrophoneButton.click()
    await subscribeMedia(alice.page.page, 'bob')
    await expectTrackStatus(alice.page.page, 'video', 'carol', 'subscribed', 60_000)
    // Assert: the beeps of bob's fake microphone carry voice activity in their LOC Audio Level
    await expect(alice.page.page.getByTestId('member-chip-bob')).toHaveClass(/ring-success/, { timeout: 20_000 })
    await alice.page.page.getByTestId('stage-view-button').click()

    // Act
    await alice.page.page.getByTestId('filmstrip-button').click()

    // Assert: only the focused speaker's video is still received, and his audio with it
    await expectTrackStatus(alice.page.page, 'video', 'carol', 'not-subscribed')
    await expectTrackStatus(alice.page.page, 'video', 'bob', 'subscribed')
    await expectTrackStatus(alice.page.page, 'audio', 'bob', 'subscribed')

    // Act
    await alice.page.page.getByTestId('filmstrip-button').click()

    // Assert
    await expectTrackStatus(alice.page.page, 'video', 'carol', 'subscribed', 60_000)
  } finally {
    await alice.context.close()
    await bob.context.close()
    await carol.context.close()
  }
})

test('the camera and screen share buttons follow the streams as each is turned off and on again', async ({
  browser
}) => {
  // Arrange
  const alice = await arrangeMeetingClient(browser)

  try {
    await joinRoom(alice.page, `e2e-toggle-media-${Date.now()}`, 'alice', 'a')
    const { toggleCameraButton, screenShareButton } = alice.page
    await enableMedia(alice.page)
    await startScreenShare(alice.page)

    // Act / Assert: each turns off without the other
    await toggleCameraButton.click()
    await expect(toggleCameraButton).toHaveAccessibleName('カメラをオン')
    await expect(screenShareButton).toHaveAccessibleName('画面共有を停止')
    await screenShareButton.click()
    await expect(screenShareButton).toHaveAccessibleName('画面共有を開始')

    // Act / Assert: both start again
    await toggleCameraButton.click()
    await expect(toggleCameraButton).toHaveAccessibleName('カメラをオフ')
    await startScreenShare(alice.page)
  } finally {
    await alice.context.close()
  }
})

test('a viewer decodes a shared tab at the aspect ratio it was captured at', async ({ browser }) => {
  // Arrange: alice's camera keeps the tab repainting, so the tab capture keeps sending frames
  const alice = await arrangeMeetingClient(browser, { viewport: SHARED_TAB_VIEWPORT })
  const bob = await arrangeMeetingClient(browser)

  try {
    const roomName = `e2e-screen-share-${Date.now()}`
    await joinRoom(alice.page, roomName, 'alice', 'a')
    await enableMedia(alice.page)
    await joinRoom(bob.page, roomName, 'bob', 'a')
    await expectCatalogSubscribed(bob.page.page, 'alice')

    // Act
    await startScreenShare(alice.page)

    // Assert: bob subscribes to the share without a click and plays it
    await expectTrackStatus(bob.page.page, 'screenshare', 'alice', 'subscribed', 60_000)
    const shared = getMemberScreenShareVideo(bob.page.page, 'alice')
    await expectVideoPlaying(shared)
    const captured = getLocalScreenShareVideo(alice.page.page)
    await expect.poll(async () => videoAspectRatio(captured)).toBeCloseTo(4 / 3, 2)
    expect(await videoAspectRatio(shared)).toBeCloseTo(await videoAspectRatio(captured), 2)
  } finally {
    await alice.context.close()
    await bob.context.close()
  }
})

test('a viewer draws a still screen share from the one keyframe it is sent', async ({ browser }) => {
  // Arrange: without a camera alice's tab does not repaint, so the capture sends a frame only when the encoder starts
  const alice = await arrangeMeetingClient(browser)
  const bob = await arrangeMeetingClient(browser)

  try {
    const roomName = `e2e-still-screen-share-${Date.now()}`
    await joinRoom(alice.page, roomName, 'alice', 'a')
    await enableMedia(alice.page, { camera: false })
    await startScreenShare(alice.page)

    // Act
    await joinRoom(bob.page, roomName, 'bob', 'a')
    await expectTrackStatus(bob.page.page, 'screenshare', 'alice', 'subscribed', 60_000)

    // Assert
    const shared = getMemberScreenShareVideo(bob.page.page, 'alice')
    await expect
      .poll(async () => shared.evaluate((el) => (el as HTMLVideoElement).readyState), { timeout: 5_000 })
      .toBeGreaterThanOrEqual(2)
  } finally {
    await alice.context.close()
    await bob.context.close()
  }
})

test('a viewer who joins a still screen share later draws it from the relay cache', async ({ browser }) => {
  // Arrange: relay a already receives alice's still share for bob, so carol's SUBSCRIBE does not reach alice
  const alice = await arrangeMeetingClient(browser)
  const bob = await arrangeMeetingClient(browser)
  const carol = await arrangeMeetingClient(browser)

  try {
    const roomName = `e2e-still-screen-share-join-${Date.now()}`
    await joinRoom(alice.page, roomName, 'alice', 'a')
    await enableMedia(alice.page, { camera: false })
    await startScreenShare(alice.page)
    await joinRoom(bob.page, roomName, 'bob', 'a')
    await expectTrackStatus(bob.page.page, 'screenshare', 'alice', 'subscribed', 60_000)
    await expect
      .poll(async () =>
        getMemberScreenShareVideo(bob.page.page, 'alice').evaluate((el) => (el as HTMLVideoElement).readyState)
      )
      .toBeGreaterThanOrEqual(2)

    // Act
    await joinRoom(carol.page, roomName, 'carol', 'a')
    await expectTrackStatus(carol.page.page, 'screenshare', 'alice', 'subscribed', 60_000)

    // Assert: the next keyframe of a still screen would never come
    const shared = getMemberScreenShareVideo(carol.page.page, 'alice')
    await expect
      .poll(async () => shared.evaluate((el) => (el as HTMLVideoElement).readyState), { timeout: 2_000 })
      .toBeGreaterThanOrEqual(2)
  } finally {
    await alice.context.close()
    await bob.context.close()
    await carol.context.close()
  }
})

test('a viewer shows the pub to sub delay of a member who only has the microphone on', async ({ browser }) => {
  // Arrange
  const alice = await arrangeMeetingClient(browser)
  const bob = await arrangeMeetingClient(browser)

  try {
    const roomName = `e2e-audio-only-${Date.now()}`
    await joinRoom(alice.page, roomName, 'alice', 'a')
    await enableMedia(alice.page, { camera: false })

    // Act
    await joinRoom(bob.page, roomName, 'bob', 'a')

    // Assert: without video, the delay comes from the audio track
    await expectTrackStatus(bob.page.page, 'audio', 'alice', 'subscribed', 60_000)
    await expect(getMemberStats(bob.page.page, 'alice')).toHaveAttribute('data-viewer-delay-ms', /\d/, {
      timeout: 30_000
    })
  } finally {
    await alice.context.close()
    await bob.context.close()
  }
})

/** The capture time in ms of the member's sound the viewer plays now; NaN while none plays. */
async function heardAudioCaptureMs(viewer: Page, memberName: string): Promise<number> {
  return Number((await getMemberStats(viewer, memberName).getAttribute('data-audio-capture-ms')) ?? Number.NaN)
}

test('a viewer hears a member who joined with datagram audio', async ({ browser }) => {
  // Arrange: alice ticks datagram audio on the join form
  const alice = await arrangeMeetingClient(browser)
  const bob = await arrangeMeetingClient(browser)

  try {
    const roomName = `e2e-audio-datagram-${Date.now()}`
    await joinRoom(alice.page, roomName, 'alice', 'a', { audioDatagram: true })
    await enableMedia(alice.page)

    // Act
    await joinRoom(bob.page, roomName, 'bob', 'b')
    await subscribeMedia(bob.page.page, 'alice')
    await openMemberDetails(bob.page.page, 'alice')

    // Assert: alice's catalog marks her audio as datagrams, and the sound bob plays moves on
    await expect(getTrackSelect(bob.page.page, 'audio', 'alice').locator('option:checked')).toContainText('datagram')
    await expectAudioPlaying(getMemberStats(bob.page.page, 'alice'))
    await expect.poll(() => heardAudioCaptureMs(bob.page.page, 'alice'), { timeout: 30_000 }).toBeGreaterThan(0)
    const heardMs = await heardAudioCaptureMs(bob.page.page, 'alice')
    await expect
      .poll(() => heardAudioCaptureMs(bob.page.page, 'alice'), { timeout: 30_000 })
      .toBeGreaterThan(heardMs + 1_000)
  } finally {
    await alice.context.close()
    await bob.context.close()
  }
})

/// The room noise of a quiet microphone, about -84 dBov: far below speech, yet costing as much to send.
const ROOM_NOISE_AMPLITUDE = 1e-4
/// The rumble of a fan next to the microphone, about -28 dBov: white noise through a low-pass of
/// this smoothing, which RNNoise nearly always takes out within seconds. Of white noise, or of a
/// rumble with much more treble, more random buffers keep a good part for half a minute.
const FAN_NOISE_AMPLITUDE = 0.43
const FAN_NOISE_SMOOTHING = 0.05
/// Half the fan's level of about 0.04: it tells whether RNNoise runs, not how well it works, which
/// the tests of `crates/noise-suppressor` check.
const HALF_FAN_LEVEL = 0.02
/// Half the level `speakIntoMicrophone` is heard at, about 0.07 as long as RNNoise keeps it.
const HALF_SPEECH_LEVEL = 0.035

interface FakeMicrophone {
  context: AudioContext
  destination: MediaStreamAudioDestinationNode
  noise: AudioBufferSourceNode
}

/// `smoothing` of 1 leaves the noise white.
async function replaceMicrophoneWithNoise(page: Page, amplitude: number, smoothing = 1): Promise<void> {
  await page.evaluate(
    ({ amplitude, smoothing }) => {
      const target = window as unknown as { fakeMicrophones: FakeMicrophone[] }
      target.fakeMicrophones = []
      navigator.mediaDevices.getUserMedia = async () => {
        const context = new AudioContext({ sampleRate: 48_000 })
        const buffer = context.createBuffer(1, 48_000, 48_000)
        const samples = buffer.getChannelData(0)
        let sample = 0
        for (let i = 0; i < samples.length; i++) {
          sample += smoothing * ((Math.random() * 2 - 1) * amplitude - sample)
          samples[i] = sample
        }
        const noise = new AudioBufferSourceNode(context, { buffer, loop: true })
        const destination = context.createMediaStreamDestination()
        noise.connect(destination)
        noise.start()
        target.fakeMicrophones.push({ context, destination, noise })
        return destination.stream
      }
    },
    { amplitude, smoothing }
  )
}

/// Replaces the noise of the fake microphone, on the tracks the page already reads, with what
/// RNNoise takes for speech: five vowels in turn, each a pulse train at the pitch of a voice through
/// the vowel's three formants.
async function speakIntoMicrophone(page: Page): Promise<void> {
  await page.evaluate(() => {
    const vowels = [
      [730, 1090, 2440],
      [270, 2290, 3010],
      [300, 870, 2240],
      [530, 1840, 2480],
      [570, 840, 2410]
    ]
    const bandwidths = [80, 90, 120]
    const rate = 48_000
    const vowelLength = 0.4 * rate
    const samples = new Float32Array(vowels.length * vowelLength)
    const delayed = bandwidths.map(() => [0, 0])
    let phase = 0
    for (let i = 0; i < samples.length; i++) {
      // The pitch wavers by 5 % once a second, as a voice's does.
      phase += (130 * (1 + 0.05 * Math.sin((2 * Math.PI * i) / rate))) / rate
      let sample = phase >= 1 ? 1 : 0
      phase %= 1
      vowels[Math.floor(i / vowelLength)].forEach((formant, k) => {
        const radius = Math.exp((-Math.PI * bandwidths[k]) / rate)
        const a1 = 2 * radius * Math.cos((2 * Math.PI * formant) / rate)
        const a2 = -radius * radius
        sample = (1 - a1 - a2) * sample + a1 * delayed[k][0] + a2 * delayed[k][1]
        delayed[k] = [sample, delayed[k][0]]
      })
      const position = (i % vowelLength) / vowelLength
      samples[i] = position < 0.8 ? sample * Math.sin((Math.PI * position) / 0.8) : 0
    }
    const rms = Math.sqrt(samples.reduce((sum, sample) => sum + sample * sample, 0) / samples.length)

    const { fakeMicrophones } = window as unknown as { fakeMicrophones: FakeMicrophone[] }
    for (const { context, destination, noise } of fakeMicrophones) {
      const buffer = context.createBuffer(1, samples.length, rate)
      buffer.copyToChannel(
        samples.map((sample) => (sample * 0.1) / rms),
        0
      )
      noise.stop()
      const speech = new AudioBufferSourceNode(context, { buffer, loop: true })
      speech.connect(destination)
      speech.start()
    }
  })
}

test('a quiet microphone sends next to nothing unless its member turned that off on the join form', async ({
  browser
}) => {
  // Arrange: alice joins with the form as it comes, carol unticks the box
  const alice = await arrangeMeetingClient(browser)
  const carol = await arrangeMeetingClient(browser)
  const bob = await arrangeMeetingClient(browser)

  try {
    await expect(alice.page.skipSilenceCheckbox).toBeChecked()
    const roomName = `e2e-skip-silence-${Date.now()}`
    await joinRoom(alice.page, roomName, 'alice', 'a')
    await joinRoom(carol.page, roomName, 'carol', 'a', { skipSilence: false })
    for (const { page } of [alice, carol]) {
      await replaceMicrophoneWithNoise(page.page, ROOM_NOISE_AMPLITUDE)
      await enableMedia(page, { camera: false })
    }

    // Act
    await joinRoom(bob.page, roomName, 'bob', 'b')

    // Assert: bob receives both microphones, and only carol's costs bandwidth. The capture time of
    // alice's sound stops a second after the last packet of her silence, as if she had left.
    const audioKbps = async (name: string) =>
      Number((await getMemberStats(bob.page.page, name).getAttribute('data-audio-kbps')) ?? Number.NaN)
    await expect.poll(() => audioKbps('carol'), { timeout: 30_000 }).toBeGreaterThan(10)
    await expectTrackStatus(bob.page.page, 'audio', 'alice', 'subscribed', 30_000)
    const aliceCaptureMs = async () =>
      Number((await getMemberStats(bob.page.page, 'alice').getAttribute('data-audio-capture-ms')) ?? Number.NaN)
    await expect.poll(aliceCaptureMs, { timeout: 30_000 }).toBeGreaterThan(0)
    const firstCaptureMs = await aliceCaptureMs()
    const aliceKbps: number[] = []
    await expect
      .poll(
        async () => {
          aliceKbps.push(await audioKbps('alice'))
          return aliceCaptureMs()
        },
        { timeout: 30_000 }
      )
      .toBeGreaterThan(firstCaptureMs + 3_000)
    expect(Math.max(...aliceKbps), `alice's audio ${aliceKbps.join(', ')} kbps`).toBeLessThanOrEqual(1)
  } finally {
    await Promise.all([alice, carol, bob].map(({ context }) => context.close()))
  }
})

// Serialized into the page, so nothing outside its body is in scope.
function recordPlayedLevels(): void {
  const page = window as unknown as { playedLevels: number[] }
  page.playedLevels = []
  const start = AudioBufferSourceNode.prototype.start
  AudioBufferSourceNode.prototype.start = function (...args: Parameters<typeof start>) {
    const samples = this.buffer?.getChannelData(0)
    if (samples) {
      page.playedLevels.push(Math.sqrt(samples.reduce((sum, sample) => sum + sample * sample, 0) / samples.length))
    }
    start.apply(this, args)
  }
}

/// The mean RMS of the last 50 pieces of sound the page scheduled to play, about a second.
function playedLevel(page: Page): Promise<number> {
  return page.evaluate(() => {
    const levels = (window as unknown as { playedLevels: number[] }).playedLevels.slice(-50)
    return levels.length === 50 ? levels.reduce((sum, level) => sum + level, 0) / levels.length : Number.NaN
  })
}

// Serialized into the page, so nothing outside its body is in scope.
function countProcessorErrors(): void {
  const page = window as unknown as { processorErrors: number }
  page.processorErrors = 0
  window.AudioWorkletNode = class extends AudioWorkletNode {
    constructor(...args: ConstructorParameters<typeof AudioWorkletNode>) {
      super(...args)
      this.addEventListener('processorerror', () => page.processorErrors++)
    }
  }
}

test('the meeting runs RNNoise on the microphone while it is ticked', async ({ browser }) => {
  // Arrange: alice's microphone picks up a fan, which she sends even where it is quiet
  const alice = await arrangeMeetingClient(browser)
  const bob = await arrangeMeetingClient(browser)

  try {
    const roomName = `e2e-rnnoise-${Date.now()}`
    await joinRoom(alice.page, roomName, 'alice', 'a', { skipSilence: false })
    await alice.page.page.evaluate(countProcessorErrors)
    await replaceMicrophoneWithNoise(alice.page.page, FAN_NOISE_AMPLITUDE, FAN_NOISE_SMOOTHING)
    await enableMedia(alice.page, { camera: false })
    await bob.page.page.evaluate(recordPlayedLevels)
    await joinRoom(bob.page, roomName, 'bob', 'b')
    await expectTrackStatus(bob.page.page, 'audio', 'alice', 'subscribed', 60_000)
    const heard = () => playedLevel(bob.page.page)
    const rnnoiseCheckbox = alice.page.page.getByTestId('meeting-rnnoise-checkbox')

    // Assert: the meeting starts with RNNoise on, and bob hears less of the fan
    await expect.poll(heard, { timeout: 30_000 }).toBeLessThan(HALF_FAN_LEVEL)

    // Act / Assert: without RNNoise bob hears the fan
    await alice.page.page.getByTestId('microphone-options-button').click()
    await alice.page.page.getByRole('menuitem', { name: '設定' }).click()
    await expect(rnnoiseCheckbox).toBeChecked()
    await rnnoiseCheckbox.uncheck()
    await expect.poll(heard, { timeout: 30_000 }).toBeGreaterThan(HALF_FAN_LEVEL)

    // Act / Assert: with RNNoise ticked again bob hears less of the fan
    await rnnoiseCheckbox.check()
    await expect.poll(heard, { timeout: 30_000 }).toBeLessThan(HALF_FAN_LEVEL)

    // Act / Assert: bob hears alice speak through RNNoise
    await speakIntoMicrophone(alice.page.page)
    await expect.poll(heard, { timeout: 30_000 }).toBeGreaterThan(HALF_SPEECH_LEVEL)

    // Assert: the level did not drop because the worklet failed
    expect(
      await alice.page.page.evaluate(() => (window as unknown as { processorErrors: number }).processorErrors)
    ).toBe(0)
  } finally {
    await alice.context.close()
    await bob.context.close()
  }
})

test('the stats charts of a member are drawn across the full panel width', async ({ browser }) => {
  // Arrange: the default 1280 px page makes the details panel wider than a 108:48 chart at its fixed 256 px height (576 px)
  const alice = await arrangeMeetingClient(browser)
  const bob = await arrangeMeetingClient(browser)

  try {
    const roomName = `e2e-stats-charts-${Date.now()}`
    await joinRoom(alice.page, roomName, 'alice', 'a')
    await enableMedia(alice.page)
    await joinRoom(bob.page, roomName, 'bob', 'a')
    await subscribeMedia(bob.page.page, 'alice')

    // Act
    await openMemberDetails(bob.page.page, 'alice')

    // Assert
    await expect.poll(async () => widestPlotRatio(bob.page.page), { timeout: 30_000 }).toBeGreaterThan(0.9)
  } finally {
    await alice.context.close()
    await bob.context.close()
  }
})

test('multiple clients on a single relay all connect and receive video+audio', async ({ browser }) => {
  await expectTrioExchangesMedia(browser, 'e2e-single-relay', 'a')
})

test('chat message sent by one client is displayed on the receiving client', async ({ browser }) => {
  // Arrange
  const alice = await arrangeMeetingClient(browser)
  const bob = await arrangeMeetingClient(browser)
  // Slow down bob's rendering so the auto-subscribe effect runs late, as in CI.
  await throttleCpu(bob.page.page, 2)

  try {
    const roomName = `e2e-chat-${Date.now()}`

    // Act
    await joinRoom(alice.page, roomName, 'alice', 'a')
    await enableMedia(alice.page)
    await joinRoom(bob.page, roomName, 'bob', 'a')
    await enableMedia(bob.page)

    // Assert
    await expectCatalogSubscribed(alice.page.page, 'bob')
    await expectCatalogSubscribed(bob.page.page, 'alice')
    // Wait for bob's chat subscription before sending so the message is not missed.
    await expectTrackStatus(bob.page.page, 'chat', 'alice', 'subscribed', 60_000)

    // Act
    const message = `hello-from-alice-${Date.now()}`
    await sendChatMessage(alice.page, message)

    // Assert
    await openChat(bob.page)
    await expect(getChatMessageByText(bob.page.page, message)).toBeVisible({ timeout: 30_000 })
    // Only one chat subscription exists, so the message appears once.
    await expect(getChatMessageByText(bob.page.page, message)).toHaveCount(1)
    await expect(getChatMessageByText(alice.page.page, message)).toBeVisible()
  } finally {
    await alice.context.close()
    await bob.context.close()
  }
})

test('two clients with the same room passphrase play encrypted video, audio, and chat', async ({ browser }) => {
  // Arrange
  const alice = await arrangeMeetingClient(browser)
  const bob = await arrangeMeetingClient(browser)
  const passphrase = `e2e-e2ee-key-${Date.now()}`

  try {
    const roomName = `e2e-e2ee-${Date.now()}`

    // Act
    await joinRoom(alice.page, roomName, 'alice', 'a', { passphrase })
    await enableMedia(alice.page)
    await joinRoom(bob.page, roomName, 'bob', 'a', { passphrase })
    await enableMedia(bob.page)

    // Assert
    await expect(alice.page.page.getByTestId('e2ee-badge')).toBeVisible()
    await expect(bob.page.page.getByTestId('e2ee-badge')).toBeVisible()
    await expectCatalogStatus(bob.page.page, 'alice', 'subscribed', 60_000)
    await subscribeMedia(bob.page.page, 'alice')
    await expectVideoPlaying(getMemberVideo(bob.page.page, 'alice'))
    await expectAudioPlaying(getMemberStats(bob.page.page, 'alice'))
    await expectTrackStatus(bob.page.page, 'chat', 'alice', 'subscribed', 60_000)
    const message = `encrypted-hello-${Date.now()}`
    await sendChatMessage(alice.page, message)
    await openChat(bob.page)
    await expect(getChatMessageByText(bob.page.page, message)).toBeVisible({ timeout: 30_000 })

    // Assert: recording is unavailable in the E2EE room
    await bob.page.page.getByTestId('record-tab').click()
    await expect(bob.page.page.getByTestId('record-e2ee-unavailable')).toBeVisible()
  } finally {
    await alice.context.close()
    await bob.context.close()
  }
})

test('a member tile shows why its encrypted catalog cannot be decrypted', async ({ browser }) => {
  // Arrange
  const alice = await arrangeMeetingClient(browser)
  const wrongKey = await arrangeMeetingClient(browser)
  const keyless = await arrangeMeetingClient(browser)
  const passphrase = `e2e-e2ee-key-${Date.now()}`
  const roomName = `e2e-e2ee-errors-${Date.now()}`

  try {
    await joinRoom(alice.page, roomName, 'alice', 'a', { passphrase })
    await enableMedia(alice.page)

    // Act
    await joinRoom(wrongKey.page, roomName, 'wrong', 'a', { passphrase: `${passphrase}-wrong` })
    await joinRoom(keyless.page, roomName, 'keyless', 'a')

    // Assert: wrong passphrase, missing keys, and a plaintext member are each named
    const wrongKeyTile = getMemberCard(wrongKey.page.page, 'alice')
    await expect(wrongKeyTile.getByTestId('tile-decryption-error')).toContainText(
      'パスフレーズが違うため再生できません',
      { timeout: 30_000 }
    )
    await expect(wrongKeyTile.getByTestId('tile-decryption-lock')).toBeVisible()
    await expect(getMemberCard(keyless.page.page, 'alice').getByTestId('tile-decryption-error')).toContainText(
      'E2EE ルームです。パスフレーズを入れて参加してください',
      { timeout: 30_000 }
    )
    await expect(getMemberCard(alice.page.page, 'keyless').getByTestId('tile-decryption-error')).toContainText(
      'この参加者は暗号化していません',
      { timeout: 30_000 }
    )
  } finally {
    await alice.context.close()
    await wrongKey.context.close()
    await keyless.context.close()
  }
})

test('an invalid token is rejected by the relay with a surfaced reason', async ({ browser }) => {
  // Arrange
  const client = await arrangeMeetingClient(browser, { jwt: 'not-a-jwt' })

  try {
    // Act
    await client.page.roomNameInput.fill(`e2e-auth-${Date.now()}`)
    await client.page.userNameInput.fill('mallory')
    await client.page.relayPickerToggle.click()
    await client.page.localRelayTab.click()
    await client.page.relayARadio.click()
    await client.page.submitButton.click()

    // Assert: relay rejects CLIENT_SETUP
    await expect(client.page.joinError).toBeVisible({ timeout: 30_000 })
    await expect(client.page.joinError).toContainText('code 2')
    await expect(client.page.roomName).toHaveCount(0)
  } finally {
    await client.context.close()
  }
})

import { expect, type Browser, type Locator, type Page } from '@playwright/test'
import { MEETING_INDEX_PATH } from './playwright.helpers'

export const RELAY_A_URL = process.env.MEETING_E2E_RELAY_A_URL ?? 'https://127.0.0.1:4433'
export const RELAY_B_URL = process.env.MEETING_E2E_RELAY_B_URL ?? 'https://127.0.0.1:4434'
// Set by tests/browser-e2e/run-meeting-e2e.mjs: an app-scoped JWT the pages present via ?jwt=.
export const MEETING_JWT = process.env.MEETING_E2E_JWT || undefined

export interface ArrangeMeetingClientOptions {
  // Overrides the default JWT (MEETING_JWT). Pass an invalid token to exercise rejection.
  jwt?: string
  // Extra page URL parameters, such as e2eVideoLowHeight for a second camera rendition.
  params?: Record<string, string>
  // Also the size of the tab a screen share captures.
  viewport?: { width: number; height: number }
  // The camera sends no frame for this long after it is turned on, as a real one warming up.
  cameraWarmupMs?: number
  // The page URL's fragment, such as `jwt=<token>` to join a temporary app.
  fragment?: string
}

const E2E_VIDEO_WIDTH = 160
const E2E_VIDEO_HEIGHT = 90
const E2E_VIDEO_FRAMERATE = 15
const E2E_VIDEO_BITRATE = 100_000
let meetingClientCounter = 0

const FORWARDED_CONSOLE_TEXT_PATTERN =
  /\[meeting\]\[publisher\]\[video\]|\[meeting\]\[catalog\]|\[meeting\]\[chat\]|Failed|Error|Camera capture started|SUBSCRIBE|PUBLISH_NAMESPACE/

async function openMeetingPage(
  page: Page,
  jwt: string | undefined,
  extra: Record<string, string>,
  fragment: string | undefined
): Promise<void> {
  const params = new URLSearchParams({
    e2eVideoWidth: String(E2E_VIDEO_WIDTH),
    e2eVideoHeight: String(E2E_VIDEO_HEIGHT),
    e2eVideoFramerate: String(E2E_VIDEO_FRAMERATE),
    e2eVideoBitrate: String(E2E_VIDEO_BITRATE),
    relayAUrl: RELAY_A_URL,
    relayBUrl: RELAY_B_URL,
    ...extra
  })
  if (jwt) {
    params.set('jwt', jwt)
  }
  const hash = fragment ? `#${fragment}` : ''
  await page.goto(`${MEETING_INDEX_PATH}?${params.toString()}${hash}`, { waitUntil: 'domcontentloaded' })
}

function forwardFilteredPageConsole(page: Page, label: string): void {
  page.on('console', (message) => {
    const text = message.text()
    if (!FORWARDED_CONSOLE_TEXT_PATTERN.test(text)) {
      return
    }
    console.log(`[meeting-e2e][${label}][${message.type()}] ${text}`)
  })
}

function createMeetingClientPageModel(page: Page) {
  return {
    page,
    roomNameInput: page.getByTestId('join-room-name-input'),
    userNameInput: page.getByTestId('join-user-name-input'),
    relayPickerToggle: page.getByTestId('relay-picker-toggle'),
    localRelayTab: page.getByTestId('relay-tab-local'),
    relayARadio: page.getByTestId('join-relay-a-radio'),
    relayBRadio: page.getByTestId('join-relay-b-radio'),
    audioDatagramCheckbox: page.getByTestId('join-audio-datagram-checkbox'),
    skipSilenceCheckbox: page.getByTestId('join-skip-silence-checkbox'),
    e2eePassphraseInput: page.getByTestId('join-e2ee-passphrase-input'),
    submitButton: page.getByTestId('join-submit-button'),
    roomName: page.getByTestId('room-name'),
    leaveButton: page.getByTestId('room-leave-button'),
    toggleCameraButton: page.getByTestId('toggle-camera-button'),
    toggleMicrophoneButton: page.getByTestId('toggle-microphone-button'),
    screenShareButton: page.getByTestId('screen-share-button'),
    chatInput: page.getByTestId('chat-message-input'),
    chatSendButton: page.getByTestId('chat-send-button'),
    joinError: page.getByTestId('join-error')
  }
}

export type MeetingClientPageModel = ReturnType<typeof createMeetingClientPageModel>

type TrackProcessorConstructor = new (init: { track: MediaStreamTrack }) => { readable: ReadableStream<VideoFrame> }
type TrackGeneratorConstructor = new (init: { kind: 'video' }) => MediaStreamTrack & {
  writable: WritableStream<VideoFrame>
}

// Serialized into the page by addInitScript, so nothing outside its body is in scope.
export function withholdCameraFrames(warmupMs: number): void {
  const page = window as unknown as {
    MediaStreamTrackProcessor?: TrackProcessorConstructor
    MediaStreamTrackGenerator?: TrackGeneratorConstructor
  }
  const NativeProcessor = page.MediaStreamTrackProcessor
  const Generator = page.MediaStreamTrackGenerator
  if (typeof NativeProcessor !== 'function' || typeof Generator !== 'function') {
    return
  }
  page.MediaStreamTrackProcessor = function (init: { track: MediaStreamTrack }) {
    if (init.track.kind !== 'video') {
      return new NativeProcessor(init)
    }
    // The page hands the readable to a worker. A stream the page creates would
    // copy each frame on the way and leave the original open, and the camera
    // stops once a few are; a track generator's stream moves them.
    const delayed = new Generator({ kind: 'video' })
    const writer = delayed.writable.getWriter()
    const reader = new NativeProcessor(init).readable.getReader()
    const constructedAtMs = performance.now()
    void (async () => {
      for (;;) {
        const { value: frame, done } = await reader.read()
        if (done) {
          await writer.close()
          return
        }
        if (performance.now() - constructedAtMs >= warmupMs) {
          await writer.write(frame)
        }
        frame.close()
      }
    })()
    return new NativeProcessor({ track: delayed })
  } as unknown as TrackProcessorConstructor
}

export async function arrangeMeetingClient(
  browser: Browser,
  { jwt = MEETING_JWT, params = {}, viewport, cameraWarmupMs, fragment }: ArrangeMeetingClientOptions = {}
) {
  const context = await browser.newContext({
    ignoreHTTPSErrors: true,
    permissions: ['camera', 'microphone'],
    viewport
  })
  if (cameraWarmupMs !== undefined) {
    await context.addInitScript(withholdCameraFrames, cameraWarmupMs)
  }
  const rawPage = await context.newPage()
  const label = `meeting-client-${++meetingClientCounter}`
  forwardFilteredPageConsole(rawPage, label)
  await openMeetingPage(rawPage, jwt, params, fragment)
  return {
    context,
    page: createMeetingClientPageModel(rawPage)
  }
}

// Join room and pick a relay. Relay 'a' = 4433, 'b' = 4434.
export async function joinRoom(
  model: MeetingClientPageModel,
  roomName: string,
  userName: string,
  relay: 'a' | 'b',
  { audioDatagram = false, skipSilence = true, passphrase = '' } = {}
): Promise<void> {
  await model.roomNameInput.fill(roomName)
  await model.userNameInput.fill(userName)
  await model.audioDatagramCheckbox.setChecked(audioDatagram)
  await model.skipSilenceCheckbox.setChecked(skipSilence)
  await model.e2eePassphraseInput.fill(passphrase)
  await model.relayPickerToggle.click()
  await model.localRelayTab.click()
  if (relay === 'b') {
    await model.relayBRadio.click()
  } else {
    await model.relayARadio.click()
  }
  await model.submitButton.click()
  await expect(model.roomName).toHaveText(roomName, { timeout: 30_000 })
}

// Enable camera and mic so the client publishes video+audio.
export async function enableMedia(model: MeetingClientPageModel, { camera = true } = {}): Promise<void> {
  if (camera) {
    await expect(model.toggleCameraButton).toBeEnabled({ timeout: 30_000 })
    await model.toggleCameraButton.click()
    await expect(model.toggleCameraButton).toHaveAccessibleName('カメラをオフ', { timeout: 15_000 })
  }

  await expect(model.toggleMicrophoneButton).toBeEnabled({ timeout: 30_000 })
  await model.toggleMicrophoneButton.click()
  await expect(model.toggleMicrophoneButton).toHaveAccessibleName('マイクをオフ', { timeout: 15_000 })
}

export type RecaptureKind = 'audio' | 'video'

// Serialized into the page by addInitScript, so nothing outside its body is in scope.
function recordCapturedTracks(kind: RecaptureKind): void {
  const page = window as unknown as { capturedTracks: MediaStreamTrack[] }
  page.capturedTracks = []
  const getUserMedia = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices)
  navigator.mediaDevices.getUserMedia = async (constraints) => {
    const stream = await getUserMedia(constraints)
    page.capturedTracks.push(...(kind === 'audio' ? stream.getAudioTracks() : stream.getVideoTracks()))
    return stream
  }
}

// Join alice and bob with bob's `kind` device on; statuses are recorded only after alice has subscribed bob's track.
export async function arrangeRecaptureMeeting(browser: Browser, roomPrefix: string, kind: RecaptureKind) {
  const alice = await arrangeMeetingClient(browser)
  const bob = await arrangeMeetingClient(browser)
  try {
    await bob.context.addInitScript(recordCapturedTracks, kind)
    await bob.page.page.reload()
    const roomName = `${roomPrefix}-${Date.now()}`
    await joinRoom(alice.page, roomName, 'alice', 'a')
    await joinRoom(bob.page, roomName, 'bob', 'a')
    await enableMedia(bob.page)
    await expectTrackStatus(alice.page.page, kind, 'bob', 'subscribed', 60_000)
    const statusAttribute = `data-${kind}-status`
    await alice.page.page.getByTestId('member-chip-bob').evaluate((chip, attribute) => {
      const statuses: (string | null)[] = []
      ;(window as unknown as { bobRecapturedStatuses: (string | null)[] }).bobRecapturedStatuses = statuses
      new MutationObserver(() => statuses.push(chip.getAttribute(attribute))).observe(chip, {
        attributeFilter: [attribute]
      })
    }, statusAttribute)
    return { alice, bob }
  } catch (error) {
    await alice.context.close()
    await bob.context.close()
    throw error
  }
}

export interface CapturedTrack {
  live: boolean
  label: string
  settings: MediaTrackSettings
}

export function readCapturedTracks(page: Page): Promise<CapturedTrack[]> {
  return page.evaluate(() =>
    (window as unknown as { capturedTracks: MediaStreamTrack[] }).capturedTracks.map((track) => ({
      live: track.readyState === 'live',
      label: track.label,
      settings: track.getSettings()
    }))
  )
}

export function readBobRecapturedStatuses(page: Page): Promise<(string | null)[]> {
  return page.evaluate(() => (window as unknown as { bobRecapturedStatuses: (string | null)[] }).bobRecapturedStatuses)
}

// Share this client's own tab, which the Playwright config picks without a dialog.
export async function startScreenShare(model: MeetingClientPageModel): Promise<void> {
  await expect(model.screenShareButton).toBeEnabled({ timeout: 30_000 })
  await model.screenShareButton.click()
  await expect(model.screenShareButton).toHaveAccessibleName('画面共有を停止', { timeout: 15_000 })
}

// Locate the header chip of a remote member, which carries its catalog and track states.
function getMemberChip(page: Page, memberName: string): Locator {
  return page.getByTestId(`member-chip-${memberName}`)
}

// Locate the member card for a remote member by name.
export function getMemberCard(page: Page, memberName: string): Locator {
  return page.getByTestId(`member-card-${memberName}`)
}

// Wait until a remote member's header chip reports its catalog state (e.g. 'subscribed').
export async function expectCatalogStatus(page: Page, memberName: string, status: string, timeout = 15_000) {
  await expect(getMemberChip(page, memberName)).toHaveAttribute('data-catalog-status', status, { timeout })
}

// Open the details of a remote member, where its tracks are selected and subscribed.
export async function openMemberDetails(page: Page, memberName: string): Promise<void> {
  await page.getByTestId(`member-menu-${memberName}`).click()
}

export async function openChat(model: MeetingClientPageModel): Promise<void> {
  if (!(await model.chatInput.isVisible())) {
    await model.page.getByTestId('chat-toggle-button').click()
  }
}

export function getMemberVideo(page: Page, memberName: string): Locator {
  return page.getByTestId(`member-card-${memberName}`).getByTestId('live-player-video')
}

export function getMemberScreenShareVideo(page: Page, memberName: string): Locator {
  return page.getByTestId(`member-share-${memberName}`).getByTestId('live-player-video')
}

export function getLocalScreenShareVideo(page: Page): Locator {
  return page.getByTestId('member-share-local').locator('video')
}

// Locate the playback stats line under a remote member's video.
export function getMemberStats(page: Page, memberName: string): Locator {
  return page.getByTestId(`member-stats-${memberName}`)
}

// Locate a remote member's track select for a role.
export function getTrackSelect(page: Page, role: 'video' | 'screenshare' | 'audio', memberName: string): Locator {
  return page.getByTestId(`track-select-${role}-${memberName}`)
}

// Assert that a video element is actively playing (decoded frames, time advancing, not paused).
export async function expectVideoPlaying(video: Locator): Promise<void> {
  await expect
    .poll(async () => video.evaluate((el) => (el as HTMLVideoElement).readyState), { timeout: 30_000 })
    .toBeGreaterThanOrEqual(2)
  await expect
    .poll(async () => video.evaluate((el) => (el as HTMLVideoElement).currentTime), { timeout: 30_000 })
    .toBeGreaterThan(0)
  await expect.poll(async () => video.evaluate((el) => (el as HTMLVideoElement).paused)).toBe(false)
}

export function decodedFrames(video: Locator): Promise<number> {
  return video.evaluate((el) => (el as HTMLVideoElement).getVideoPlaybackQuality().totalVideoFrames)
}

// Wait until the viewer has subscribed a remote member's video+audio, which it does
// on its own while the member's tile is on the stage.
export async function subscribeMedia(viewer: Page, memberName: string): Promise<void> {
  await expectTrackStatus(viewer, 'video', memberName, 'subscribed', 60_000)
  await expectTrackStatus(viewer, 'audio', memberName, 'subscribed', 60_000)
}

// Wait until a remote member's header chip reports a per-role subscription state (e.g. 'subscribed').
export async function expectTrackStatus(
  page: Page,
  role: 'video' | 'audio' | 'chat' | 'screenshare',
  memberName: string,
  status: string,
  timeout = 15_000
): Promise<void> {
  await expect(getMemberChip(page, memberName)).toHaveAttribute(`data-${role}-status`, status, { timeout })
}

// Slow the page's main thread by `rate` times (Chrome DevTools Protocol).
export async function throttleCpu(page: Page, rate: number): Promise<void> {
  const cdp = await page.context().newCDPSession(page)
  await cdp.send('Emulation.setCPUThrottlingRate', { rate })
}

// Send a chat message from this client.
export async function sendChatMessage(model: MeetingClientPageModel, text: string): Promise<void> {
  await openChat(model)
  await model.chatInput.fill(text)
  await model.chatSendButton.click()
}

// Locate a chat message bubble by its text content.
export function getChatMessageByText(page: Page, text: string): Locator {
  return page.getByTestId('chat-message').filter({ hasText: text })
}

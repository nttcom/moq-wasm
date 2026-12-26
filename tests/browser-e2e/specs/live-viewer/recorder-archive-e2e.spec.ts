import { expect, type Locator, type Page } from '@playwright/test'
import { readFile } from 'node:fs/promises'
import { join } from 'node:path'
import { setTimeout as sleep } from 'node:timers/promises'
import type { RoomRecording } from 'moq-wasm/recording'
import { archivedPayloads, recordingPlayerPath, test } from '../../recorder-e2e-arrange'
import { liveViewerE2EConfig } from '../../live-viewer-e2e-arrange'
import {
  arrangeMeetingClient,
  enableMedia,
  joinRoom,
  sendChatMessage,
  startScreenShare
} from '../../meeting-e2e-arrange'

test.setTimeout(180_000)

type Track = { name: string; isLive: boolean; trackDuration?: number; role?: string }
type TimelineRecord = [number, [number, number], number]

/// Seeks the recording player as a viewer letting go of the seek bar would.
async function seekTo(page: Page, seconds: number): Promise<void> {
  await page.locator('#seek').evaluate((element: HTMLInputElement, value) => {
    element.value = String(value)
    element.dispatchEvent(new Event('change', { bubbles: true }))
  }, seconds)
}

/// Seeks to a position on the replay's LOC Timestamp axis, which the seek bar counts from the recording's start.
async function seekToCapture(page: Page, captureMicros: number): Promise<void> {
  const startMicros = Number(await page.locator('#seek').getAttribute('data-start-us'))
  await seekTo(page, (captureMicros - startMicros) / 1_000_000)
}

/// The LOC Timestamp of the frame a tile showed last, NaN before one.
async function shownMicros(tile: Locator): Promise<number> {
  return Number((await tile.getAttribute('data-capture-us')) ?? Number.NaN)
}

/// Returns once every replayed broadcast is loaded.
async function openInPlayer(page: Page, recorderUrl: string, recording: RoomRecording): Promise<void> {
  await page.goto(recordingPlayerPath(recorderUrl, recording))
  await page.locator('#load').click()
  await expect(page.locator('#status')).toHaveAttribute('data-state', 'ready', { timeout: 30_000 })
}

test('records a room and plays its VOD replay through the relay to the end', async ({ recorderServe, page }) => {
  // Arrange: the live-viewer runner publishes a broadcast under anon/live
  const recording = await recorderServe.start('anon/live', 'combined', false, 'moq')
  expect(recording.format).toBe('moq')
  await recorderServe.recorded('anon/live/e2e', 'video')
  await recorderServe.recorded('anon/live/e2e', 'audio')
  // The recording's length is the test's input: the asserts below need over 30 s of media.
  await sleep(37_000)
  await recorderServe.stop(recording)
  const room = JSON.parse(await readFile(join(recorderServe.recordingDir(recording), 'manifest.json'), 'utf8'))
  const member = room.members.find((entry: { namespace: string }) => entry.namespace === 'anon/live/e2e')
  expect(room.format).toBe('moq')
  expect(member.camera.length).toBeGreaterThan(0)
  const archive = JSON.parse(await readFile(join('/', member.camera[0]), 'utf8'))
  const archived = archive.tracks.map((track: { name: string }) => track.name)
  expect(archived).toEqual(expect.arrayContaining(['catalog', 'video', 'audio']))
  expect(archived).not.toContain('video_timeline')

  // Act
  const replay = await recorderServe.publish(recording)
  try {
    await page.goto('/moq-wasm/')
    const prefix = `anon/live/recordings/${recording.id}`
    const [catalog, timeline] = await page.evaluate(
      async ({ relay, prefix, namespace }) => {
        const moduleUrl = '/moq-wasm/test-pages/recording-replay.ts'
        const { readReplay } = await import(/* @vite-ignore */ moduleUrl)
        return readReplay(relay, prefix.split('/'), namespace.split('/'), ['catalog', 'video_timeline'])
      },
      { relay: liveViewerE2EConfig.moqtUrl, prefix, namespace: `${prefix}/e2e/camera/0` }
    )

    // Assert: the answer carries the start, and the catalog and the timeline (wallclock 0) cover the recording
    expect(replay.answer).toEqual({
      namespace_prefix: prefix,
      renew_after_seconds: 60,
      started_at_ms: Number(room.started_at_ms)
    })
    expect(catalog.isComplete).toBe(true)
    expect(catalog.generatedAt).toBeUndefined()
    const tracks: Track[] = catalog.tracks
    expect(tracks.map((track) => track.name)).toEqual(expect.arrayContaining(['video', 'audio', 'video_timeline']))
    for (const track of tracks) {
      expect(track.isLive, track.name).toBe(false)
      expect(track.trackDuration, track.name).toBeGreaterThan(30_000)
    }
    const records: TimelineRecord[] = timeline
    const presentations = records.map(([presentation]) => presentation)
    expect(Math.max(...presentations) - Math.min(...presentations)).toBeGreaterThan(30_000)
    expect(records.every(([, , wallclock]) => wallclock === 0)).toBe(true)
  } finally {
    await replay.close()
  }

  // Arrange: a sound with a sample above silence marks the page as having played audio
  await page.addInitScript(() => {
    const start = AudioBufferSourceNode.prototype.start
    AudioBufferSourceNode.prototype.start = function (...args) {
      if (this.buffer?.getChannelData(0).some((sample) => Math.abs(sample) > 0.001))
        document.documentElement.dataset.audioPlayed = 'true'
      return start.apply(this, args)
    }
  })
  await openInPlayer(page, recorderServe.url, recording)
  const tile = page.locator('#videos [data-participant="e2e"][data-content="camera"]')

  // Act
  await page.locator('#play').click()

  // Assert: frames and sound play
  await expect.poll(() => shownMicros(tile), { timeout: 20_000 }).toBeGreaterThan(0)
  await expect(page.locator('html')).toHaveAttribute('data-audio-played', 'true', { timeout: 15_000 })
  await expect(page.locator('#status')).toHaveAttribute('data-state', 'playing')

  // Act
  const beforeSeek = await shownMicros(tile)
  await seekTo(page, 32)

  // Assert: the frames jump to the position
  await expect.poll(() => shownMicros(tile), { timeout: 15_000 }).toBeGreaterThan(beforeSeek + 25_000_000)

  // Act
  await seekTo(page, Number(await page.locator('#seek').getAttribute('max')) - 3)

  // Assert: playback stops, paused, at the end
  await expect(page.locator('#status')).toHaveAttribute('data-state', 'finished', { timeout: 20_000 })
  await expect(page.locator('#play')).toHaveAttribute('data-playing', 'false')
  const max = Number(await page.locator('#seek').getAttribute('max'))
  expect(Number(await page.locator('#seek').inputValue())).toBeGreaterThan(max - 1)
})

test('records participants, screen share, chat and transcript and replays them in the recording player', async ({
  recorderServe,
  browser,
  page
}) => {
  // Arrange
  const roomName = `archive-${Date.now()}`
  const alice = await arrangeMeetingClient(browser, { params: { recorderUrl: recorderServe.url } })
  const bob = await arrangeMeetingClient(browser, { params: { recorderUrl: recorderServe.url } })
  try {
    await joinRoom(alice.page, roomName, 'alice', 'a')
    await enableMedia(alice.page)
    await joinRoom(bob.page, roomName, 'bob', 'a')
    await enableMedia(bob.page)
    const recording = await recorderServe.start(`anon/${roomName}`, 'combined', false, 'moq')
    // The screen share lists its 720p rendition only after its first group, so its recording switches renditions.
    await startScreenShare(alice.page)
    await recorderServe.recorded(`anon/${roomName}/alice`, 'screenshare_720p')
    await recorderServe.recorded(`anon/${roomName}/alice`, 'camera')
    await recorderServe.recorded(`anon/${roomName}/bob`, 'camera')
    await sendChatMessage(alice.page, 'archive chat message')
    await alice.page.page.evaluate(
      async ({ relay, roomName }) => {
        const moduleUrl = '/moq-wasm/test-pages/recording-publisher.ts'
        const publisher = await import(/* @vite-ignore */ moduleUrl)
        await publisher.publishTranscript(relay, ['anon', roomName, 'bots', 'transcriber'])
      },
      { relay: liveViewerE2EConfig.moqtUrl, roomName }
    )
    await recorderServe.recorded(`anon/${roomName}/alice`, 'chat')
    await recorderServe.recorded(`anon/${roomName}/bots/transcriber`, 'transcript')
    // The replay must show pictures after the transcript, so the recording runs on past it.
    await sleep(3_000)

    // Act
    await recorderServe.stop(recording)
    const replay = await recorderServe.publish(recording)
    const prefix = `anon/${roomName}/recordings/${recording.id}`
    const { aliceCatalog, aliceTranscript, namespaces } = await alice.page.page
      .evaluate(
        async ({ relay, prefix, alice }) => {
          const moduleUrl = '/moq-wasm/test-pages/recording-replay.ts'
          const { readReplay, announcedNamespaces } = await import(/* @vite-ignore */ moduleUrl)
          const [aliceCatalog, aliceTranscript] = await readReplay(relay, prefix.split('/'), alice.split('/'), [
            'catalog',
            'transcript'
          ])
          return {
            aliceCatalog,
            aliceTranscript,
            namespaces: await announcedNamespaces(relay, prefix.split('/'), 2_000)
          }
        },
        { relay: liveViewerE2EConfig.moqtUrl, prefix, alice: `${prefix}/alice/camera/0` }
      )
      .finally(() => replay.close())

    // Assert
    const room = JSON.parse(await readFile(join(recorderServe.recordingDir(recording), 'manifest.json'), 'utf8'))
    const aliceMember = room.members.find(
      (member: { namespace: string }) => member.namespace === `anon/${roomName}/alice`
    )
    const bobMember = room.members.find((member: { namespace: string }) => member.namespace === `anon/${roomName}/bob`)
    expect(aliceMember?.camera.length).toBeGreaterThan(0)
    expect(aliceMember?.screen_share.length).toBeGreaterThan(0)
    expect(bobMember?.camera.length).toBeGreaterThan(0)
    const archive = JSON.parse(await readFile(join('/', aliceMember.camera[0]), 'utf8'))
    const payloads = await archivedPayloads(archive, 'chat')
    expect(payloads.some((payload) => payload.includes('archive chat message'))).toBe(true)
    const aliceTracks: Track[] = aliceCatalog.tracks
    expect(aliceTracks.map((track) => track.name)).toContain('camera_timeline')
    const aliceAudio = aliceTracks.filter((track) => track.role === 'audio').map((track) => track.name)
    expect(aliceAudio.length).toBeGreaterThan(0)
    expect(aliceTracks.find((track) => track.name === 'transcript')).toMatchObject({
      packaging: 'eventtimeline',
      role: 'subtitle',
      eventType: 'io.skyway.research.moqt.transcript.v1',
      depends: ['camera_timeline'],
      isLive: false
    })
    expect(aliceTranscript).toEqual([
      expect.objectContaining({ data: { speaker: 'alice', text: 'archived transcript' } })
    ])
    expect(namespaces).toContain(`${prefix}/alice/camera/0`)
    expect(namespaces.filter((namespace: string) => namespace.startsWith(`${prefix}/bots/`))).toEqual([])
    await alice.page.page.getByTestId('activities-button').click()
    await expect(alice.page.page.getByTestId('record-play')).toBeVisible()
    await alice.page.page.keyboard.press('Escape')
    await alice.page.page.getByTestId('record-tab').click()
    await expect(alice.page.page.getByTestId('record-replay-link')).toHaveCount(1)

    // Act
    await openInPlayer(page, recorderServe.url, recording)

    // Assert: one tile per participant's camera and screen share, and nothing said yet at the start
    const tiles = page.locator('#videos [data-participant]')
    await expect(tiles).toHaveCount(3)
    const aliceCamera = page.locator('#videos [data-participant="alice"][data-content="camera"]')
    const bobCamera = page.locator('#videos [data-participant="bob"][data-content="camera"]')
    const aliceShare = page.locator('#videos [data-participant="alice"][data-content="screen_share"]')
    await expect(page.locator('#chat li')).toHaveCount(0)
    await expect(page.locator('#transcript li')).toHaveCount(0)

    // Act
    await seekTo(page, Number(await page.locator('#seek').getAttribute('max')) - 1)

    // Assert: the chat and the transcript up to the end
    await expect(page.locator('#chat')).toContainText('archive chat message')
    await expect(page.locator('#transcript')).toContainText('archived transcript')
    const chatMicros = Number(await page.locator('#chat li').first().getAttribute('data-time-us'))
    const transcriptMicros = Number(await page.locator('#transcript li').first().getAttribute('data-time-us'))

    // Act / Assert: each appears once the position reaches its time
    await seekToCapture(page, chatMicros - 1_000_000)
    await expect(page.locator('#chat li')).toHaveCount(0)
    await seekToCapture(page, chatMicros + 500_000)
    await expect(page.locator('#chat li')).toHaveCount(1)
    await seekToCapture(page, transcriptMicros + 1_000_000)
    await expect(page.locator('#transcript li')).toHaveCount(1)
    await expect(aliceCamera.getByText('archived transcript')).toBeVisible()
    await expect(bobCamera.getByText('archived transcript')).toBeHidden()

    // Act
    await page.locator('#play').click()

    // Assert: every participant's pictures play from the position
    for (const tile of [aliceCamera, bobCamera, aliceShare]) {
      await expect.poll(() => shownMicros(tile), { timeout: 20_000 }).toBeGreaterThan(transcriptMicros)
    }
    // Both are read before either wait, and polled often: less than 2 s are left, and an ended tile shows no time.
    const cameras = [aliceCamera, bobCamera]
    const shown = await Promise.all(cameras.map(shownMicros))
    await Promise.all(
      cameras.map((tile, index) =>
        expect
          .poll(() => shownMicros(tile), { timeout: 5_000, intervals: [100] })
          .toBeGreaterThan(shown[index] + 500_000)
      )
    )

    // Assert: playback stops at the end
    await expect(page.locator('#status')).toHaveAttribute('data-state', 'finished', { timeout: 30_000 })
  } finally {
    await alice.context.close()
    await bob.context.close()
  }
})

test('records chat and another event timeline written through the SDK and replays them', async ({
  recorderServe,
  page
}) => {
  // Arrange: a participant publishes camera, chat and a custom event timeline through the media SDK
  const roomName = `event-timeline-${Date.now()}`
  const recording = await recorderServe.start(`anon/${roomName}`, 'combined', false, 'moq')
  await page.goto('/moq-wasm/')
  await page.evaluate(
    async ({ relay, namespace }) => {
      const moduleUrl = '/moq-wasm/test-pages/recording-publisher.ts'
      const publisher = await import(/* @vite-ignore */ moduleUrl)
      await publisher.publishEventTimelines(relay, namespace)
    },
    { relay: liveViewerE2EConfig.moqtUrl, namespace: ['anon', roomName, 'alice'] }
  )
  for (const track of ['camera', 'chat', 'reaction']) {
    await recorderServe.recorded(`anon/${roomName}/alice`, track)
  }

  // Act
  await recorderServe.stop(recording)
  const room = JSON.parse(await readFile(join(recorderServe.recordingDir(recording), 'manifest.json'), 'utf8'))
  const recordingMicros = (Date.now() - Number(room.started_at_ms)) * 1_000
  const member = room.members.find((entry: { namespace: string }) => entry.namespace === `anon/${roomName}/alice`)
  expect(member.camera.length).toBeGreaterThan(0)
  const archive = JSON.parse(await readFile(join('/', member.camera[0]), 'utf8'))
  const chatPayloads = await archivedPayloads(archive, 'chat')
  const reactionPayloads = await archivedPayloads(archive, 'reaction')

  // Assert: the recorder kept both timelines with their records rewritten to media time
  expect(chatPayloads.some((payload) => payload.includes('archive chat message'))).toBe(true)
  expect(reactionPayloads.some((payload) => payload.includes('👍'))).toBe(true)
  const replay = await recorderServe.publish(recording)
  try {
    const prefix = `anon/${roomName}/recordings/${recording.id}`
    const namespace = `${prefix}/alice/camera/0`
    const result = await page.evaluate(
      async ({ relay, prefix, namespace }) => {
        const moduleUrl = '/moq-wasm/test-pages/recording-replay.ts'
        const { announcedNamespaces, readEventsWithPlayer, readReplay } = await import(/* @vite-ignore */ moduleUrl)
        const [catalog] = await readReplay(relay, prefix.split('/'), namespace.split('/'), ['catalog'])
        return {
          namespaces: await announcedNamespaces(relay, prefix.split('/'), 2_000),
          catalog,
          events: await readEventsWithPlayer(relay, namespace.split('/'), 'alice')
        }
      },
      { relay: liveViewerE2EConfig.moqtUrl, prefix, namespace }
    )

    // Assert: the replay serves both timelines and readRecordedEvents returns their events
    expect(result.namespaces).toContain(namespace)
    expect(result.catalog.tracks).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          name: 'chat',
          packaging: 'eventtimeline',
          eventType: 'io.skyway.research.moqt.chat.v1',
          isLive: false
        }),
        expect.objectContaining({
          name: 'reaction',
          packaging: 'eventtimeline',
          eventType: 'io.example.reaction.v1',
          isLive: false
        })
      ])
    )
    expect(result.events).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          eventType: 'io.skyway.research.moqt.chat.v1',
          participant: 'alice',
          kind: 'chat',
          speaker: 'alice',
          text: 'archive chat message'
        }),
        expect.objectContaining({
          eventType: 'io.example.reaction.v1',
          participant: 'alice',
          data: { emoji: '👍' }
        })
      ])
    )
    expect(
      result.events.every((event: { atMicros: number }) => event.atMicros > 0 && event.atMicros <= recordingMicros)
    ).toBe(true)
  } finally {
    await replay.close()
  }
})

test('replays a participant who only chats beside one with video, from a chat before the first video', async ({
  recorderServe,
  page
}) => {
  // Arrange: carol publishes a chat timeline and no media, and chats before alice starts her camera
  const roomName = `chat-only-${Date.now()}`
  const recording = await recorderServe.start(`anon/${roomName}`, 'combined', false, 'moq')
  await page.goto('/moq-wasm/')
  const publish = (call: string, ...args: unknown[]) =>
    page.evaluate(
      async ({ call, args }) => {
        const moduleUrl = '/moq-wasm/test-pages/recording-publisher.ts'
        const publisher = await import(/* @vite-ignore */ moduleUrl)
        await publisher[call](...args)
      },
      { call, args }
    )
  const relay = liveViewerE2EConfig.moqtUrl
  await publish('publishChatOnly', relay, ['anon', roomName, 'carol'])
  await publish('sendChat', 'before the video')
  await recorderServe.recorded(`anon/${roomName}/carol`, 'chat')
  // The test's input: the chat precedes alice's video by over a second on the recording's timeline.
  await sleep(2_000)
  await publish('publishEventTimelines', relay, ['anon', roomName, 'alice'])
  await recorderServe.recorded(`anon/${roomName}/alice`, 'camera')
  await recorderServe.recorded(`anon/${roomName}/alice`, 'chat')
  await recorderServe.stop(recording)
  const replay = await recorderServe.publish(recording)
  const prefix = `anon/${roomName}/recordings/${recording.id}`
  const carol = `${prefix}/carol/camera/0`
  const alice = `${prefix}/alice/camera/0`
  try {
    // Act
    const result = await page.evaluate(
      async ({ relay, prefix, carol, alice }) => {
        const moduleUrl = '/moq-wasm/test-pages/recording-replay.ts'
        const { readReplay, replayInGroup } = await import(/* @vite-ignore */ moduleUrl)
        const [catalog] = await readReplay(relay, prefix.split('/'), carol.split('/'), ['catalog'])
        return {
          catalog,
          group: await replayInGroup(relay, [
            { namespace: alice.split('/'), participant: 'alice', media: true },
            { namespace: carol.split('/'), participant: 'carol', media: false }
          ])
        }
      },
      { relay: liveViewerE2EConfig.moqtUrl, prefix, carol, alice }
    )

    // Assert: carol's replay catalog lists her chat alone, without a duration
    expect(result.catalog.isComplete).toBe(true)
    expect(result.catalog.tracks).toEqual([
      expect.objectContaining({ name: 'chat', packaging: 'eventtimeline', isLive: false })
    ])
    expect(result.catalog.tracks[0].trackDuration).toBeUndefined()

    // Assert: both participants' events are read, carol's before the first video
    const { group } = result
    const texts = group.events.map(
      ({ participant, text }: { participant: string; text: string }) => `${participant}: ${text}`
    )
    expect(texts).toEqual(expect.arrayContaining(['carol: before the video', 'alice: archive chat message']))
    const early = group.events.find(({ text }: { text: string }) => text === 'before the video')
    expect(early.atMicros).toBeLessThan(group.mediaStartMicros - 1_000_000)

    // Assert: the group's range reaches the early chat, and a seek to it shows it
    expect(group.range.startMicros).toBe(early.atMicros)
    expect(group.positionMicros).toBe(early.atMicros)
    expect(group.shown).toEqual(['carol: before the video'])
  } finally {
    await replay.close()
  }

  // Act: open the recording in the player and seek half a second in
  await openInPlayer(page, recorderServe.url, recording)
  await seekTo(page, 0.5)

  // Assert: no tile for carol, and the chat before the video shows
  await expect(page.locator('#videos [data-participant]')).toHaveCount(1)
  await expect(page.locator('#videos [data-participant="alice"]')).toHaveCount(1)
  await expect(page.locator('#chat li')).toHaveCount(1)
  await expect(page.locator('#chat')).toContainText('before the video')
})

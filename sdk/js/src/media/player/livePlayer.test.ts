import { expect, test } from '@playwright/test'
import { RequestError, RequestErrorCode } from '../../core/requestError'
import { StreamResetError } from '../../core/session'
import type {
  MoqFetch,
  MoqGroup,
  MoqLocation,
  MoqSubscribeGroupStartOptions,
  MoqSubscription,
  PublishDone,
  ReceivedObject
} from '../../core/session'
import { settle } from '../../testing/settle'
import { CATALOG_TRACK_NAME } from '../catalog'
import { buildLocHeader } from '../internal/testing/locHeader'
import { UNOBSERVED_DELIVERIES } from './deliveryObserver'
import { LivePlayer } from './livePlayer'
import { PlaybackGroup } from './playbackGroup'
import { FakeMediaEnvironment, fakeAudioData } from './testing/fakeMediaEnvironment'
import { FakePictureContainer, installFakePictureDocument } from './testing/fakePictureDocument'
import { FakeTextTrackSession } from './testing/fakeTextTrackSession'
import { collectFakeWorkers } from './testing/fakeWorker'

const PAGE_GLOBALS = ['ResizeObserver', 'HTMLMediaElement', 'VideoDecoder'] as const

const workers = collectFakeWorkers()

let uninstallDocument = () => {}
test.beforeEach(() => {
  uninstallDocument = installFakePictureDocument()
  const globals = globalThis as Record<string, unknown>
  globals.ResizeObserver = class {
    observe(): void {}
    disconnect(): void {}
  }
  globals.HTMLMediaElement = class {}
})
test.afterEach(() => {
  uninstallDocument()
  for (const name of PAGE_GLOBALS) {
    Reflect.deleteProperty(globalThis, name)
  }
})

/// Answers the catalog SUBSCRIBE at once and holds every other one until
/// `answer`, as a relay holds a SUBSCRIBE for a silent publisher.
class HoldingSession extends FakeTextTrackSession {
  readonly sent: string[] = []
  private readonly answers = new Map<string, () => void>()

  answer(track: string): void {
    this.answers.get(track)?.()
  }

  async subscribeCurrentGroup(
    namespace: string[],
    track: string,
    options: MoqSubscribeGroupStartOptions = {}
  ): Promise<MoqSubscription> {
    this.sent.push(track)
    if (track !== CATALOG_TRACK_NAME) {
      await new Promise<void>((answered) => this.answers.set(track, answered))
    }
    return super.subscribeCurrentGroup(namespace, track, options)
  }

  subscribe(namespace: string[], track: string): Promise<MoqSubscription> {
    return this.subscribeCurrentGroup(namespace, track)
  }

  subscribeGroupStart(namespace: string[], track: string): Promise<MoqSubscription> {
    return this.subscribeCurrentGroup(namespace, track)
  }
}

function catalog(videoCodec?: string): string {
  return JSON.stringify({
    version: 'draft-02',
    tracks: [
      { name: 'video', packaging: 'loc', role: 'video', isLive: true, codec: videoCodec },
      { name: 'audio', packaging: 'loc', role: 'audio', isLive: true },
      { name: 'timeline', packaging: 'mediatimeline', depends: ['video', 'audio'], isLive: true }
    ]
  })
}

const MICROS_PER_SECOND = 1_000_000
const MICROS_PER_MILLI = 1_000
const AUDIO_LAG_MS = 300

function audioCatalog(codec?: string): string {
  return JSON.stringify({
    version: 'draft-02',
    tracks: [
      {
        name: 'audio',
        packaging: 'loc',
        role: 'audio',
        isLive: true,
        ...(codec && { codec, samplerate: 48_000, channelConfig: 'mono' })
      }
    ]
  })
}

/// A session whose audio SUBSCRIBE streams live LOC objects with capture timestamps.
class AudioOnlySession extends FakeTextTrackSession {
  private readonly audioQueue: ReceivedObject[] = []
  private readonly audioWaiters: (() => void)[] = []
  readonly mediaFetches: string[] = []
  fetchFailure: Error | undefined

  deliverAudio(groupId: bigint, captureMs: number, audioLevel?: { level: number; voiceActivity: boolean }): void {
    const payload = new Uint8Array([1])
    this.audioQueue.push({
      groupId,
      subgroupId: 0n,
      objectId: 0n,
      objectStatus: undefined,
      objectPayload: payload,
      objectPayloadLength: payload.byteLength,
      locHeader: buildLocHeader({ timestampMicros: captureMs * MICROS_PER_MILLI, audioLevel })
    })
    this.wakeAudio()
  }

  deliverEndOfGroup(groupId: bigint, captureMs: number): void {
    this.audioQueue.push({
      groupId,
      subgroupId: 0n,
      objectId: 1n,
      objectStatus: 3,
      objectPayload: new Uint8Array(0),
      objectPayloadLength: 0,
      locHeader: buildLocHeader({ timestampMicros: captureMs * MICROS_PER_MILLI })
    })
    this.wakeAudio()
  }

  override subscribe(
    namespace: string[],
    track: string,
    options: MoqSubscribeGroupStartOptions = {}
  ): Promise<MoqSubscription> {
    if (track === 'audio') {
      return Promise.resolve(this.audioSubscription())
    }
    return super.subscribe(namespace, track, options)
  }

  async trackStatus(): Promise<MoqLocation | undefined> {
    return undefined
  }

  async fetch(_namespace: string[], track: string, start: MoqLocation, end: MoqLocation): Promise<MoqFetch> {
    this.mediaFetches.push(`${track} ${start.groupId}-${end.groupId}`)
    const failure = this.fetchFailure
    if (failure) {
      return {
        async *[Symbol.asyncIterator]() {
          throw failure
        }
      } as unknown as MoqFetch
    }
    return {
      async *[Symbol.asyncIterator]() {
        await new Promise(() => {})
      }
    } as unknown as MoqFetch
  }

  private wakeAudio(): void {
    for (const wake of this.audioWaiters.splice(0)) {
      wake()
    }
  }

  private audioSubscription(): MoqSubscription {
    const session = this
    let closed = false
    const streams = new Map<bigint, ReceivedObject[]>()
    const done = new Promise<PublishDone | undefined>(() => {})
    const wait = () => new Promise<void>((resolve) => session.audioWaiters.push(resolve))
    return {
      largest: undefined,
      done,
      async *[Symbol.asyncIterator]() {},
      async *groups() {
        while (!closed) {
          while (session.audioQueue.length === 0 && !closed) {
            await wait()
          }
          const object = closed ? undefined : session.audioQueue.shift()
          if (!object) {
            return
          }
          let pending = streams.get(object.groupId)
          if (!pending) {
            pending = [object]
            streams.set(object.groupId, pending)
            const stream = pending
            yield {
              groupId: object.groupId,
              subgroupId: 0n,
              async *[Symbol.asyncIterator]() {
                while (!closed) {
                  while (stream.length === 0 && !closed) {
                    await wait()
                  }
                  const next = stream.shift()
                  if (!next) {
                    return
                  }
                  yield next
                }
              }
            } as unknown as MoqGroup
          } else {
            pending.push(object)
            session.wakeAudio()
          }
        }
      },
      async *events() {},
      close: async () => {
        closed = true
        session.wakeAudio()
      }
    } as unknown as MoqSubscription
  }
}

async function flushEnvironment(environment: FakeMediaEnvironment): Promise<void> {
  for (let index = 0; index < 3; index += 1) {
    environment.advanceTo(environment.nowMs)
    await flushMicrotasks()
  }
}

async function audioOnlyPlayer(
  environment: FakeMediaEnvironment,
  session: AudioOnlySession,
  catalog = audioCatalog()
): Promise<LivePlayer> {
  const player = new LivePlayer({ container: new FakePictureContainer() as unknown as HTMLElement })
  await player.start(session.session, ['room'])
  session.open(CATALOG_TRACK_NAME)[0].deliver(1n, catalog)
  await flushEnvironment(environment)
  return player
}

async function deliverAudio(
  environment: FakeMediaEnvironment,
  session: AudioOnlySession,
  groupId: bigint,
  captureMs: number,
  audioLevel?: { level: number; voiceActivity: boolean }
): Promise<void> {
  environment.advanceTo(captureMs + AUDIO_LAG_MS)
  session.deliverAudio(groupId, captureMs, audioLevel)
  await flushEnvironment(environment)
}

async function startedPlayer(session: HoldingSession, catalogText: string): Promise<LivePlayer> {
  const player = new LivePlayer({ container: new FakePictureContainer() as unknown as HTMLElement })
  await player.start(session.session, ['room'])
  session.open(CATALOG_TRACK_NAME)[0].deliver(1n, catalogText)
  await settle()
  return player
}

for (const ending of ['dispose', 'stop'] as const) {
  test(`${ending} while the media timeline SUBSCRIBE is held sends no video or audio SUBSCRIBE`, async () => {
    // Arrange: the catalog's media timeline SUBSCRIBE is in flight
    const session = new HoldingSession()
    const player = await startedPlayer(session, catalog())
    let ended = false

    // Act
    void player[ending]().then(() => {
      ended = true
    })
    session.answer('timeline')
    await settle()

    // Assert
    expect(session.sent).toEqual([CATALOG_TRACK_NAME, 'timeline'])
    expect(ended).toBe(true)
  })
}

test('dispose while the video codec is checked sends no SUBSCRIBE for the catalog', async () => {
  // Arrange: the decoder support check of the catalog's video is in flight
  let answerCheck = (_support: VideoDecoderSupport) => {}
  ;(globalThis as Record<string, unknown>).VideoDecoder = {
    isConfigSupported: () =>
      new Promise<VideoDecoderSupport>((resolve) => {
        answerCheck = resolve
      })
  }
  const session = new HoldingSession()
  const player = await startedPlayer(session, catalog('avc1.64001f'))
  let disposed = false

  // Act
  void player.dispose().then(() => {
    disposed = true
  })
  answerCheck({ supported: true })
  await settle()

  // Assert
  expect(session.sent).toEqual([CATALOG_TRACK_NAME])
  expect(disposed).toBe(true)
})

test('stop and start with new tracks while the first watch is following its tracks leaves no retry for the new watch', async () => {
  // Arrange: the first watch's decoder support check is in flight
  let failCheck = (_error: unknown) => {}
  ;(globalThis as Record<string, unknown>).VideoDecoder = {
    isConfigSupported: (config: VideoDecoderConfig) => {
      if (config.codec === 'old-codec') {
        return {
          then: () =>
            new Promise<VideoDecoderSupport>((_resolve, reject) => {
              failCheck = reject
            })
        }
      }
      return Promise.resolve({ supported: true })
    }
  }
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  try {
    const oldSession = new FakeTextTrackSession()
    const newSession = new FakeTextTrackSession()
    let stateChanges = 0
    const player = new LivePlayer({
      container: new FakePictureContainer() as unknown as HTMLElement,
      callbacks: {
        onStateChange: () => {
          stateChanges += 1
        }
      }
    })
    const firstStart = player.start(oldSession.session, ['room', 'old'], {
      video: [{ name: 'old-video', label: 'old', role: 'video', isLive: true, codec: 'old-codec' }]
    })
    await flushMicrotasks()

    // Act: replace the watch; then the first watch's tracks turn out absent
    const stopped = player.stop()
    const newStart = player.start(newSession.session, ['room', 'new'], {
      video: [{ name: 'new-video', label: 'new', role: 'video', isLive: true, codec: 'new-codec' }]
    })
    await flushMicrotasks()
    failCheck(
      new RequestError('SUBSCRIBE_ERROR', {
        errorCode: RequestErrorCode.TrackDoesNotExist,
        reasonPhrase: 'track does not exist'
      })
    )
    await flushMicrotasks()
    const changesBeforeRetry = stateChanges

    // Act: the old watch's retry timer fires
    environment.advanceTo(environment.nowMs + 2_000)
    await flushMicrotasks()

    // Assert: the old watch's retry does not run for the new watch's tracks
    expect(stateChanges).toBe(changesBeforeRetry)
    expect(player.state.catalogStatus).toMatchObject({ key: 'tracksLoaded', source: 'given', videoTracks: 1 })

    await Promise.all([firstStart, stopped, newStart])
  } finally {
    environment.uninstall()
  }
})

class AttemptSession extends FakeTextTrackSession {
  readonly attempts: string[] = []

  override async subscribeCurrentGroup(
    namespace: string[],
    track: string,
    options: MoqSubscribeGroupStartOptions = {}
  ): Promise<MoqSubscription> {
    this.attempts.push(track)
    return super.subscribeCurrentGroup(namespace, track, options)
  }
}

test('given tracks refused with TrackDoesNotExist wait for the publisher and subscribe once it appears', async () => {
  // Arrange: the publisher is absent when the player starts with given tracks
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  try {
    const session = new FakeTextTrackSession()
    session.absent = true
    const player = new LivePlayer({ container: new FakePictureContainer() as unknown as HTMLElement })
    const starting = player.start(session.session, ['room'], {
      video: [{ name: 'video', label: 'video', role: 'video', isLive: true }]
    })
    await flushMicrotasks()

    // Assert: the player waits for the publisher with nothing subscribed
    await starting
    expect(session.open('video')).toEqual([])
    expect(player.state.catalogStatus).toMatchObject({ key: 'waitingForPublisher', returning: false })

    // Act: the publisher appears and the retry timer fires
    session.appear()
    environment.advanceTo(environment.nowMs + 2_000)
    await flushMicrotasks()

    // Assert
    expect(session.open('video').map((subscription) => subscription.track)).toEqual(['video'])
    expect(player.state.catalogStatus).toMatchObject({ key: 'tracksLoaded', source: 'given', videoTracks: 1 })
  } finally {
    environment.uninstall()
  }
})

test('given tracks keep the playing kind subscribed while retrying only the absent kind', async () => {
  // Arrange: video is published and audio is absent
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  try {
    const session = new AttemptSession()
    session.absentTracks.add('audio')
    const player = new LivePlayer({ container: new FakePictureContainer() as unknown as HTMLElement })
    await player.start(session.session, ['room'], {
      video: [{ name: 'video', label: 'video', role: 'video', isLive: true }],
      audio: [{ name: 'audio', label: 'audio', role: 'audio', isLive: true }]
    })
    await flushMicrotasks()
    const video = session.open('video')[0]
    expect(video?.track).toBe('video')
    expect(session.open('audio')).toEqual([])

    // Act: the retry timer fires while audio is still absent
    environment.advanceTo(environment.nowMs + 2_000)
    await flushMicrotasks()

    // Assert: video was not torn down or resubscribed, and audio was tried again
    expect(session.open('video')).toEqual([video])
    expect(video?.closed).toBe(false)
    expect(session.attempts.filter((track) => track === 'video')).toHaveLength(1)
    expect(session.attempts.filter((track) => track === 'audio').length).toBeGreaterThan(1)

    // Act: audio appears and the next retry subscribes it
    session.absentTracks.delete('audio')
    environment.advanceTo(environment.nowMs + 2_000)
    await flushMicrotasks()

    // Assert
    expect(session.open('video')).toEqual([video])
    expect(session.open('audio').map((subscription) => subscription.track)).toEqual(['audio'])
    expect(player.state.catalogStatus).toMatchObject({
      key: 'tracksLoaded',
      source: 'given',
      videoTracks: 1,
      audioTracks: 1
    })
  } finally {
    environment.uninstall()
  }
})

for (const ending of ['stop', 'dispose'] as const) {
  test(`${ending} while waiting for given tracks ends the retry`, async () => {
    // Arrange: the player is waiting for an absent given-tracks publisher
    const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
    try {
      const session = new AttemptSession()
      session.absent = true
      const player = new LivePlayer({ container: new FakePictureContainer() as unknown as HTMLElement })
      await player.start(session.session, ['room'], {
        video: [{ name: 'video', label: 'video', role: 'video', isLive: true }]
      })
      await flushMicrotasks()
      const attempts = session.attempts.length

      // Act: end the player, then let the publisher appear and the retry timer fire
      await player[ending]()
      session.appear()
      environment.advanceTo(environment.nowMs + 2_000)
      await flushMicrotasks()

      // Assert: the retry does not subscribe after the player ended
      expect(session.attempts).toHaveLength(attempts)
      expect(session.open('video')).toEqual([])
    } finally {
      environment.uninstall()
    }
  })
}

test('player stats report the frames per second its video presented over the last second', async () => {
  // Arrange: a live video track presented through a video element
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  const globals = globalThis as Record<string, unknown>
  globals.MediaStreamTrackGenerator = class {
    readonly writable = { getWriter: () => ({ desiredSize: 1, write: async () => {} }) }
  }
  try {
    const container = new FakePictureContainer()
    const session = new FakeTextTrackSession()
    const player = new LivePlayer({ container: container as unknown as HTMLElement })
    await player.start(session.session, ['room'], {
      video: [{ name: 'video', label: 'video', role: 'video', isLive: true }]
    })
    await flushMicrotasks()
    const video = container.prepended.find((element) => element.dataset.testid === 'live-player-video')!

    // Act: present 30 frames per second for one second
    const startedAt = environment.nowMs
    for (let index = 0; index <= 30; index += 1) {
      environment.advanceTo(startedAt + (index * 1_000) / 30)
      video.presentFrame()
    }
    const fps = player.stats().videoFramesPerSecond

    // Assert
    expect(fps).toBe(30)
    await player.dispose()
  } finally {
    delete globals.MediaStreamTrackGenerator
    environment.uninstall()
  }
})

test('a live seek after the replayable window aged out goes live at its edge and is unavailable before it', async () => {
  // Arrange: an audio-only broadcast whose only observed groups aged out of the 60 s window
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  try {
    const session = new AudioOnlySession()
    const player = await audioOnlyPlayer(environment, session)
    const baseMs = 1_759_924_100_000
    await deliverAudio(environment, session, 100n, baseMs)
    await deliverAudio(environment, session, 101n, baseMs + 1_000)
    environment.advanceTo(baseMs + 1_000 + AUDIO_LAG_MS + 70_000)
    const liveEdgeMicros = (environment.nowMs - AUDIO_LAG_MS) * MICROS_PER_MILLI

    // Act: seek one second before the live edge, then at the live edge
    player.seek(liveEdgeMicros - MICROS_PER_SECOND)
    const beforeEdge = player.state.rewindStatus
    player.seek(liveEdgeMicros)
    const atEdge = player.state.rewindStatus

    // Assert
    expect(beforeEdge).toMatchObject({ key: 'rewindUnavailable', reason: 'nothingBuffered' })
    expect(atEdge).toMatchObject({ key: 'live' })
    expect(player.state.seek.liveEdgeSeconds).toBeCloseTo(liveEdgeMicros / MICROS_PER_SECOND, 6)
    await player.dispose()
  } finally {
    environment.uninstall()
  }
})

test('a live seek before the oldest retained group is unavailable and a seek at the newest group start goes live', async () => {
  // Arrange: audio-only groups followed by 15 s of silence
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  try {
    const session = new AudioOnlySession()
    const player = await audioOnlyPlayer(environment, session)
    const firstMarkMs = 1_759_924_100_000
    await deliverAudio(environment, session, 100n, firstMarkMs - 1_000)
    await deliverAudio(environment, session, 101n, firstMarkMs)
    await deliverAudio(environment, session, 102n, firstMarkMs + 1_000)
    await deliverAudio(environment, session, 103n, firstMarkMs + 2_000)
    environment.advanceTo(firstMarkMs + 2_000 + AUDIO_LAG_MS + 15_000)

    // Act: seek before the timeline's first group, then at the newest group start well before the live edge
    player.seek((firstMarkMs - 5_000) * MICROS_PER_MILLI)
    const beforeOldest = player.state.rewindStatus
    player.seek((firstMarkMs + 2_000) * MICROS_PER_MILLI)
    const atNewest = player.state.rewindStatus

    // Assert
    expect(beforeOldest).toMatchObject({ key: 'rewindUnavailable', reason: 'nothingBuffered' })
    expect(atNewest).toMatchObject({ key: 'live' })
    await player.dispose()
  } finally {
    environment.uninstall()
  }
})

test('a live audio-only skip moves from the live edge through silence', async () => {
  // Arrange: 26 s of 1 s audio groups followed by 15 s of silence
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  try {
    const session = new AudioOnlySession()
    const player = await audioOnlyPlayer(environment, session)
    const lastCaptureMs = 1_759_924_200_000
    const firstMarkMs = lastCaptureMs - 25_000
    await deliverAudio(environment, session, 100n, firstMarkMs - 1_000)
    for (let index = 0; index <= 25; index += 1) {
      await deliverAudio(environment, session, BigInt(101 + index), firstMarkMs + index * 1_000)
    }
    environment.advanceTo(lastCaptureMs + AUDIO_LAG_MS + 15_000)
    const liveEdgeMs = lastCaptureMs + 15_000

    // Act: skip 20 s back from the live edge
    player.skip(-20)

    // Assert: the position is 20 s behind the live edge, not 35 s
    expect(player.state.mode).toBe('review')
    expect(player.state.seek.anchorSeconds).toBeCloseTo((liveEdgeMs - 20_000) / 1_000, 6)
    await player.dispose()
  } finally {
    environment.uninstall()
  }
})

test('a live audio-only skip during long silence lands at the newest closed group and repeats move back', async () => {
  // Arrange: 26 s of 1 s audio groups followed by 15 s of silence
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  try {
    const session = new AudioOnlySession()
    const player = await audioOnlyPlayer(environment, session)
    const lastCaptureMs = 1_759_924_200_000
    const firstMarkMs = lastCaptureMs - 25_000
    await deliverAudio(environment, session, 100n, firstMarkMs - 1_000)
    for (let index = 0; index <= 25; index += 1) {
      await deliverAudio(environment, session, BigInt(101 + index), firstMarkMs + index * 1_000)
    }
    environment.advanceTo(lastCaptureMs + AUDIO_LAG_MS + 15_000)
    const newestClosedStartSeconds = (lastCaptureMs - 1_000) / 1_000

    // Act: skip 10 s back from live three times
    const anchors: number[] = []
    for (let press = 0; press < 3; press += 1) {
      player.skip(-10)
      anchors.push(player.state.seek.anchorSeconds ?? Number.NaN)
    }

    // Assert: the first press lands at the newest closed group start and further presses move back
    expect(player.state.mode).toBe('review')
    expect(anchors[0]).toBeCloseTo(newestClosedStartSeconds, 6)
    expect(anchors[1]).toBeCloseTo(anchors[0]! - 10, 6)
    expect(anchors[2]).toBeCloseTo(anchors[1]! - 10, 6)
    await player.dispose()
  } finally {
    environment.uninstall()
  }
})

test('a live audio-only skip back inside an active open group stays live instead of landing on the closed group', async () => {
  // Arrange: audio group 100 is closed while open group 101 is still receiving sound at live
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  try {
    const session = new AudioOnlySession()
    const player = await audioOnlyPlayer(environment, session)
    const firstMarkMs = 1_759_924_100_000
    await deliverAudio(environment, session, 100n, firstMarkMs - 1_000)
    await deliverAudio(environment, session, 101n, firstMarkMs)
    await deliverAudio(environment, session, 101n, firstMarkMs + 4_000)

    // Act: skip 1 s back from the live edge, inside the open group's received data
    player.skip(-1)

    // Assert: normal skip semantics keep the player live instead of jumping to group 100
    expect(player.state.mode).toBe('live')
    await player.dispose()
  } finally {
    environment.uninstall()
  }
})

test('a paused live skip with only one open group keeps the pause', async () => {
  // Arrange: audio-only broadcast with one retained open group, paused
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  try {
    const session = new AudioOnlySession()
    const player = await audioOnlyPlayer(environment, session)
    const baseMs = 1_759_924_100_000
    await deliverAudio(environment, session, 100n, baseMs - 1_000)
    await deliverAudio(environment, session, 101n, baseMs)
    environment.advanceTo(baseMs + AUDIO_LAG_MS + 2_000)
    player.setPaused(true)

    // Act
    player.skip(-1)

    // Assert
    expect(player.state.paused).toBe(true)
    expect(player.state.rewindStatus).toMatchObject({ key: 'live' })
    await player.dispose()
  } finally {
    environment.uninstall()
  }
})

test('a paused live seek that goes live keeps the pause while goLive resumes', async () => {
  // Arrange: audio-only groups followed by 15 s of silence, paused
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  try {
    const session = new AudioOnlySession()
    const player = await audioOnlyPlayer(environment, session)
    const firstMarkMs = 1_759_924_100_000
    await deliverAudio(environment, session, 100n, firstMarkMs)
    await deliverAudio(environment, session, 101n, firstMarkMs + 1_000)
    environment.advanceTo(firstMarkMs + 1_000 + AUDIO_LAG_MS + 15_000)
    player.setPaused(true)

    // Act: seek to the live edge
    const liveEdgeMicros = (environment.nowMs - AUDIO_LAG_MS) * MICROS_PER_MILLI
    player.seek(liveEdgeMicros)

    // Assert: the seek keeps the pause at live
    expect(player.state).toMatchObject({ mode: 'live', paused: true })

    // Act: an explicit goLive resumes
    player.goLive()

    // Assert
    expect(player.state).toMatchObject({ mode: 'live', paused: false })
    await player.dispose()
  } finally {
    environment.uninstall()
  }
})

test('an eviction during a paused review falls back to live without resuming playback', async () => {
  // Arrange: a paused review whose only closed group is evicted from the relay cache
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  try {
    const session = new AudioOnlySession()
    const player = await audioOnlyPlayer(environment, session)
    const firstMarkMs = 1_759_924_100_000
    await deliverAudio(environment, session, 100n, firstMarkMs - 1_000)
    await deliverAudio(environment, session, 101n, firstMarkMs)
    player.setPaused(true)
    session.fetchFailure = new StreamResetError('INTERNAL_ERROR', 'fetch range evicted')

    // Act: seek to the closed group, which is evicted and leaves no later group to review
    player.seek((firstMarkMs - 1_000) * MICROS_PER_MILLI)
    await flushEnvironment(environment)

    // Assert: the automatic fallback to live keeps the pause
    expect(player.state).toMatchObject({ mode: 'live', paused: true })

    // Act: an explicit goLive resumes
    player.goLive()

    // Assert
    expect(player.state).toMatchObject({ mode: 'live', paused: false })
    await player.dispose()
  } finally {
    environment.uninstall()
  }
})

test('a review of the newest audio group ended by End of Group plays it and returns to live', async () => {
  // Arrange: an audio-only broadcast whose newest group ends with End of Group and stays cached
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  try {
    const session = new ReviewableAudioSession()
    const player = await audioOnlyPlayer(environment, session)
    const baseMs = 1_759_924_100_000
    await deliverAudio(environment, session, 108n, baseMs - 1_000)
    await deliverAudio(environment, session, 109n, baseMs)
    session.deliverEndOfGroup(109n, baseMs)
    await flushEnvironment(environment)
    environment.advanceTo(environment.nowMs + 1_000)
    await flushEnvironment(environment)

    // Act: seek to the ended newest group, then let the review play it
    player.seek(baseMs * MICROS_PER_MILLI)
    const modeAtSeek = player.state.mode
    for (let elapsed = 0; elapsed <= 2_000; elapsed += 100) {
      environment.advanceTo(environment.nowMs + 100)
      await flushEnvironment(environment)
      if (player.state.mode === 'live') {
        break
      }
    }

    // Assert: the ended group was reviewable and the review returned to live after playing
    expect(modeAtSeek).toBe('review')
    expect(player.state.mode).toBe('live')
    expect(session.mediaFetches).toContain('audio 109-109')
    await player.dispose()
  } finally {
    environment.uninstall()
  }
})

test('playingAudioLevel follows the live LOC audio objects at the playout position', async () => {
  // Arrange: two live LOC audio objects with levels, decoded and scheduled on the live clock
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0.04 })
  try {
    const session = new AudioOnlySession()
    const player = await audioOnlyPlayer(environment, session)
    const audioWorker = workers.at(-1)!
    const baseMs = 1_759_924_100_000
    const captureMicros = baseMs * MICROS_PER_MILLI
    const levelA = { level: 20, voiceActivity: true }
    const levelB = { level: 64, voiceActivity: false }
    const beforeAudio = player.playingAudioLevel()
    await deliverAudio(environment, session, 100n, baseMs, levelA)
    await deliverAudio(environment, session, 100n, baseMs + 20, levelB)
    audioWorker.post({
      type: 'audioData',
      audioData: fakeAudioData(48_000, 960),
      captureTimestampMicros: captureMicros
    })
    audioWorker.post({
      type: 'audioData',
      audioData: fakeAudioData(48_000, 960),
      captureTimestampMicros: captureMicros + 20_000
    })

    // Act: the playout position is 10 ms into the first object, then 10 ms into the second
    const startMicros = player.stats().audioCaptureMicros!
    environment.advanceTo(environment.nowMs + Math.round((captureMicros + 10_000 - startMicros) / MICROS_PER_MILLI))
    const duringFirst = player.playingAudioLevel()
    environment.advanceTo(environment.nowMs + 20)
    const duringSecond = player.playingAudioLevel()
    environment.advanceTo(environment.nowMs + 200)
    const stalePosition = player.stats().audioCaptureMicros
    const stale = player.playingAudioLevel()
    player.setPaused(true)
    const paused = player.playingAudioLevel()

    // Assert
    expect(beforeAudio).toBeUndefined()
    expect(duringFirst).toEqual(levelA)
    expect(duringSecond).toEqual(levelB)
    expect(stalePosition).toBeGreaterThan(captureMicros + 20_000 + 100_000)
    expect(stale).toBeUndefined()
    expect(paused).toBeUndefined()
    await player.dispose()
  } finally {
    environment.uninstall()
  }
})

function installReviewAudioDecoderFakes(): () => void {
  const globals = globalThis as Record<string, unknown>
  globals.AudioDecoder = class {
    state = 'configured'
    private readonly output: (audioData: AudioData) => void

    constructor(init: AudioDecoderInit) {
      this.output = init.output
    }

    configure(): void {}

    decode(): void {
      queueMicrotask(() => this.output(fakeAudioData(48_000, 960)))
    }

    close(): void {
      this.state = 'closed'
    }
  }
  globals.EncodedAudioChunk = class {
    constructor(init: object) {
      Object.assign(this, init)
    }
  }
  return () => {
    Reflect.deleteProperty(globals, 'AudioDecoder')
    Reflect.deleteProperty(globals, 'EncodedAudioChunk')
  }
}

const ENDED_GROUP_MS = 1_759_924_100_000

async function playerWithEndedGroup(environment: FakeMediaEnvironment): Promise<LivePlayer> {
  const session = new LevelReviewSession()
  const player = await audioOnlyPlayer(environment, session, audioCatalog('opus'))
  await deliverAudio(environment, session, 108n, ENDED_GROUP_MS - 1_000)
  await deliverAudio(environment, session, 109n, ENDED_GROUP_MS)
  session.deliverEndOfGroup(109n, ENDED_GROUP_MS)
  await flushEnvironment(environment)
  environment.advanceTo(environment.nowMs + 1_000)
  await flushEnvironment(environment)
  return player
}

test('playingAudioLevel follows the fetched audio object level during review', async () => {
  // Arrange: an audio-only broadcast whose ended newest group is fetched with levels
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0.04 })
  const uninstallDecoders = installReviewAudioDecoderFakes()
  try {
    const player = await playerWithEndedGroup(environment)
    const seekAtMs = environment.nowMs

    // Act: seek into the ended group and let the fetched frames decode onto the review clock
    player.seek(ENDED_GROUP_MS * MICROS_PER_MILLI)
    const modeAtSeek = player.state.mode
    await flushEnvironment(environment)
    environment.advanceTo(seekAtMs + 160)
    const modeDuringReview = player.state.mode
    const duringReview = player.playingAudioLevel()
    environment.advanceTo(seekAtMs + 170)
    await flushEnvironment(environment)
    const modeAfterReview = player.state.mode
    const afterReview = player.playingAudioLevel()

    // Assert
    expect(modeAtSeek).toBe('review')
    expect(modeDuringReview).toBe('review')
    expect(duringReview).toEqual({ level: 20, voiceActivity: true })
    expect(modeAfterReview).toBe('live')
    expect(afterReview).toBeUndefined()
    await player.dispose()
  } finally {
    environment.uninstall()
    uninstallDecoders()
  }
})

async function reviewingPlayerInGroup(): Promise<{
  environment: FakeMediaEnvironment
  group: PlaybackGroup
  player: LivePlayer
  uninstall: () => void
}> {
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0.04 })
  const uninstallDecoders = installReviewAudioDecoderFakes()
  const player = await playerWithEndedGroup(environment)
  const seekAtMs = environment.nowMs
  const group = new PlaybackGroup()
  group.add(player)
  group.seek(ENDED_GROUP_MS * MICROS_PER_MILLI)
  await flushEnvironment(environment)
  environment.advanceTo(seekAtMs + 160)
  return {
    environment,
    group,
    player,
    uninstall: () => {
      environment.uninstall()
      uninstallDecoders()
    }
  }
}

test('a player disposed while reviewing leaves its PlaybackGroup and closes the context the group made', async () => {
  // Arrange
  const { environment, group, player, uninstall } = await reviewingPlayerInGroup()
  try {
    expect(group.state.range).toBeDefined()
    expect(player.state.mode).toBe('review')
    expect(environment.audioContexts).toHaveLength(1)
    expect(environment.audioContexts.every((context) => context.lifecycleCalls.length === 0)).toBe(true)

    // Act
    await player.dispose()

    // Assert
    expect(group.state.range).toBeUndefined()
    expect(environment.audioContexts.every((context) => context.lifecycleCalls.includes('close'))).toBe(true)
  } finally {
    uninstall()
  }
})

test('a player removed from its PlaybackGroup while reviewing and then disposed closes the group context at the remove', async () => {
  // Arrange
  const { environment, group, player, uninstall } = await reviewingPlayerInGroup()
  try {
    expect(group.state.range).toBeDefined()
    expect(player.state.mode).toBe('review')
    expect(environment.audioContexts).toHaveLength(1)
    expect(environment.audioContexts.every((context) => context.lifecycleCalls.length === 0)).toBe(true)
    const groupContext = environment.audioContexts[0]

    // Act
    group.remove(player)

    // Assert
    expect(groupContext.lifecycleCalls).toEqual(['close'])

    // Act
    await player.dispose()

    // Assert
    expect(environment.audioContexts.every((context) => context.lifecycleCalls.includes('close'))).toBe(true)
  } finally {
    uninstall()
  }
})

test('a player removed from its PlaybackGroup is heard alone, and through a new group context once added again', async () => {
  // Arrange
  const { environment, group, player, uninstall } = await reviewingPlayerInGroup()
  const contextsMadeBy = async (act: () => void) => {
    const made = environment.audioContexts.length
    act()
    await flushEnvironment(environment)
    environment.advanceTo(environment.nowMs + 160)
    return environment.audioContexts.slice(made)
  }
  try {
    const [groupContext] = environment.audioContexts

    // Act
    const alone = await contextsMadeBy(() => group.remove(player))
    const again = await contextsMadeBy(() => {
      group.add(player)
      group.seek(ENDED_GROUP_MS * MICROS_PER_MILLI)
    })

    // Assert
    expect(groupContext.lifecycleCalls).toEqual(['close'])
    expect(alone).toHaveLength(1)
    expect(again).toHaveLength(1)
    expect(again[0].lifecycleCalls).toEqual([])
    expect(alone[0].bufferSampleRates.length).toBeGreaterThan(0)
    expect(again[0].bufferSampleRates.length).toBeGreaterThan(0)
    await player.dispose()
    expect(environment.audioContexts.map(({ lifecycleCalls }) => lifecycleCalls)).toEqual([
      ['close'],
      ['close'],
      ['close']
    ])
  } finally {
    uninstall()
  }
})

test('a player its delivery observer takes out of the PlaybackGroup during a group seek leaves no context open', async () => {
  // Arrange: a live player heard in review once, then live again with a video switch pending
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0.04 })
  const uninstallDecoders = installReviewAudioDecoderFakes()
  ;(globalThis as Record<string, unknown>).VideoDecoder = { isConfigSupported: async () => ({ supported: true }) }
  try {
    const session = new SwitchableVideoSession()
    const group = new PlaybackGroup()
    let removes = false
    const player: LivePlayer = new LivePlayer({
      container: new FakePictureContainer() as unknown as HTMLElement,
      deliveryObserver: {
        ...UNOBSERVED_DELIVERIES,
        forget: () => {
          if (removes) {
            removes = false
            group.remove(player)
          }
        }
      }
    })
    await player.start(session.session, ['room'])
    session.open(CATALOG_TRACK_NAME)[0].deliver(1n, switchableVideoCatalog())
    await flushEnvironment(environment)
    await deliverAudio(environment, session, 110n, ENDED_GROUP_MS + 1_000)
    session.open('timeline')[0].deliver(
      1n,
      JSON.stringify([
        [0, [109, 0], ENDED_GROUP_MS],
        [1_000, [110, 0], ENDED_GROUP_MS + 1_000]
      ])
    )
    await flushEnvironment(environment)
    group.add(player)
    group.seek(ENDED_GROUP_MS * MICROS_PER_MILLI)
    await flushEnvironment(environment)
    const [groupContext] = environment.audioContexts
    expect(groupContext.lifecycleCalls).toEqual([])
    group.goLive()
    await player.selectVideoTrack(session.open('video').length > 0 ? 'video2' : 'video')

    // Act
    removes = true
    group.seek(ENDED_GROUP_MS * MICROS_PER_MILLI)
    await flushEnvironment(environment)
    await player.dispose()

    // Assert
    expect(removes).toBe(false)
    expect(environment.audioContexts.every(({ lifecycleCalls }) => lifecycleCalls.includes('close'))).toBe(true)
  } finally {
    environment.uninstall()
    uninstallDecoders()
  }
})

class LevelReviewSession extends AudioOnlySession {
  override async fetch(_namespace: string[], track: string, start: MoqLocation, end: MoqLocation): Promise<MoqFetch> {
    this.mediaFetches.push(`${track} ${start.groupId}-${end.groupId}`)
    const objects: ReceivedObject[] = []
    for (let groupId = start.groupId; groupId <= end.groupId; groupId += 1n) {
      for (let objectId = 0n; objectId < 2n; objectId += 1n) {
        const captureMicros = 1_759_924_100_000_000 + Number(objectId) * 20_000
        objects.push({
          groupId,
          subgroupId: 0n,
          objectId,
          objectStatus: undefined,
          objectPayload: new Uint8Array([1]),
          objectPayloadLength: 1,
          locHeader: buildLocHeader({
            timestampMicros: captureMicros,
            audioLevel: objectId === 0n ? { level: 20, voiceActivity: true } : { level: 64, voiceActivity: false }
          })
        })
      }
    }
    return {
      async *[Symbol.asyncIterator]() {
        yield* objects
      }
    } as unknown as MoqFetch
  }
}

function switchableVideoCatalog(): string {
  const video = { name: 'video', packaging: 'loc', role: 'video', isLive: true, codec: 'vp8', altGroup: 1 }
  return JSON.stringify({
    version: 'draft-02',
    tracks: [
      video,
      { ...video, name: 'video2' },
      ...JSON.parse(audioCatalog('opus')).tracks,
      { name: 'timeline', packaging: 'mediatimeline', depends: ['video', 'video2', 'audio'], isLive: true }
    ]
  })
}

class SwitchableVideoSession extends LevelReviewSession {
  override async subscribeCurrentGroup(
    namespace: string[],
    track: string,
    options?: MoqSubscribeGroupStartOptions
  ): Promise<MoqSubscription> {
    const subscription = await super.subscribeCurrentGroup(namespace, track, options)
    return Object.assign(subscription, {
      async *events() {},
      async *groups() {},
      setForward: async () => {},
      requestNewGroup: async () => {}
    })
  }

  override async subscribe(
    namespace: string[],
    track: string,
    options?: MoqSubscribeGroupStartOptions
  ): Promise<MoqSubscription> {
    return Object.assign(await super.subscribe(namespace, track, options), { setForward: async () => {} })
  }

  override async fetch(namespace: string[], track: string, start: MoqLocation, end: MoqLocation): Promise<MoqFetch> {
    if (track === 'audio') {
      return super.fetch(namespace, track, start, end)
    }
    return { async *[Symbol.asyncIterator]() {} } as unknown as MoqFetch
  }
}

class ReviewableAudioSession extends AudioOnlySession {
  override async fetch(_namespace: string[], track: string, start: MoqLocation, end: MoqLocation): Promise<MoqFetch> {
    this.mediaFetches.push(`${track} ${start.groupId}-${end.groupId}`)
    const objects: ReceivedObject[] = []
    for (let groupId = start.groupId; groupId <= end.groupId; groupId += 1n) {
      objects.push({
        groupId,
        subgroupId: 0n,
        objectId: 0n,
        objectStatus: undefined,
        objectPayload: new Uint8Array([1]),
        objectPayloadLength: 1,
        locHeader: buildLocHeader({ timestampMicros: Number(groupId - 109n) * 1_000_000 + 1_759_924_100_000_000 })
      })
    }
    return {
      async *[Symbol.asyncIterator]() {
        yield* objects
      }
    } as unknown as MoqFetch
  }
}
test('a PlaybackGroup seek at the newest group start goes live with its player', async () => {
  // Arrange: an audio-only player in a group during a silent gap after its newest group
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  try {
    const session = new AudioOnlySession()
    const player = await audioOnlyPlayer(environment, session)
    const firstMarkMs = 1_759_924_100_000
    await deliverAudio(environment, session, 100n, firstMarkMs - 1_000)
    await deliverAudio(environment, session, 101n, firstMarkMs)
    await deliverAudio(environment, session, 102n, firstMarkMs + 1_000)
    environment.advanceTo(firstMarkMs + 1_000 + AUDIO_LAG_MS + 15_000)
    const group = new PlaybackGroup()
    group.add(player)

    // Act
    group.seek((firstMarkMs + 1_000) * MICROS_PER_MILLI)

    // Assert
    expect(group.state.mode).toBe('live')
    await player.dispose()
  } finally {
    environment.uninstall()
  }
})

test('a PlaybackGroup skip back from live during silence lands on the newest closed group', async () => {
  // Arrange: an audio-only player in a group during a silent gap after its newest group
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  try {
    const session = new AudioOnlySession()
    const player = await audioOnlyPlayer(environment, session)
    const firstMarkMs = 1_759_924_100_000
    await deliverAudio(environment, session, 100n, firstMarkMs - 1_000)
    await deliverAudio(environment, session, 101n, firstMarkMs)
    await deliverAudio(environment, session, 102n, firstMarkMs + 1_000)
    environment.advanceTo(firstMarkMs + 1_000 + AUDIO_LAG_MS + 15_000)
    const group = new PlaybackGroup()
    group.add(player)

    // Act: skip 10 s back from the live edge while the newest group is idle
    group.skip(-10)

    // Assert: the skip lands at the newest closed group's start in review rather than going live
    expect(group.state.mode).toBe('review')
    expect(group.state.positionMicros).toBeCloseTo(firstMarkMs * MICROS_PER_MILLI, 0)
    expect(player.state.mode).toBe('review')
    await player.dispose()
  } finally {
    environment.uninstall()
  }
})

async function flushMicrotasks(): Promise<void> {
  for (let index = 0; index < 100; index += 1) {
    await Promise.resolve()
  }
}

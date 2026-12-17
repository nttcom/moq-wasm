import { expect, test } from '@playwright/test'
import { RequestError, RequestErrorCode } from '../../core/requestError'
import type { MoqSubscribeGroupStartOptions, MoqSubscription } from '../../core/session'
import { settle } from '../../testing/settle'
import { CATALOG_TRACK_NAME } from '../catalog'
import { LivePlayer } from './livePlayer'
import { FakeMediaEnvironment } from './testing/fakeMediaEnvironment'
import { FakePictureContainer, installFakePictureDocument } from './testing/fakePictureDocument'
import { FakeTextTrackSession } from './testing/fakeTextTrackSession'
import { collectFakeWorkers } from './testing/fakeWorker'

const PAGE_GLOBALS = ['ResizeObserver', 'HTMLMediaElement', 'VideoDecoder'] as const

collectFakeWorkers()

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

async function flushMicrotasks(): Promise<void> {
  for (let index = 0; index < 100; index += 1) {
    await Promise.resolve()
  }
}

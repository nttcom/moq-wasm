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
import { FakeMediaSource, fakeMediaSourceAt, installFakeMediaSource } from '../testing/fakeMediaSource'
import { fmp4Fragment, fmp4InitSegment } from '../testing/fmp4Fixtures'
import { BroadcastCatalog } from './broadcastCatalog'
import { UNOBSERVED_DELIVERIES } from './deliveryObserver'
import { LivePlayer } from './livePlayer'
import { PlaybackGroup } from './playbackGroup'
import { FakeMediaEnvironment, fakeAudioData } from './testing/fakeMediaEnvironment'
import { FakeSession, receivedObject } from './testing/fakeSession'
import {
  FakePictureContainer,
  type FakePictureElement,
  installFakePictureDocument
} from './testing/fakePictureDocument'
import { FakeTextTrackSession, textObject } from './testing/fakeTextTrackSession'
import { collectFakeWorkers } from './testing/fakeWorker'
import { FIRST_ENCODED_AT_MS, timeline, timelineAt, timelineObject, vodTracks } from './testing/mediaTimelineFixtures'

const PAGE_GLOBALS = ['ResizeObserver', 'HTMLMediaElement', 'VideoDecoder', 'MediaStreamTrackGenerator'] as const

const cleanups: (() => void)[] = []
test.afterEach(() => cleanups.splice(0).forEach((cleanup) => cleanup()))

function installEnvironment(outputLatencySeconds = 0): FakeMediaEnvironment {
  const environment = FakeMediaEnvironment.install({ outputLatencySeconds })
  cleanups.push(() => environment.uninstall())
  return environment
}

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
  // Node 22, which CI runs, has no `Uint8Array.fromBase64`.
  Uint8Array.fromBase64 ??= (text) => Uint8Array.from(atob(text), (char) => char.charCodeAt(0))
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
  private readonly answers = new Map<string, (error?: Error) => void>()

  answer(track: string, error?: Error): void {
    this.answers.get(track)?.(error)
  }

  async subscribeCurrentGroup(
    namespace: string[],
    track: string,
    options: MoqSubscribeGroupStartOptions = {}
  ): Promise<MoqSubscription> {
    this.sent.push(track)
    if (track !== CATALOG_TRACK_NAME) {
      await new Promise<void>((answered, refused) => {
        this.answers.set(track, (error) => {
          if (error) {
            refused(error)
          } else {
            answered()
          }
        })
      })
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

/// Longer than the 2 bytes of a skipped silence.
const AUDIO_PAYLOAD = new Uint8Array([1, 2, 3])

/// A session whose audio SUBSCRIBE streams live LOC objects with capture timestamps.
class AudioOnlySession extends FakeTextTrackSession {
  private readonly audioQueue: ReceivedObject[] = []
  private readonly audioWaiters: (() => void)[] = []
  readonly mediaFetches: string[] = []
  fetchFailure: Error | undefined

  deliverAudio(
    groupId: bigint,
    captureMs: number,
    audioLevel?: { level: number; voiceActivity: boolean },
    payload = AUDIO_PAYLOAD
  ): void {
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

test('with the media timeline SUBSCRIBE held, the video and audio SUBSCRIBEs are already sent', async () => {
  // Arrange / Act: the catalog arrives and every SUBSCRIBE it starts is held
  const session = new HoldingSession()
  const player = await startedPlayer(session, catalog())

  // Assert
  expect(session.sent).toEqual([CATALOG_TRACK_NAME, 'timeline', 'video', 'audio'])
  for (const track of ['timeline', 'video', 'audio']) {
    session.answer(track)
  }
  await player.dispose()
})

test('with the video SUBSCRIBE held, the audio SUBSCRIBE is already sent', async () => {
  // Arrange: the catalog arrived and the media timeline SUBSCRIBE was answered
  const session = new HoldingSession()
  const player = await startedPlayer(session, catalog())
  session.answer('timeline')
  await settle()

  // Act: the audio SUBSCRIBE is answered while the video SUBSCRIBE stays held
  session.answer('audio')
  await settle()

  // Assert
  expect(session.sent).toEqual([CATALOG_TRACK_NAME, 'timeline', 'video', 'audio'])
  expect(session.open('audio').map(({ track }) => track)).toEqual(['audio'])
  expect(session.open('video')).toEqual([])
  session.answer('video')
  await player.dispose()
})

for (const ending of ['dispose', 'stop'] as const) {
  test(`${ending} while the media timeline SUBSCRIBE is held ends and leaves no video or audio subscription open`, async () => {
    // Arrange: the catalog's SUBSCRIBEs are in flight
    const session = new HoldingSession()
    const player = await startedPlayer(session, catalog())

    // Act
    const ended = player[ending]()
    session.answer('timeline')
    session.answer('video')
    session.answer('audio')
    await ended

    // Assert
    expect(session.open('video')).toEqual([])
    expect(session.open('audio')).toEqual([])
  })
}

for (const [failed, playing] of [
  ['video', 'audio'],
  ['audio', 'video']
] as const) {
  test(`a catalog whose ${failed} SUBSCRIBE is refused keeps the ${playing} track subscribed`, async () => {
    // Arrange: the catalog's SUBSCRIBEs are in flight and the playing track was answered
    const session = new HoldingSession()
    const player = await startedPlayer(session, catalog())
    session.answer('timeline')
    session.answer(playing)
    await settle()

    // Act: the other SUBSCRIBE is refused
    session.answer(
      failed,
      new RequestError('SUBSCRIBE_ERROR', {
        errorCode: RequestErrorCode.TrackDoesNotExist,
        reasonPhrase: 'track does not exist'
      })
    )
    await settle()

    // Assert
    expect(session.open(playing).map(({ track }) => track)).toEqual([playing])
    expect(session.open(failed)).toEqual([])
    expect(
      playing === 'video' ? player.state.delivery.liveVideoDeliveryId : player.state.delivery.liveAudioDeliveryId
    ).toBeDefined()
    await player.dispose()
  })
}

test('stop while one catalog SUBSCRIBE has failed waits for the media timeline SUBSCRIBE before leaving none open', async () => {
  // Arrange: a CMAF player whose catalog starts the media timeline SUBSCRIBE and a video SUBSCRIBE that fails to open
  const session = new HoldingSession()
  const player = new LivePlayer({ container: new FakePictureContainer() as unknown as HTMLElement })
  await player.setPackaging('cmaf')
  await player.start(session.session, ['room'])
  session.open(CATALOG_TRACK_NAME)[0].deliver(
    1n,
    JSON.stringify({
      version: 'draft-02',
      tracks: [
        { name: 'video', packaging: 'loc', role: 'video', isLive: true },
        { name: 'video_cmaf', packaging: 'cmaf', role: 'video', isLive: true, codec: 'avc1.42001f', initRef: 'i' },
        { name: 'timeline', packaging: 'mediatimeline', depends: ['video'], isLive: true }
      ],
      initDataList: [{ id: 'i', type: 'inline', data: 'AAAA' }]
    })
  )
  await settle()
  session.answer('video_cmaf')
  await settle()

  // Act: the player stops while the media timeline SUBSCRIBE is held, then the timeline is answered
  const stopped = player.stop()
  await settle()
  session.answer('timeline')
  await stopped
  await settle()

  // Assert
  expect(session.open('timeline')).toEqual([])
})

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
  const environment = installEnvironment()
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

for (const restart of ['the same player', 'a new player'] as const) {
  test(`${restart} started while the catalog SUBSCRIBE of a stopped one is unanswered sends no second one`, async () => {
    // Arrange
    const session = new FakeTextTrackSession()
    session.holdNextSubscribe()
    const container = () => new FakePictureContainer() as unknown as HTMLElement
    const first = new LivePlayer({ container: container() })
    const firstStart = first.start(session.session, ['room'])
    await settle()
    await first.stop()
    const second = restart === 'the same player' ? first : new LivePlayer({ container: container() })

    // Act
    const secondStart = second.start(session.session, ['room'])
    await settle()
    const sentBeforeTheAnswer = session.subscriptions.length
    session.releaseSubscribe()
    await Promise.all([firstStart, secondStart])

    // Assert: the stopped SUBSCRIBE is accepted and unsubscribed before the next is sent
    expect(sentBeforeTheAnswer).toBe(0)
    expect(session.subscriptions.map(({ closed }) => closed)).toEqual([true, false])
  })
}

test('given tracks refused with TrackDoesNotExist wait for the publisher and subscribe once it appears', async () => {
  // Arrange: the publisher is absent when the player starts with given tracks
  const environment = installEnvironment()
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
})

test('given tracks keep the playing kind subscribed while retrying only the absent kind', async () => {
  // Arrange: video is published and audio is absent
  const environment = installEnvironment()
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
})

for (const ending of ['stop', 'dispose'] as const) {
  test(`${ending} while waiting for given tracks ends the retry`, async () => {
    // Arrange: the player is waiting for an absent given-tracks publisher
    const environment = installEnvironment()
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
  })
}

test('player stats report the frames per second its video presented over the last second', async () => {
  // Arrange: a live video track presented through a video element
  const environment = installEnvironment()
  const globals = globalThis as Record<string, unknown>
  globals.MediaStreamTrackGenerator = class {
    readonly writable = { getWriter: () => ({ desiredSize: 1, write: async () => {} }) }
  }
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
})

test('player stats count the frames drawn onto a canvas', async () => {
  // Arrange: a live video track presented through a canvas, as without MediaStreamTrackGenerator
  const environment = installEnvironment()
  const session = new FakeTextTrackSession()
  const player = new LivePlayer({
    container: new FakePictureContainer() as unknown as HTMLElement,
    livePicture: 'canvas'
  })
  await player.start(session.session, ['room'], {
    video: [{ name: 'video', label: 'video', role: 'video', isLive: true }]
  })
  await flushMicrotasks()
  const [videoWorker] = workers

  // Act: decode 30 frames per second for two seconds, past the warm-up of the playout clock
  const startedAt = environment.nowMs
  for (let index = 0; index <= 60; index += 1) {
    environment.advanceTo(startedAt + (index * 1_000) / 30)
    videoWorker.post({
      type: 'frame',
      frame: { timestamp: environment.nowMs * MICROS_PER_MILLI, displayWidth: 640, displayHeight: 360, close() {} },
      groupId: 0n,
      objectId: BigInt(index),
      receivedAtUnixMs: environment.nowMs
    })
    environment.advanceTo(environment.nowMs)
  }
  const fps = player.stats().videoFramesPerSecond

  // Assert
  expect(fps).toBe(30)
  await player.dispose()
})

test('setDeliveryTimeout subscribes the playing video and audio again with the new timeout', async () => {
  // Arrange
  installEnvironment()
  const session = new FakeTextTrackSession()
  const player = new LivePlayer({ container: new FakePictureContainer() as unknown as HTMLElement })
  await player.start(session.session, ['room'], {
    video: [{ name: 'video', label: 'video', role: 'video', isLive: true }],
    audio: [{ name: 'audio', label: 'audio', role: 'audio', isLive: true }]
  })
  await flushMicrotasks()
  const before = [...session.subscriptions]

  // Act
  await player.setDeliveryTimeout(500)

  // Assert
  expect(before.map(({ track, closed }) => [track, closed])).toEqual([
    ['video', true],
    ['audio', true]
  ])
  expect(
    session.subscriptions.slice(before.length).map(({ track, options }) => [track, options.deliveryTimeoutMs])
  ).toEqual([
    ['video', 500],
    ['audio', 500]
  ])
  await player.dispose()
})

/// Its subscriptions also report their objects as events and in groups, as live video subscriptions are read.
class LiveVideoSession extends FakeTextTrackSession {
  override async subscribeCurrentGroup(
    namespace: string[],
    track: string,
    options?: MoqSubscribeGroupStartOptions
  ): Promise<MoqSubscription> {
    const subscription = await super.subscribeCurrentGroup(namespace, track, options)
    return Object.assign(subscription, {
      async *events() {
        for await (const object of subscription) {
          yield { kind: 'object' as const, object }
        }
      },
      async *groups() {
        for await (const object of subscription) {
          yield {
            groupId: object.groupId,
            async *[Symbol.asyncIterator]() {
              yield object
            }
          } as unknown as MoqGroup
        }
      },
      async requestNewGroup() {},
      async endBeforeGroup() {}
    })
  }
}

type SlowDecoderPlayback = {
  session: LiveVideoSession
  environment: FakeMediaEnvironment
  /// Delivers objects of `groupId` for 2.4 s while the decoder falls further behind.
  fallBehind(track: string, groupId: bigint): Promise<void>
}

/// Plays the highest of three renditions, past the 3 s the player lets it settle.
async function withSlowDecoder(run: (playback: SlowDecoderPlayback) => Promise<void>): Promise<void> {
  const environment = installEnvironment()
  const session = new LiveVideoSession()
  const player = new LivePlayer({ container: new FakePictureContainer() as unknown as HTMLElement })
  const rendition = { role: 'video' as const, isLive: true, altGroup: 1 }
  await player.start(session.session, ['room'], {
    video: [
      { ...rendition, name: 'high', label: 'high', bitrate: 4_000_000 },
      { ...rendition, name: 'middle', label: 'middle', bitrate: 2_000_000 },
      { ...rendition, name: 'low', label: 'low', bitrate: 500_000 }
    ]
  })
  await flushMicrotasks()
  environment.advanceTo(environment.nowMs + 4_000)
  let queued = 0
  await run({
    session,
    environment,
    fallBehind: async (track, groupId) => {
      for (let step = 0; step < 4; step += 1) {
        queued += 30
        workers[0].post({ type: 'decodeLag', lagMs: 1_000, queued })
        session.open(track)[0].deliver(groupId, 'frame', BigInt(queued))
        await flushMicrotasks()
        environment.advanceTo(environment.nowMs + 600)
      }
    }
  })
  await player.dispose()
}

test('a video decoder reporting a growing backlog switches to the rendition below', async () => {
  // Arrange
  await withSlowDecoder(async ({ session, fallBehind }) => {
    // Act
    await fallBehind('high', 1n)

    // Assert
    expect(session.open('middle')).toHaveLength(1)
  })
})

test('the backlog of the rendition being left does not step down the one switched to', async () => {
  // Arrange: the new rendition starts at group 3, since group 2 of the old one came first
  await withSlowDecoder(async ({ session, environment, fallBehind }) => {
    await fallBehind('high', 1n)
    session.open('high')[0].deliver(2n, 'frame', 0n)
    await flushMicrotasks()
    const middle = session.open('middle')[0]
    middle.deliver(2n, 'frame', 0n)
    await flushMicrotasks()

    // Act: the old one plays on past the settling of the new one
    environment.advanceTo(environment.nowMs + 3_000)
    await fallBehind('high', 2n)
    middle.deliver(3n, 'frame', 0n)
    await flushMicrotasks()

    // Assert
    expect(session.open('low')).toHaveLength(0)
  })
})

test('independent sync holds no decoded frame back in the video decoder', async () => {
  // Arrange: a minimum buffer the decoder holds frames for
  installEnvironment()
  const player = new LivePlayer({ container: new FakePictureContainer() as unknown as HTMLElement })
  const [videoWorker] = workers
  const holdMs = () =>
    (videoWorker.messages as { type: string; holdMs?: number }[]).filter(({ type }) => type === 'config').at(-1)?.holdMs
  player.setBufferPolicy({ minimumMs: 500, maximumMs: Infinity })
  const synced = holdMs()!

  // Act
  player.setAudioVideoSync('independent')
  const independent = holdMs()
  player.setAudioVideoSync('synced')

  // Assert
  expect(synced).toBeGreaterThan(0)
  expect(independent).toBe(0)
  expect(holdMs()).toBe(synced)
  await player.dispose()
})

test('a live seek after the replayable window aged out goes live at its edge and is unavailable before it', async () => {
  // Arrange: an audio-only broadcast whose only observed groups aged out of the 60 s window
  const environment = installEnvironment()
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
})

test('a live seek before the oldest retained group is unavailable and a seek at the newest group start goes live', async () => {
  // Arrange: audio-only groups followed by 15 s of silence
  const environment = installEnvironment()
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
})

test('a live audio-only skip moves from the live edge through silence', async () => {
  // Arrange: 26 s of 1 s audio groups followed by 15 s of silence
  const environment = installEnvironment()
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
})

test('a live audio-only skip during long silence lands at the newest closed group and repeats move back', async () => {
  // Arrange: 26 s of 1 s audio groups followed by 15 s of silence
  const environment = installEnvironment()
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
})

test('a live audio-only skip back inside an active open group stays live instead of landing on the closed group', async () => {
  // Arrange: audio group 100 is closed while open group 101 is still receiving sound at live
  const environment = installEnvironment()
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
})

test('a paused live skip with only one open group keeps the pause', async () => {
  // Arrange: audio-only broadcast with one retained open group, paused
  const environment = installEnvironment()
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
})

test('a paused live seek that goes live keeps the pause while goLive resumes', async () => {
  // Arrange: audio-only groups followed by 15 s of silence, paused
  const environment = installEnvironment()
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
})

test('an eviction during a paused review falls back to live without resuming playback', async () => {
  // Arrange: a paused review whose only closed group is evicted from the relay cache
  const environment = installEnvironment()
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
})

test('a review of the newest audio group ended by End of Group plays it and returns to live', async () => {
  // Arrange: an audio-only broadcast whose newest group ends with End of Group and stays cached
  const environment = installEnvironment()
  const configured = installReviewAudioDecoderFakes()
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
  // The catalog lists no audio fields, so the review decodes it as live playback would.
  expect(configured).toEqual([{ codec: 'opus', sampleRate: 48_000, numberOfChannels: 1 }])
  await player.dispose()
})

test('playingAudioLevel follows the live LOC audio objects at the playout position', async () => {
  // Arrange: two live LOC audio objects with levels, decoded and scheduled on the live clock
  const environment = installEnvironment(0.04)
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
})

test('the end of a group that arrives in a skipped silence does not make the silence an arrival gap', async () => {
  // Arrange
  const environment = installEnvironment(0.04)
  const session = new AudioOnlySession()
  const player = await audioOnlyPlayer(environment, session, audioCatalog('opus'))
  const baseMs = 1_759_924_100_000
  const silence = new Uint8Array([0x48])
  await deliverAudio(environment, session, 100n, baseMs)

  // Act: the silence begins in the next group, ahead of the end of this one, and is told again 400 ms later
  environment.advanceTo(environment.nowMs + 20)
  session.deliverAudio(101n, baseMs + 20, undefined, silence)
  await flushEnvironment(environment)
  environment.advanceTo(environment.nowMs + 10)
  session.deliverEndOfGroup(100n, baseMs)
  await flushEnvironment(environment)
  environment.advanceTo(environment.nowMs + 390)
  session.deliverAudio(101n, baseMs + 420, undefined, silence)
  await flushEnvironment(environment)

  // Assert
  expect(player.stats().maxArrivalGapMs.audio).toBe(20)
  await player.dispose()
})

/// Returns the configurations the fake decoders receive.
function installReviewAudioDecoderFakes(): AudioDecoderConfig[] {
  const configured: AudioDecoderConfig[] = []
  const globals = globalThis as Record<string, unknown>
  globals.AudioDecoder = class {
    state = 'configured'
    private readonly output: (audioData: AudioData) => void

    constructor(init: AudioDecoderInit) {
      this.output = init.output
    }

    configure(config: AudioDecoderConfig): void {
      configured.push(config)
    }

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
  cleanups.push(() => {
    Reflect.deleteProperty(globals, 'AudioDecoder')
    Reflect.deleteProperty(globals, 'EncodedAudioChunk')
  })
  return configured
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
  const environment = installEnvironment(0.04)
  installReviewAudioDecoderFakes()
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
})

async function reviewingPlayerInGroup(): Promise<{
  environment: FakeMediaEnvironment
  group: PlaybackGroup
  player: LivePlayer
}> {
  const environment = installEnvironment(0.04)
  installReviewAudioDecoderFakes()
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
    player
  }
}

test('a player disposed while reviewing leaves its PlaybackGroup and closes the context the group made', async () => {
  // Arrange
  const { environment, group, player } = await reviewingPlayerInGroup()
  expect(group.state.range).toBeDefined()
  expect(player.state.mode).toBe('review')
  expect(environment.audioContexts).toHaveLength(1)
  expect(environment.audioContexts.every((context) => context.lifecycleCalls.length === 0)).toBe(true)

  // Act
  await player.dispose()

  // Assert
  expect(group.state.range).toBeUndefined()
  expect(environment.audioContexts.every((context) => context.lifecycleCalls.includes('close'))).toBe(true)
})

test('a player removed from its PlaybackGroup while reviewing and then disposed closes the group context at the remove', async () => {
  // Arrange
  const { environment, group, player } = await reviewingPlayerInGroup()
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
})

test('a player removed from its PlaybackGroup is heard alone, and through a new group context once added again', async () => {
  // Arrange
  const { environment, group, player } = await reviewingPlayerInGroup()
  const contextsMadeBy = async (act: () => void) => {
    const made = environment.audioContexts.length
    act()
    await flushEnvironment(environment)
    environment.advanceTo(environment.nowMs + 160)
    return environment.audioContexts.slice(made)
  }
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
})

test('a player its delivery observer takes out of the PlaybackGroup during a group seek leaves no context open', async () => {
  // Arrange: a live player heard in review once, then live again with a video switch pending
  const environment = installEnvironment(0.04)
  installReviewAudioDecoderFakes()
  ;(globalThis as Record<string, unknown>).VideoDecoder = { isConfigSupported: async () => ({ supported: true }) }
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
})

test('a rendition its publisher ends before it takes over leaves the selection on the playing one', async () => {
  // Arrange: a switch to the other rendition of the altGroup, before its first object
  const { environment, session, player, playing, other } = await switchingPlayer(new SwitchableVideoSession())
  const picked = player.state.selectedVideoTrack

  // Act
  session.open(other)[0].end({ code: 'TRACK_ENDED', reason: '' })
  await flushEnvironment(environment)

  // Assert
  expect([picked, player.state.selectedVideoTrack]).toEqual([other, playing])
  await player.dispose()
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
          objectPayload: AUDIO_PAYLOAD,
          objectPayloadLength: AUDIO_PAYLOAD.byteLength,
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

test('setDeliveryTimeout during a pending switch subscribes the rendition picked and keeps it selected', async () => {
  // Arrange: a switch to the other rendition of the altGroup, before its first object
  const { environment, session, player, other } = await switchingPlayer(new SwitchableVideoSession())

  // Act
  await player.setDeliveryTimeout(500)
  await flushEnvironment(environment)

  // Assert
  const subscribed = [...session.open('video'), ...session.open('video2')]
  expect([
    player.state.selectedVideoTrack,
    subscribed.map(({ track, options }) => [track, options.deliveryTimeoutMs])
  ]).toEqual([other, [[other, 500]]])
  await player.dispose()
})

test('turning the video off during a pending switch keeps the rendition picked', async () => {
  // Arrange: a switch to the other rendition of the altGroup, before its first object
  const { session, player, other } = await switchingPlayer(new SwitchableVideoSession())

  // Act
  await player.setVideoEnabled(false)
  await player.setVideoEnabled(true)

  // Assert
  const subscribed = [...session.open('video'), ...session.open('video2')]
  expect([player.state.selectedVideoTrack, subscribed.map(({ track }) => track)]).toEqual([other, [other]])
  await player.dispose()
})

test('a rendition that takes over while setDeliveryTimeout unsubscribes does not keep the old timeout', async () => {
  // Arrange
  const session = new HandOverSession()
  const { environment, player, other } = await switchingPlayer(session)
  session.onVideoClose = () => session.deliverIncoming()

  // Act
  await player.setDeliveryTimeout(500)
  await flushEnvironment(environment)

  // Assert
  expect(session.open(other).map(({ options }) => options.deliveryTimeoutMs)).toEqual([500])
  await player.dispose()
})

async function switchingPlayer(session: SwitchableVideoSession) {
  const environment = installEnvironment()
  ;(globalThis as Record<string, unknown>).VideoDecoder = { isConfigSupported: async () => ({ supported: true }) }
  const player = new LivePlayer({ container: new FakePictureContainer() as unknown as HTMLElement })
  await player.start(session.session, ['room'])
  session.open(CATALOG_TRACK_NAME)[0].deliver(1n, switchableVideoCatalog())
  await flushEnvironment(environment)
  const playing = player.state.selectedVideoTrack
  const other = playing === 'video' ? 'video2' : 'video'
  await player.selectVideoTrack(other)
  return { environment, session, player, playing, other }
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

/// Calls `onVideoClose` while the first video subscription is being unsubscribed, and
/// `deliverIncoming` sends the first object of the rendition switched to.
class HandOverSession extends SwitchableVideoSession {
  onVideoClose = () => {}
  deliverIncoming = () => {}
  private videoSubscribes = 0

  override async subscribeCurrentGroup(
    namespace: string[],
    track: string,
    options?: MoqSubscribeGroupStartOptions
  ): Promise<MoqSubscription> {
    const subscription = await super.subscribeCurrentGroup(namespace, track, options)
    if (!track.startsWith('video')) {
      return subscription
    }
    this.videoSubscribes += 1
    const close = subscription.close.bind(subscription)
    if (this.videoSubscribes === 1) {
      return Object.assign(subscription, {
        close: async () => {
          this.onVideoClose()
          await flushMicrotasks()
          await close()
        }
      })
    }
    if (this.videoSubscribes > 2) {
      return subscription
    }
    const first = Promise.withResolvers<void>()
    this.deliverIncoming = first.resolve
    return Object.assign(subscription, {
      async *groups() {
        await first.promise
        yield {
          groupId: 2n,
          async *[Symbol.asyncIterator]() {
            yield textObject(2n, 'key frame')
          }
        }
      }
    })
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
  const environment = installEnvironment()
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
})

test('a PlaybackGroup skip back from live during silence lands on the newest closed group', async () => {
  // Arrange: an audio-only player in a group during a silent gap after its newest group
  const environment = installEnvironment()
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
})

function vodCatalog(withTimeline = true): string {
  const tracks = [...vodTracks(4_000), ...(withTimeline ? [timeline('timeline', ['video', 'audio'])] : [])]
  return JSON.stringify({ version: 'draft-02', tracks })
}

class VodSession extends FakeTextTrackSession {
  readonly timelineFetches: { namespace: string[]; start: MoqLocation; end: MoqLocation; keys: unknown }[] = []
  fetchObjects: ReceivedObject[] = []
  fetchRejection: Error | undefined
  fetchStreamError: Error | undefined
  holdFetch = false
  private releaseFetch: (() => void) | undefined

  constructor() {
    super()
    this.largest = { groupId: 1n, objectId: 0n }
  }

  releaseTimeline(objects: ReceivedObject[]): void {
    this.holdFetch = false
    this.fetchObjects = objects
    this.releaseFetch?.()
  }

  async fetch(
    namespace: string[],
    track: string,
    start: MoqLocation,
    end: MoqLocation,
    options: { keys?: unknown } = {}
  ): Promise<MoqFetch> {
    if (track !== 'timeline') {
      return {
        async *[Symbol.asyncIterator]() {}
      } as unknown as MoqFetch
    }
    this.timelineFetches.push({ namespace, start, end, keys: options.keys })
    if (this.holdFetch) {
      await new Promise<void>((resolve) => {
        this.releaseFetch = resolve
      })
    }
    if (this.fetchRejection) {
      throw this.fetchRejection
    }
    const objects = this.fetchObjects
    const streamError = this.fetchStreamError
    return {
      async *[Symbol.asyncIterator]() {
        yield* objects
        if (streamError) {
          throw streamError
        }
      }
    } as unknown as MoqFetch
  }
}

async function startedVodPlayer(session: VodSession, withTimeline = true, flush = settle): Promise<LivePlayer> {
  const player = new LivePlayer({ container: new FakePictureContainer() as unknown as HTMLElement })
  await player.start(session.session, ['room'])
  session.open(CATALOG_TRACK_NAME)[0].deliver(1n, vodCatalog(withTimeline))
  await flush()
  return player
}

function startedVodPlayerIn(environment: FakeMediaEnvironment, session: VodSession): Promise<LivePlayer> {
  return startedVodPlayer(session, true, () => flushEnvironment(environment))
}

const TIMELINE_DOCUMENT = timelineObject(100, 101)

test('a media timeline is subscribed and fetched in the namespace its catalog entry names', async () => {
  // Arrange
  const session = new VodSession()
  session.fetchObjects = [textObject(1n, TIMELINE_DOCUMENT)]
  const player = new LivePlayer({ container: new FakePictureContainer() as unknown as HTMLElement })
  await player.start(session.session, ['room'])
  const tracks = [...vodTracks(4_000), { ...timeline('timeline', ['video', 'audio']), namespace: 'source/camera' }]

  // Act
  session.open(CATALOG_TRACK_NAME)[0].deliver(1n, JSON.stringify({ version: 'draft-02', tracks }))
  await settle()

  // Assert
  expect(session.open('timeline')[0].namespace).toEqual(['source', 'camera'])
  expect(session.timelineFetches.map(({ namespace }) => namespace)).toEqual([['source', 'camera']])
  await player.dispose()
})

test('a catalog update that moves the tracks to another namespace subscribes them there', async () => {
  // Arrange: the live video, audio and media timeline of the catalog's namespace
  const session = new FakeTextTrackSession()
  const player = new LivePlayer({ container: new FakePictureContainer() as unknown as HTMLElement })
  await player.start(session.session, ['room'])
  session.open(CATALOG_TRACK_NAME)[0].deliver(1n, catalog())
  await settle()
  const moved = JSON.parse(catalog())
  for (const track of moved.tracks) {
    track.namespace = 'room/camera'
  }

  // Act
  session.open(CATALOG_TRACK_NAME)[0].deliver(2n, JSON.stringify(moved))
  await settle()

  // Assert: one subscription of each, all in the new namespace
  for (const track of ['video', 'audio', 'timeline']) {
    expect(session.open(track).map(({ namespace }) => namespace)).toEqual([['room', 'camera']])
  }
  await player.dispose()
})

/// A CMAF recording whose first group's media FETCH is answered and no later one.
class CmafRecordingSession extends VodSession {
  constructor(private readonly emptyTrack?: string) {
    super()
  }

  override fetch(...args: Parameters<VodSession['fetch']>): Promise<MoqFetch> {
    const [, track, start] = args
    if (track === 'timeline') {
      return super.fetch(...args)
    }
    if (start.groupId > 100n) {
      return new Promise(() => {})
    }
    const objects = track === this.emptyTrack ? [] : [receivedObject(start.groupId, 0n)]
    return Promise.resolve({
      async *[Symbol.asyncIterator]() {
        yield* objects
      }
    } as unknown as MoqFetch)
  }
}

async function cmafRecordingPlayer(
  environment: FakeMediaEnvironment,
  session = new CmafRecordingSession(),
  lastGroup = 101
): Promise<{ player: LivePlayer; elements: FakePictureElement[] }> {
  const durationMs = (lastGroup - 99) * 2_000
  session.fetchObjects = [textObject(1n, timelineObject(100, lastGroup))]
  const container = new FakePictureContainer()
  const player = new LivePlayer({ container: container as unknown as HTMLElement })
  await player.start(session.session, ['room'])
  await player.setPackaging('cmaf')
  const cmafVideo = {
    ...vodTracks(durationMs)[0],
    name: 'video_cmaf',
    packaging: 'cmaf',
    codec: 'avc1.42001f',
    initRef: 'video'
  }
  const cmafAudio = {
    ...vodTracks(durationMs)[1],
    name: 'audio_cmaf',
    packaging: 'cmaf',
    codec: 'mp4a.40.2',
    initRef: 'audio'
  }
  const depends = ['video', 'audio', 'video_cmaf', 'audio_cmaf']
  const catalogText = JSON.stringify({
    version: 'draft-02',
    tracks: [...vodTracks(durationMs), cmafVideo, cmafAudio, timeline('timeline', depends)],
    initDataList: [
      { id: 'video', type: 'inline', data: 'AAAA' },
      { id: 'audio', type: 'inline', data: 'AAAA' }
    ]
  })
  session.open(CATALOG_TRACK_NAME)[0].deliver(1n, catalogText)
  await flushEnvironment(environment)
  return { player, elements: container.prepended }
}

/// The element the review appends to.
function reviewElement(elements: FakePictureElement[]): FakePictureElement {
  const element = elements.find((candidate) => candidate.getAttribute())
  expect(element).toBeDefined()
  return element!
}

test('a PlaybackGroup holds its position until its CMAF players show a frame, each waiting paused', async () => {
  // Arrange
  installFakeMediaSource()
  const environment = installEnvironment()
  const first = await cmafRecordingPlayer(environment)
  const second = await cmafRecordingPlayer(environment)
  const group = new PlaybackGroup()
  group.add(first.player)
  group.add(second.player)
  await flushEnvironment(environment)
  const startMicros = group.state.positionMicros!

  // Act: only the first player's element shows its frame
  environment.advanceTo(environment.nowMs + 650)
  void reviewElement(first.elements).play()
  reviewElement(first.elements).presentFrame()
  await flushEnvironment(environment)
  const held = { position: group.state.positionMicros, paused: reviewElement(first.elements).paused }
  reviewElement(second.elements).presentFrame()
  environment.advanceTo(environment.nowMs + 650)

  // Assert: then both play, and the clock has run 650 ms less the 150 ms lead
  expect(held).toEqual({ position: startMicros, paused: true })
  expect([first, second].map(({ elements }) => reviewElement(elements).paused)).toEqual([false, false])
  expect(group.state.positionMicros).toBe(startMicros + 500 * MICROS_PER_MILLI)
  void first.player.dispose()
  void second.player.dispose()
})

/// Two CMAF players of one recording in a group, and where the group holds its position.
async function cmafPlayerPair(environment: FakeMediaEnvironment, emptyTrack?: 'video_cmaf' | 'audio_cmaf') {
  const first = await cmafRecordingPlayer(environment)
  const second = await cmafRecordingPlayer(environment, new CmafRecordingSession(emptyTrack))
  const group = new PlaybackGroup()
  group.add(first.player)
  group.add(second.player)
  await flushEnvironment(environment)
  const dispose = () => Promise.all([first.player.dispose(), second.player.dispose()])
  return { first, second, group, startMicros: group.state.positionMicros!, dispose }
}

for (const emptyTrack of ['video_cmaf', 'audio_cmaf'] as const) {
  test(`a PlaybackGroup does not wait for a CMAF player whose first window has no ${emptyTrack}`, async () => {
    // Arrange
    installFakeMediaSource()
    const environment = installEnvironment()
    const { first, group, startMicros, dispose } = await cmafPlayerPair(environment, emptyTrack)

    // Act: the other player's element shows its frame
    reviewElement(first.elements).presentFrame()
    environment.advanceTo(environment.nowMs + 650)

    // Assert: 650 ms less the 150 ms lead
    expect(group.state.positionMicros).toBe(startMicros + 500 * MICROS_PER_MILLI)
    void dispose()
  })
}

test('a PlaybackGroup does not wait for a CMAF player whose element fails', async () => {
  // Arrange
  installFakeMediaSource()
  const environment = installEnvironment()
  const { first, second, group, startMicros, dispose } = await cmafPlayerPair(environment)

  // Act
  reviewElement(first.elements).presentFrame()
  reviewElement(second.elements).dispatchEvent(new Event('error'))
  environment.advanceTo(environment.nowMs + 650)

  // Assert
  expect(group.state.positionMicros).toBe(startMicros + 500 * MICROS_PER_MILLI)
  void dispose()
})

test('a PlaybackGroup waits 2 s for a CMAF element that shows no frame', async () => {
  // Arrange: the second player's element never shows one, as with audio that does not reach the position
  installFakeMediaSource()
  const environment = installEnvironment()
  const { first, group, startMicros, dispose } = await cmafPlayerPair(environment)
  reviewElement(first.elements).presentFrame()

  // Act
  environment.advanceTo(environment.nowMs + 1_999)
  const held = group.state.positionMicros
  environment.advanceTo(environment.nowMs + 651)

  // Assert
  expect(held).toBe(startMicros)
  expect(group.state.positionMicros).toBe(startMicros + 500 * MICROS_PER_MILLI)
  void dispose()
})

test('a PlaybackGroup does not wait for the frame callback of a CMAF element playing in a hidden tab', async () => {
  // Arrange
  installFakeMediaSource()
  const environment = installEnvironment()
  const { first, second, group, startMicros, dispose } = await cmafPlayerPair(environment)
  reviewElement(first.elements).presentFrame()
  Object.assign(document, { hidden: true })

  // Act
  reviewElement(second.elements).dispatchEvent(new Event('playing'))
  environment.advanceTo(environment.nowMs + 650)

  // Assert
  expect(group.state.positionMicros).toBe(startMicros + 500 * MICROS_PER_MILLI)
  void dispose()
})

test('a seek while the MediaSource of the review before is opening does not leave the group held', async () => {
  // Arrange: the media after group 100 is answered on demand, and once reviewing, so are the MediaSources
  class SeekedCmafSession extends CmafRecordingSession {
    readonly heldFetches: (() => void)[] = []
    override fetch(...args: Parameters<VodSession['fetch']>): Promise<MoqFetch> {
      const [namespace, track, start, end] = args
      if (track === 'timeline' || start.groupId <= 100n) {
        return super.fetch(...args)
      }
      const answered = { ...start, groupId: 100n }
      return new Promise((resolve) =>
        this.heldFetches.push(() => resolve(super.fetch(namespace, track, answered, end)))
      )
    }
  }
  installFakeMediaSource()
  const environment = installEnvironment()
  const session = new SeekedCmafSession()
  // 62 s, so the review's windows do not reach the end, which releases the clock too
  const { player } = await cmafRecordingPlayer(environment, session, 130)
  const group = new PlaybackGroup()
  group.add(player)
  await flushEnvironment(environment)
  const heldOpens: (() => void)[] = []
  const open = FakeMediaSource.prototype.open
  FakeMediaSource.prototype.open = function (this: FakeMediaSource) {
    heldOpens.push(() => open.call(this))
  }
  cleanups.push(() => (FakeMediaSource.prototype.open = open))
  const finishOpens = async () => {
    heldOpens.splice(0).forEach((finish) => finish())
    await flushEnvironment(environment)
  }
  const targetMicros = (FIRST_ENCODED_AT_MS + 10_500) * MICROS_PER_MILLI

  // Act: seek again while the review's MediaSource opens, and let it open before the new review's media arrives
  group.seek((FIRST_ENCODED_AT_MS + 500) * MICROS_PER_MILLI)
  await flushEnvironment(environment)
  group.seek(targetMicros)
  await flushEnvironment(environment)
  await finishOpens()
  session.heldFetches.splice(0).forEach((answer) => answer())
  await flushEnvironment(environment)
  await finishOpens()
  environment.advanceTo(environment.nowMs + 2_000)
  environment.advanceTo(environment.nowMs + 650)

  // Assert
  expect(group.state.positionMicros).toBe(targetMicros + 500 * MICROS_PER_MILLI)
  void player.dispose()
})

for (const order of ['the replaced review first', 'the new review first'] as const) {
  test(`a review replaced while its MediaSource opens leaves no element taken, opening ${order}`, async () => {
    // Arrange: a review of group 100 whose MediaSource has not opened yet
    installFakeMediaSource()
    const environment = installEnvironment()
    const { player, elements } = await cmafRecordingPlayer(environment, new CmafRecordingSession(), 130)
    const heldOpens: (() => void)[] = []
    const open = FakeMediaSource.prototype.open
    FakeMediaSource.prototype.open = function (this: FakeMediaSource) {
      heldOpens.push(() => open.call(this))
    }
    cleanups.push(() => (FakeMediaSource.prototype.open = open))
    player.seek((FIRST_ENCODED_AT_MS + 500) * MICROS_PER_MILLI)
    await flushEnvironment(environment)

    // Act: a second review's media arrives, then both MediaSources open
    player.seek((FIRST_ENCODED_AT_MS + 1_500) * MICROS_PER_MILLI)
    await flushEnvironment(environment)
    if (order === 'the new review first') {
      heldOpens.reverse()
    }
    for (const finish of heldOpens) {
      finish()
      await flushEnvironment(environment)
    }

    // Assert
    expect(heldOpens).toHaveLength(2)
    expect(elements.filter((element) => element.getAttribute())).toHaveLength(1)
    void player.dispose()
  })
}

/// Lets the element buffer everything appended to it, up to `endSeconds`.
function finishAppends(element: FakePictureElement, endSeconds: number): void {
  const { sourceBuffers } = fakeMediaSourceAt(element.getAttribute()!)!
  while (sourceBuffers.some((buffer) => buffer.updating)) {
    sourceBuffers.filter((buffer) => buffer.updating).forEach((buffer) => buffer.finishAppend(endSeconds))
  }
}

for (const seconds of [4, 0.5]) {
  test(`a CMAF recording with ${seconds} s buffered ends once its element has played it`, async () => {
    // Arrange: the recording's only window is fetched and being appended
    installFakeMediaSource()
    const environment = installEnvironment()
    const { player, elements } = await cmafRecordingPlayer(environment, new CmafRecordingSession(), 100)
    const element = reviewElement(elements)
    const endedWhileAppending = player.state.ended

    // Act
    finishAppends(element, seconds)
    environment.advanceTo(environment.nowMs + 1_000)
    await flushEnvironment(environment)
    const playing = { ended: player.state.ended, paused: element.paused }
    element.ended = true
    environment.advanceTo(environment.nowMs + 200)
    await flushEnvironment(environment)

    // Assert
    expect([endedWhileAppending, playing, player.state.ended]).toEqual([false, { ended: false, paused: false }, true])
    void player.dispose()
  })
}

test('a paused CMAF recording whose last group cannot be played ends without waiting for the review before', async () => {
  // Arrange: a review of group 100, paused; group 101 is then served without its first object
  class CutLastGroupSession extends CmafRecordingSession {
    serveLastGroup = false
    override fetch(...args: Parameters<VodSession['fetch']>): Promise<MoqFetch> {
      const [, track, start] = args
      if (track === 'timeline' || start.groupId <= 100n || !this.serveLastGroup) {
        return super.fetch(...args)
      }
      return Promise.resolve({
        async *[Symbol.asyncIterator]() {
          yield receivedObject(start.groupId, 1n)
        }
      } as unknown as MoqFetch)
    }
  }
  installFakeMediaSource()
  const environment = installEnvironment()
  const session = new CutLastGroupSession()
  const { player } = await cmafRecordingPlayer(environment, session)
  player.setPaused(true)
  session.serveLastGroup = true

  // Act
  player.seek((FIRST_ENCODED_AT_MS + 2_500) * MICROS_PER_MILLI)
  await flushEnvironment(environment)
  environment.advanceTo(environment.nowMs + 2_000)
  await flushEnvironment(environment)

  // Assert
  expect(player.state.ended).toBe(true)
  void player.dispose()
})

test('resuming a CMAF review whose element ran out does not start it over', async () => {
  // Arrange: the review shows its picture, then the element plays out before the next window comes
  installFakeMediaSource()
  const environment = installEnvironment()
  const { player, elements } = await cmafRecordingPlayer(environment)
  const element = reviewElement(elements)
  element.presentFrame()
  element.ended = true
  player.setPaused(true)
  const playsBefore = element.playCalls

  // Act: `play` on an ended element seeks to its start
  player.setPaused(false)

  // Assert
  expect(element.playCalls).toBe(playsBefore)
  void player.dispose()
})

test('a CMAF player seeked while paused stays paused once it shows its frame', async () => {
  // Arrange
  installFakeMediaSource()
  const environment = installEnvironment()
  const { player, elements } = await cmafRecordingPlayer(environment)
  player.setPaused(true)

  // Act
  player.seek((FIRST_ENCODED_AT_MS + 500) * MICROS_PER_MILLI)
  await flushEnvironment(environment)
  void reviewElement(elements).play()
  reviewElement(elements).presentFrame()

  // Assert
  expect(reviewElement(elements).paused).toBe(true)
  void player.dispose()
})

test('a CMAF rewind fetches the groups of another broadcast’s audio by their decode times', async () => {
  // Arrange: audio group 500 starts with video group 100, and so on every 2 s, fragments stamped with capture times
  const audioTimescale = 48_000
  const audioObjects = Array.from({ length: 10 }, (_, index) => {
    const captureMs = FIRST_ENCODED_AT_MS + index * 2_000
    const fragment = fmp4Fragment((BigInt(captureMs) * BigInt(audioTimescale)) / 1_000n)
    return { ...receivedObject(BigInt(500 + index), 0n), objectPayload: fragment, objectPayloadLength: fragment.length }
  })
  class OtherAudioSession extends FakeTextTrackSession {
    readonly mediaFetches: string[] = []
    override subscribe(namespace: string[], track: string): Promise<MoqSubscription> {
      if (track === 'audio_cmaf') {
        return new FakeSession(undefined, audioObjects).subscribe(namespace, track)
      }
      return super.subscribe(namespace, track)
    }
    async trackStatus(): Promise<MoqLocation | undefined> {
      return undefined
    }
    async fetch(_namespace: string[], track: string, start: MoqLocation, end: MoqLocation): Promise<MoqFetch> {
      this.mediaFetches.push(`${track} ${start.groupId}-${end.groupId}`)
      return {
        async *[Symbol.asyncIterator]() {
          await new Promise(() => {})
        }
      } as unknown as MoqFetch
    }
  }
  const environment = installEnvironment()
  const session = new OtherAudioSession()
  const player = new LivePlayer({ container: new FakePictureContainer() as unknown as HTMLElement })
  await player.start(session.session, ['room'])
  await player.setPackaging('cmaf')
  const track = (name: string, role: string, namespace?: string) => ({
    name,
    namespace,
    role,
    isLive: true,
    packaging: name.endsWith('_cmaf') ? 'cmaf' : 'loc',
    ...(name === 'audio_cmaf' && { codec: 'mp4a.40.2', initRef: 'audio' })
  })
  const catalogText = JSON.stringify({
    version: 'draft-02',
    tracks: [
      track('video', 'video'),
      track('video_cmaf', 'video'),
      track('audio', 'audio', 'room/other'),
      track('audio_cmaf', 'audio', 'room/other'),
      timeline('timeline', ['video', 'video_cmaf'])
    ],
    initDataList: [{ id: 'audio', type: 'inline', data: btoa(String.fromCharCode(...fmp4InitSegment(audioTimescale))) }]
  })
  session.open(CATALOG_TRACK_NAME)[0].deliver(1n, catalogText)
  await flushEnvironment(environment)
  session.open('timeline')[0].deliver(1n, timelineObject(100, 109))
  await flushEnvironment(environment)

  // Act
  player.seek((FIRST_ENCODED_AT_MS + 6_000) * MICROS_PER_MILLI)
  await flushEnvironment(environment)

  // Assert
  expect(session.mediaFetches).toContain('audio_cmaf 503-503')
  void player.dispose()
})

test('a VOD media timeline status stays not loaded while its FETCH is pending, then loads and becomes seekable', async () => {
  // Arrange
  const session = new VodSession()
  session.holdFetch = true
  const player = await startedVodPlayer(session)

  // Assert: pending
  expect(player.state.mediaTimelineStatus).toEqual({
    key: 'mediaTimelineNotLoaded',
    text: 'Media timeline not loaded yet',
    state: 'idle'
  })
  expect(player.state.seek.seekable).toBe(false)

  // Act
  session.releaseTimeline([textObject(1n, TIMELINE_DOCUMENT)])
  await settle()

  // Assert: loaded
  expect(player.state.mediaTimelineStatus).toEqual({
    key: 'mediaTimelineLoaded',
    text: 'Media timeline loaded',
    state: 'ok'
  })
  expect(player.state.seek.seekable).toBe(true)
})

type MediaTimelineFailure = {
  name: string
  message?: string
  withTimeline?: boolean
  arrange: (session: VodSession) => void
  afterCatalog?: (session: VodSession) => Promise<void>
}

const MEDIA_TIMELINE_FAILURES: MediaTimelineFailure[] = [
  {
    name: 'a refused SUBSCRIBE',
    message: 'SUBSCRIBE_ERROR 4: track does not exist',
    arrange: (session) => {
      session.absentTracks.add('timeline')
    }
  },
  {
    name: 'a refused FETCH',
    message: 'fetch refused',
    arrange: (session) => {
      session.fetchRejection = new Error('fetch refused')
    }
  },
  {
    name: 'a FETCH stream that throws',
    message: 'fetch stream failed',
    arrange: (session) => {
      session.fetchObjects = []
      session.fetchStreamError = new Error('fetch stream failed')
    }
  },
  {
    name: 'an empty FETCH',
    message: 'the FETCH returned no object',
    arrange: (session) => {
      session.fetchObjects = []
    }
  },
  {
    name: 'a FETCH of an object without a payload',
    message: 'the FETCH returned no object',
    arrange: (session) => {
      session.fetchObjects = [textObject(1n, '')]
    }
  },
  {
    name: 'a track without an object',
    message: 'the track has no object',
    arrange: (session) => {
      session.largest = undefined
    }
  },
  {
    name: 'a record without its wallclock',
    message: 'a media timeline record has no presentation time or wallclock',
    arrange: (session) => {
      session.fetchObjects = [textObject(1n, '[[0,[100,0]]]')]
    }
  },
  {
    name: 'a malformed document',
    arrange: (session) => {
      session.fetchObjects = [textObject(1n, '{')]
    }
  },
  {
    name: 'a document with no groups',
    message: 'the media timeline lists no group of the played track',
    arrange: (session) => {
      session.fetchObjects = [textObject(1n, '[]')]
    }
  },
  {
    name: 'a FETCH refused after PUBLISH_DONE',
    message: 'fetch refused',
    arrange: (session) => {
      session.holdFetch = true
    },
    afterCatalog: async (session) => {
      session.open('timeline')[0].end({ code: 'TRACK_ENDED', reason: 'recording ended' })
      await settle()
      session.fetchRejection = new Error('fetch refused')
      session.releaseTimeline([])
    }
  },
  {
    name: 'a catalog without a timeline',
    message: 'the catalog lists no media timeline for its tracks',
    withTimeline: false,
    arrange: () => {}
  }
]

for (const { name, message, withTimeline = true, arrange, afterCatalog } of MEDIA_TIMELINE_FAILURES) {
  test(`a VOD media timeline failure from ${name} is reported and leaves the timeline unseekable`, async () => {
    // Arrange
    const session = new VodSession()
    session.fetchObjects = [textObject(1n, TIMELINE_DOCUMENT)]
    arrange(session)
    const player = await startedVodPlayer(session, withTimeline)
    if (afterCatalog) {
      await afterCatalog(session)
      await settle()
    }

    // Assert
    expect(player.state.mediaTimelineStatus).toMatchObject({
      key: 'mediaTimelineError',
      state: 'error',
      ...(message ? { text: `Media timeline error: ${message}`, message } : {})
    })
    expect(player.state.seek.seekable).toBe(false)
  })
}

test('start with a shared BroadcastCatalog resolves when the media timeline SUBSCRIBE is refused', async () => {
  // Arrange
  const session = new VodSession()
  session.absentTracks.add('timeline')
  const catalog = new BroadcastCatalog(session.session, ['room'])
  await catalog.start()
  session.open(CATALOG_TRACK_NAME)[0].deliver(1n, vodCatalog())
  await settle()
  const player = new LivePlayer({ container: new FakePictureContainer() as unknown as HTMLElement })

  // Act
  await player.start(session.session, ['room'], catalog)
  await settle()

  // Assert
  expect(player.state.mediaTimelineStatus).toMatchObject({
    key: 'mediaTimelineError',
    message: 'SUBSCRIBE_ERROR 4: track does not exist'
  })
  await catalog.close()
})

test('a malformed media timeline document arriving after a loaded one leaves the loaded status', async () => {
  // Arrange
  const session = new VodSession()
  session.fetchObjects = [textObject(1n, TIMELINE_DOCUMENT)]
  const player = await startedVodPlayer(session)
  expect(player.state.mediaTimelineStatus.key).toBe('mediaTimelineLoaded')

  // Act
  session.open('timeline')[0].deliver(2n, '{')
  await settle()

  // Assert
  expect(player.state.mediaTimelineStatus).toMatchObject({ key: 'mediaTimelineLoaded', state: 'ok' })
  expect(player.state.seek.seekable).toBe(true)
})

test('a later media timeline document that lists no group turns the loaded status into an error', async () => {
  // Arrange
  const session = new VodSession()
  session.fetchObjects = [textObject(1n, TIMELINE_DOCUMENT)]
  const player = await startedVodPlayer(session)

  // Act
  session.open('timeline')[0].deliver(2n, '[]')
  await settle()

  // Assert
  expect(player.state.seek.seekable).toBe(false)
  expect(player.state.mediaTimelineStatus.key).toBe('mediaTimelineError')
})

for (const { fetched, objects } of [
  { fetched: 'an older document', objects: [textObject(1n, timelineAt([[90, FIRST_ENCODED_AT_MS - 10_000]]))] },
  { fetched: 'nothing', objects: [] }
]) {
  test(`a live media timeline document that arrives before its FETCH returns ${fetched} stays in use`, async () => {
    // Arrange: the FETCH of object 0 is pending
    const session = new VodSession()
    session.holdFetch = true
    const statuses: string[] = []
    const player = new LivePlayer({
      container: new FakePictureContainer() as unknown as HTMLElement,
      callbacks: { onStateChange: () => statuses.push(player.state.mediaTimelineStatus.key) }
    })
    await player.start(session.session, ['room'])
    session.open(CATALOG_TRACK_NAME)[0].deliver(1n, vodCatalog())
    await settle()

    // Act
    session.open('timeline')[0].deliver(1n, timelineObject(110, 111), 1n)
    await settle()
    session.releaseTimeline(objects)
    await settle()

    // Assert
    expect(player.state.seek).toMatchObject({
      seekable: true,
      broadcastStartSeconds: FIRST_ENCODED_AT_MS / 1_000
    })
    expect(statuses).not.toContain('mediaTimelineError')
  })
}

test('a VOD media timeline whose FETCH completes after PUBLISH_DONE still loads', async () => {
  // Arrange: the FETCH is pending
  const session = new VodSession()
  session.holdFetch = true
  const statuses: string[] = []
  const player = new LivePlayer({
    container: new FakePictureContainer() as unknown as HTMLElement,
    callbacks: { onStateChange: () => statuses.push(player.state.mediaTimelineStatus.key) }
  })
  await player.start(session.session, ['room'])
  session.open(CATALOG_TRACK_NAME)[0].deliver(1n, vodCatalog())
  await settle()

  // Act
  session.open('timeline')[0].end({ code: 'TRACK_ENDED', reason: 'recording ended' })
  await settle()
  session.releaseTimeline([textObject(1n, TIMELINE_DOCUMENT)])
  await settle()

  // Assert
  expect(player.state.mediaTimelineStatus.key).toBe('mediaTimelineLoaded')
  expect(player.state.seek.seekable).toBe(true)
  expect(statuses).not.toContain('mediaTimelineError')
})

test('a malformed live media timeline document does not keep the older one of the FETCH from loading', async () => {
  // Arrange: the FETCH is pending
  const session = new VodSession()
  session.holdFetch = true
  const player = await startedVodPlayer(session)

  // Act
  session.open('timeline')[0].deliver(2n, '{')
  await settle()
  session.releaseTimeline([textObject(1n, TIMELINE_DOCUMENT)])
  await settle()

  // Assert
  expect(player.state.mediaTimelineStatus.key).toBe('mediaTimelineLoaded')
  expect(player.state.seek.seekable).toBe(true)
})

test('a catalog that no longer lists the media timeline still pending reports the failure', async () => {
  // Arrange
  const session = new VodSession()
  session.holdFetch = true
  const player = await startedVodPlayer(session)

  // Act
  session.open(CATALOG_TRACK_NAME)[0].deliver(2n, vodCatalog(false))
  await settle()

  // Assert
  expect(player.state.mediaTimelineStatus.key).toBe('mediaTimelineError')
})

test('stop called from onStateChange as a new catalog lists the media timeline sends no SUBSCRIBE for it', async () => {
  // Arrange: the first catalog lists no media timeline
  const session = new VodSession()
  let failed = false
  let stopped: Promise<void> | undefined
  const player = new LivePlayer({
    container: new FakePictureContainer() as unknown as HTMLElement,
    callbacks: {
      onStateChange: () => {
        const { key } = player.state.mediaTimelineStatus
        failed ||= key === 'mediaTimelineError'
        if (failed && key === 'mediaTimelineNotLoaded') {
          stopped ??= player.stop()
        }
      }
    }
  })
  await player.start(session.session, ['room'])
  session.open(CATALOG_TRACK_NAME)[0].deliver(1n, vodCatalog(false))
  await settle()

  // Act
  session.open(CATALOG_TRACK_NAME)[0].deliver(2n, vodCatalog())
  await settle()
  await stopped

  // Assert
  expect(stopped).toBeDefined()
  expect(session.subscriptions.map(({ track }) => track)).toEqual([CATALOG_TRACK_NAME])
})

test('stopping and starting after a media timeline failure loads the timeline', async () => {
  // Arrange
  const session = new VodSession()
  session.absentTracks.add('timeline')
  const player = await startedVodPlayer(session)
  expect(player.state.mediaTimelineStatus.key).toBe('mediaTimelineError')

  // Act
  session.absentTracks.delete('timeline')
  session.fetchObjects = [textObject(1n, TIMELINE_DOCUMENT)]
  await player.stop()
  expect(player.state.mediaTimelineStatus.key).toBe('mediaTimelineNotLoaded')
  await player.start(session.session, ['room'])
  session.open(CATALOG_TRACK_NAME)[0].deliver(1n, vodCatalog())
  await settle()

  // Assert
  expect(player.state.mediaTimelineStatus).toMatchObject({ key: 'mediaTimelineLoaded', state: 'ok' })
  expect(player.state.seek.seekable).toBe(true)
})

test('a live broadcast whose catalog lists no media timeline stays not loaded', async () => {
  // Arrange
  const session = new FakeTextTrackSession()
  const player = new LivePlayer({ container: new FakePictureContainer() as unknown as HTMLElement })
  await player.start(session.session, ['room'])

  // Act
  session.open(CATALOG_TRACK_NAME)[0].deliver(
    1n,
    JSON.stringify({
      version: 'draft-02',
      tracks: [
        { name: 'video', packaging: 'loc', role: 'video', isLive: true },
        { name: 'audio', packaging: 'loc', role: 'audio', isLive: true }
      ]
    })
  )
  await settle()

  // Assert
  expect(player.state.mediaTimelineStatus).toEqual({
    key: 'mediaTimelineNotLoaded',
    text: 'Media timeline not loaded yet',
    state: 'idle'
  })
})

test('a PlaybackGroup of two VOD players ends after the range of the one whose media timeline loaded', async () => {
  // Arrange
  const environment = installEnvironment()
  const failedSession = new VodSession()
  failedSession.absentTracks.add('timeline')
  const loadedSession = new VodSession()
  loadedSession.fetchObjects = [textObject(1n, TIMELINE_DOCUMENT)]
  const failed = await startedVodPlayerIn(environment, failedSession)
  const loaded = await startedVodPlayerIn(environment, loadedSession)
  const group = new PlaybackGroup()
  group.add(failed)
  group.add(loaded)
  await flushEnvironment(environment)
  expect(group.state.mode).toBe('review')

  // Act
  environment.advanceTo(environment.nowMs + 5_000)
  await flushEnvironment(environment)

  // Assert
  expect(group.state).toMatchObject({ ended: true, paused: true })
})

test('a catalog that cannot be decrypted is reported as catalogError', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const player = new LivePlayer({ container: new FakePictureContainer() as unknown as HTMLElement })
  await player.start(fake.session, ['room'])

  // Act
  fake.open(CATALOG_TRACK_NAME)[0].outcome('missing-key')
  await settle()

  // Assert
  expect(player.state.catalogStatus).toMatchObject({ key: 'catalogError' })
})

test('a PlaybackGroup does not end while a live player whose media timeline failed is in it', async () => {
  // Arrange
  const environment = installEnvironment()
  const vodSession = new VodSession()
  vodSession.fetchObjects = [textObject(1n, TIMELINE_DOCUMENT)]
  const liveSession = new FakeTextTrackSession()
  const live = new LivePlayer({ container: new FakePictureContainer() as unknown as HTMLElement })
  await live.start(liveSession.session, ['room'])
  liveSession.open(CATALOG_TRACK_NAME)[0].deliver(1n, catalog())
  await flushEnvironment(environment)
  liveSession.open('timeline')[0].end({ code: 'TRACK_ENDED', reason: 'left' })
  await flushEnvironment(environment)
  expect(live.state.mediaTimelineStatus).toMatchObject({
    key: 'mediaTimelineError',
    message: 'the publisher ended the media timeline before a document arrived: left'
  })
  const group = new PlaybackGroup()
  group.add(await startedVodPlayerIn(environment, vodSession))
  group.add(live)
  await flushEnvironment(environment)

  // Act
  environment.advanceTo(environment.nowMs + 5_000)
  await flushEnvironment(environment)

  // Assert
  expect(group.state.ended).toBe(false)
})

test('a PlaybackGroup waits for a VOD player whose media timeline is pending until it fails', async () => {
  // Arrange
  const environment = installEnvironment()
  const loadedSession = new VodSession()
  loadedSession.fetchObjects = [textObject(1n, TIMELINE_DOCUMENT)]
  const pendingSession = new VodSession()
  pendingSession.holdFetch = true
  const loaded = await startedVodPlayerIn(environment, loadedSession)
  const pending = await startedVodPlayerIn(environment, pendingSession)
  const group = new PlaybackGroup()
  group.add(loaded)
  group.add(pending)
  await flushEnvironment(environment)

  // Act
  environment.advanceTo(environment.nowMs + 5_000)
  await flushEnvironment(environment)

  // Assert
  expect(group.state.ended).toBe(false)

  // Act: the pending FETCH ends without the document
  pendingSession.releaseTimeline([])
  await flushEnvironment(environment)
  environment.advanceTo(environment.nowMs + 500)

  // Assert
  expect(group.state.ended).toBe(true)
})

async function flushMicrotasks(): Promise<void> {
  for (let index = 0; index < 100; index += 1) {
    await Promise.resolve()
  }
}

test('a video priority that is not an integer from 0 to 255 is refused', () => {
  // Arrange
  const player = new LivePlayer({ container: new FakePictureContainer() as unknown as HTMLElement })

  for (const priority of [undefined, -1, 1.5, 256]) {
    // Act / Assert
    expect(() => player.setVideoPriority(priority as number)).toThrow(RangeError)
  }
})

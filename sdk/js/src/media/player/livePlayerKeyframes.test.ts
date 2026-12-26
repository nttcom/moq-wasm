import { expect, test } from '@playwright/test'
import { RequestError, RequestErrorCode } from '../../core/requestError'
import type {
  MoqFetch,
  MoqGroup,
  MoqLocation,
  MoqSubscribeGroupStartOptions,
  MoqSubscription,
  ReceivedObject,
  StreamResetCode
} from '../../core/session'
import { StreamResetError } from '../../core/session'
import { CATALOG_TRACK_NAME, type MediaCatalogTrack } from '../catalog'
import { TIMESTAMP_ID } from '../internal/loc'
import { LivePlayer, type LivePlayerOptions } from './livePlayer'
import { FakeMediaEnvironment } from './testing/fakeMediaEnvironment'
import { FakePictureContainer, installFakePictureDocument } from './testing/fakePictureDocument'
import { receivedObject } from './testing/fakeSession'
import { collectFakeWorkers } from './testing/fakeWorker'

const KEYFRAME_FILTERS = [{ on: 'objectId', ranges: [[0, 0]] }]
const MICROS_PER_MILLI = 1_000

/// Group `n` starts at capture second `n`.
const capturedKeyframe = (groupId: bigint): ReceivedObject => ({
  ...receivedObject(groupId, 0n),
  locHeader: [{ id: TIMESTAMP_ID, value: { varint: Number(groupId) * 1_000 * MICROS_PER_MILLI } }]
})

type Delivered = { object: ReceivedObject } | { reset: StreamResetCode }

/// Records each SUBSCRIBE and what the player then asks of it; `deliver` sends
/// an object to the newest subscription of a track.
class LiveSession {
  readonly subscribes: { method: string; track: string; rangeFilters: unknown; closed: boolean }[] = []
  readonly newGroupRequests: string[] = []
  refusesFilters = false
  readonly isOpen = true
  private readonly sinks = new Map<string, (delivered: Delivered) => void>()

  subscribe(_namespace: string[], track: string, options: MoqSubscribeGroupStartOptions = {}) {
    return this.open('subscribe', track, options)
  }

  subscribeCurrentGroup(_namespace: string[], track: string, options: MoqSubscribeGroupStartOptions = {}) {
    return this.open('subscribeCurrentGroup', track, options)
  }

  subscribeGroupStart(
    _namespace: string[],
    track: string,
    _newGroupAfter: number,
    options: MoqSubscribeGroupStartOptions = {}
  ) {
    return this.open('subscribeGroupStart', track, options)
  }

  async fetch(_namespace: string[], _track: string, start: MoqLocation): Promise<MoqFetch> {
    return {
      async *[Symbol.asyncIterator]() {
        yield capturedKeyframe(start.groupId)
      },
      close: async () => {}
    } as unknown as MoqFetch
  }

  deliver(track: string, delivered: Delivered): void {
    this.sinks.get(track)?.(delivered)
  }

  private async open(method: string, track: string, options: MoqSubscribeGroupStartOptions): Promise<MoqSubscription> {
    const call = { method, track, rangeFilters: options.rangeFilters, closed: false }
    this.subscribes.push(call)
    if (options.rangeFilters && this.refusesFilters) {
      throw new RequestError('SUBSCRIBE_ERROR', {
        errorCode: RequestErrorCode.NotSupported,
        reasonPhrase: 'no filters'
      })
    }
    const queue: Delivered[] = []
    let wake = () => {}
    this.sinks.set(track, (delivered) => {
      queue.push(delivered)
      wake()
    })
    async function* deliveries(): AsyncGenerator<Delivered> {
      while (!call.closed) {
        const next = queue.shift()
        if (next) {
          yield next
        } else {
          await new Promise<void>((resolve) => (wake = resolve))
        }
      }
    }
    return {
      largest: undefined,
      done: new Promise(() => {}),
      async *[Symbol.asyncIterator]() {
        for await (const delivered of deliveries()) {
          if ('object' in delivered) {
            yield delivered.object
          }
        }
      },
      async *events() {
        for await (const delivered of deliveries()) {
          yield 'reset' in delivered
            ? { kind: 'reset', groupId: 1n, code: delivered.reset }
            : { kind: 'object', object: delivered.object }
        }
      },
      async *groups() {
        for await (const delivered of deliveries()) {
          const groupId = 'reset' in delivered ? 1n : delivered.object.groupId
          yield {
            groupId,
            subgroupId: 0n,
            async *[Symbol.asyncIterator]() {
              if ('reset' in delivered) {
                throw new StreamResetError(delivered.reset, `reset with ${delivered.reset}`)
              }
              yield delivered.object
            }
          } as unknown as MoqGroup
        }
      },
      close: async () => {
        call.closed = true
        wake()
      },
      setDecryptionOutcomeListener: () => {},
      setForward: async () => {},
      setPriority: async () => {},
      requestNewGroup: async () => {
        this.newGroupRequests.push(track)
        return true
      },
      endBeforeGroup: async () => {}
    } as unknown as MoqSubscription
  }
}

const videoTrack = (name: string, height: number, bitrate: number): MediaCatalogTrack => ({
  name,
  label: name,
  role: 'video',
  isLive: true,
  altGroup: 1,
  width: (height * 16) / 9,
  height,
  bitrate
})
const TRACKS = {
  video: [videoTrack('low', 360, 500_000), videoTrack('high', 720, 2_000_000)],
  audio: [{ name: 'audio', label: 'audio', role: 'audio' as const, isLive: true }]
}

const workers = collectFakeWorkers()
let environment: FakeMediaEnvironment
let uninstallDocument = () => {}
let containerResized = () => {}

test.beforeEach(() => {
  environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
  uninstallDocument = installFakePictureDocument()
  const globals = globalThis as Record<string, unknown>
  globals.ResizeObserver = class {
    constructor(resized: () => void) {
      containerResized = resized
    }
    observe(): void {}
    disconnect(): void {}
  }
  globals.HTMLMediaElement = class {}
})
test.afterEach(() => {
  uninstallDocument()
  environment.uninstall()
  Reflect.deleteProperty(globalThis, 'ResizeObserver')
  Reflect.deleteProperty(globalThis, 'HTMLMediaElement')
})

async function startedPlayer(session: LiveSession, options: Partial<LivePlayerOptions> = {}): Promise<LivePlayer> {
  const player = new LivePlayer({
    container: new FakePictureContainer() as unknown as HTMLElement,
    livePicture: 'canvas',
    ...options
  })
  await player.start(session as never, ['room'], TRACKS)
  await flushMicrotasks()
  return player
}

const sent = (session: LiveSession) =>
  session.subscribes.map(({ method, track, rangeFilters, closed }) => ({ method, track, rangeFilters, closed }))

test('keyframesOnly filters the video SUBSCRIBE alone and joins the current group', async () => {
  // Arrange
  const session = new LiveSession()

  // Act
  const player = await startedPlayer(session, { keyframesOnly: true })

  // Assert
  expect(sent(session)).toEqual([
    { method: 'subscribeCurrentGroup', track: 'low', rangeFilters: KEYFRAME_FILTERS, closed: false },
    { method: 'subscribe', track: 'audio', rangeFilters: undefined, closed: false }
  ])
  expect(session.newGroupRequests).toEqual([])
  await player.dispose()
})

test('setKeyframesOnly subscribes the video again, with and without the filter, and leaves the audio', async () => {
  // Arrange
  const session = new LiveSession()
  const player = await startedPlayer(session)

  // Act
  await player.setKeyframesOnly(true)
  await player.setKeyframesOnly(true)
  await player.setKeyframesOnly(false)

  // Assert
  expect(sent(session)).toEqual([
    { method: 'subscribeGroupStart', track: 'low', rangeFilters: undefined, closed: true },
    { method: 'subscribe', track: 'audio', rangeFilters: undefined, closed: false },
    { method: 'subscribeCurrentGroup', track: 'low', rangeFilters: KEYFRAME_FILTERS, closed: true },
    { method: 'subscribeGroupStart', track: 'low', rangeFilters: undefined, closed: false }
  ])
  await player.dispose()
})

for (const keyframesOnly of [false, true]) {
  test(`a cut group, a reset stream and another rendition ${keyframesOnly ? 'ask for no new group with keyframes only' : 'ask for a new group'}`, async () => {
    // Arrange
    const session = new LiveSession()
    const player = await startedPlayer(session, { keyframesOnly })
    session.deliver('low', { object: receivedObject(1n, 0n) })
    await flushMicrotasks()

    // Act
    workers[0].post({ type: 'keyFrameNeeded', groupId: 1n })
    session.deliver('low', { reset: 'DELIVERY_TIMEOUT' })
    await flushMicrotasks()
    await player.selectVideoTrack('high')
    await flushMicrotasks()

    // Assert
    expect(session.newGroupRequests).toEqual(keyframesOnly ? [] : ['low', 'low', 'high'])
    expect(session.subscribes.at(-1)).toMatchObject({
      track: 'high',
      rangeFilters: keyframesOnly ? KEYFRAME_FILTERS : undefined
    })
    await player.dispose()
  })

  test(`a gap after a frame ${keyframesOnly ? 'is no stall with keyframes only' : 'is a stall'}`, async () => {
    // Arrange
    const session = new LiveSession()
    const player = await startedPlayer(session, { keyframesOnly })

    // Act: one decoded frame, then nothing for two seconds
    workers[0].post({
      type: 'frame',
      frame: { timestamp: environment.nowMs * MICROS_PER_MILLI, displayWidth: 640, displayHeight: 360, close() {} },
      groupId: 1n,
      objectId: 0n,
      receivedAtUnixMs: environment.nowMs
    })
    environment.advanceTo(environment.nowMs + 2_500)

    // Assert
    expect(player.state.stalled).toBe(!keyframesOnly)
    await player.dispose()
  })

  test(`a calm link ${keyframesOnly ? 'keeps the rendition of keyframes only' : 'raises the rendition'}`, async () => {
    // Arrange: the 360 px container holds the low rendition, then grows
    const session = new LiveSession()
    const container = new FakePictureContainer()
    const player = await startedPlayer(session, {
      keyframesOnly,
      container: container as unknown as HTMLElement
    })
    Object.defineProperty(container, 'clientHeight', { value: 720 })
    containerResized()

    // Act: a keyframe a second, past the 3 s automatic quality settles for.
    // Not much past: the test's own timeout reads the faked clock.
    for (let group = 1n; group <= 4n; group += 1n) {
      environment.advanceTo(environment.nowMs + 1_000)
      session.deliver('low', { object: receivedObject(group, 0n) })
      await flushMicrotasks()
    }

    // Assert
    const videos = session.subscribes.filter((call) => call.track !== 'audio').map((call) => call.track)
    expect(videos).toEqual(keyframesOnly ? ['low'] : ['low', 'high'])
    await player.dispose()
  })
}

test('a session without filters reports NOT_SUPPORTED, and the player goes back to full video', async () => {
  // Arrange
  const session = new LiveSession()
  session.refusesFilters = true
  const player = await startedPlayer(session)

  // Act
  const refused = await player.setKeyframesOnly(true).catch((error: unknown) => error)
  const afterRefusal = sent(session).slice(2)
  const again = await player.setKeyframesOnly(true).catch((error: unknown) => error)
  await player.setKeyframesOnly(false)

  // Assert: no full SUBSCRIBE stands in for the refused one
  expect(refused).toMatchObject({ errorCode: RequestErrorCode.NotSupported })
  expect(again).toMatchObject({ errorCode: RequestErrorCode.NotSupported })
  expect(afterRefusal).toEqual([
    { method: 'subscribeCurrentGroup', track: 'low', rangeFilters: KEYFRAME_FILTERS, closed: false }
  ])
  expect(session.subscribes.at(-1)).toMatchObject({ method: 'subscribeGroupStart', rangeFilters: undefined })
  await player.dispose()
})

test('start with keyframesOnly on a session without filters logs the refusal and subscribes no full video', async () => {
  // Arrange
  const session = new LiveSession()
  session.refusesFilters = true
  const logs: string[] = []

  // Act
  const player = await startedPlayer(session, {
    keyframesOnly: true,
    callbacks: { onLog: (level, message) => logs.push(`${level} ${message}`) }
  })

  // Assert
  expect(logs.filter((log) => log.startsWith('warn video SUBSCRIBE failed'))).toHaveLength(1)
  expect(session.subscribes.map(({ track }) => track)).toEqual(['low', 'audio'])
  await player.dispose()
})

test('keyframes only and CMAF refuse each other', async () => {
  // Arrange
  const thumbnail = await startedPlayer(new LiveSession(), { keyframesOnly: true })
  const cmaf = await startedPlayer(new LiveSession())
  await cmaf.setPackaging('cmaf')

  // Act / Assert
  await expect(thumbnail.setPackaging('cmaf')).rejects.toThrow('keyframes only')
  await expect(cmaf.setKeyframesOnly(true)).rejects.toThrow('CMAF')
  expect(thumbnail.state.packaging).toBe('loc')
  await thumbnail.dispose()
  await cmaf.dispose()
})

test('returning to live from a review is no stall with keyframes only', async () => {
  // Arrange: a decoder that shows each chunk at once
  const globals = globalThis as Record<string, unknown>
  globals.EncodedVideoChunk = class {
    readonly timestamp: number
    constructor(init: EncodedVideoChunkInit) {
      this.timestamp = init.timestamp
    }
  }
  globals.VideoDecoder = class {
    static isConfigSupported = async () => ({ supported: true })
    state = 'configured'
    readonly decodeQueueSize = 0
    constructor(private readonly init: VideoDecoderInit) {}
    configure(): void {}
    decode({ timestamp }: { timestamp: number }): void {
      this.init.output({ timestamp, displayWidth: 640, displayHeight: 360, close() {} } as unknown as VideoFrame)
    }
    async flush(): Promise<void> {}
    close(): void {
      this.state = 'closed'
    }
  }
  try {
    const session = new LiveSession()
    const player = new LivePlayer({
      container: new FakePictureContainer() as unknown as HTMLElement,
      livePicture: 'canvas',
      keyframesOnly: true
    })
    await player.start(session as never, ['room'], {
      video: [{ ...videoTrack('low', 360, 500_000), codec: 'vp8' }],
      audio: []
    })
    await flushMicrotasks()
    for (let group = 1n; group <= 3n; group += 1n) {
      environment.advanceTo(Number(group) * 1_000)
      session.deliver('low', { object: capturedKeyframe(group) })
      await flushMicrotasks()
    }
    player.seek(2_000 * MICROS_PER_MILLI)
    await flushMicrotasks()
    environment.advanceTo(environment.nowMs + 200)
    await flushMicrotasks()
    const shownInReview = player.state.seek.shownSeconds

    // Act: a second of live without a keyframe
    player.goLive()
    environment.advanceTo(environment.nowMs + 1_000)

    // Assert
    expect(shownInReview).toBe(2)
    expect(player.state.mode).toBe('live')
    expect(player.state.stalled).toBe(false)
    await player.dispose()
  } finally {
    Reflect.deleteProperty(globalThis, 'EncodedVideoChunk')
    Reflect.deleteProperty(globalThis, 'VideoDecoder')
  }
})

test('CMAF is unavailable while the player receives keyframes only', async () => {
  // Arrange
  const session = new LiveSession()
  const player = new LivePlayer({
    container: new FakePictureContainer() as unknown as HTMLElement,
    livePicture: 'canvas'
  })
  await player.start(session as never, ['room'])
  const video = { role: 'video', isLive: true }
  const objectPayload = new TextEncoder().encode(
    JSON.stringify({
      version: 'draft-02',
      tracks: [
        { ...video, name: 'video', packaging: 'loc' },
        { ...video, name: 'video_cmaf', packaging: 'cmaf' }
      ]
    })
  )
  session.deliver(CATALOG_TRACK_NAME, { object: { ...receivedObject(1n, 0n), objectPayload } })
  await flushMicrotasks()

  // Act
  const available = [player.state.cmafAvailable]
  await player.setKeyframesOnly(true)
  available.push(player.state.cmafAvailable)
  await player.setKeyframesOnly(false)
  available.push(player.state.cmafAvailable)

  // Assert
  expect(available).toEqual([true, false, true])
  await player.dispose()
})

async function flushMicrotasks(): Promise<void> {
  for (let index = 0; index < 100; index += 1) {
    await Promise.resolve()
  }
}

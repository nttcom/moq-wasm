import { expect, test } from '@playwright/test'
import type { MoqSubscribeGroupStartOptions, MoqSubscription } from '../../core/session'
import { settle } from '../../testing/settle'
import { CATALOG_TRACK_NAME } from '../catalog'
import { LivePlayer } from './livePlayer'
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

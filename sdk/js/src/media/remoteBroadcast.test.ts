import { expect, test } from '@playwright/test'
import { RemoteBroadcast } from './remoteBroadcast'
import type { CatalogSource } from './sourceNames'
import { FakePictureElement } from './player/testing/fakePictureDocument'
import { FakeTextTrackSession } from './player/testing/fakeTextTrackSession'
import { collectFakeWorkers } from './player/testing/fakeWorker'
import { settle } from '../testing/settle'

const CAMERA: CatalogSource = { name: 'camera', label: 'Camera', video: 'camera' }
const FAKED_GLOBALS = ['document', 'ResizeObserver', 'HTMLMediaElement'] as const

/// The element members a view and its player use; connected while appended to a parent.
class FakeElement extends FakePictureElement {
  private parent: FakeElement | undefined

  get isConnected(): boolean {
    return this.parent !== undefined
  }

  append(child: FakeElement): void {
    child.parent = this
  }

  prepend(): void {}

  override remove(): void {
    this.parent = undefined
  }

  getContext(): null {
    return null
  }

  requestVideoFrameCallback(): number {
    return 0
  }
}

/// The unit tests run without the wasm package, so a test hands the broadcast
/// its sources as a parsed catalog would.
type Internals = { applySources(sources: CatalogSource[]): void }

collectFakeWorkers()

const originals = new Map<string, PropertyDescriptor | undefined>()

test.beforeEach(() => {
  const fakes: Record<(typeof FAKED_GLOBALS)[number], unknown> = {
    document: { createElement: () => new FakeElement() },
    ResizeObserver: class {
      observe(): void {}
      disconnect(): void {}
    },
    HTMLMediaElement: class {}
  }
  for (const name of FAKED_GLOBALS) {
    originals.set(name, Object.getOwnPropertyDescriptor(globalThis, name))
    Object.defineProperty(globalThis, name, { value: fakes[name], configurable: true, writable: true })
  }
})

test.afterEach(() => {
  for (const [name, descriptor] of originals) {
    if (descriptor) {
      Object.defineProperty(globalThis, name, descriptor)
    } else {
      Reflect.deleteProperty(globalThis, name)
    }
  }
})

test('a source that leaves and returns is removed before it is added again, its element off the page', async () => {
  // Arrange
  const remote = new RemoteBroadcast(new FakeTextTrackSession().session, ['room', 'alice'], {
    pauseHiddenVideo: false,
    onLog: () => {}
  })
  const page = new FakeElement()
  const events: string[] = []
  remote.listen({
    onSourceAdd: (view) => {
      events.push(`add ${view.name}`)
      page.append(view.element as unknown as FakeElement)
    },
    onSourceRemove: (view) => events.push(`remove ${view.name} attached=${view.element.isConnected}`)
  })
  const internals = remote as unknown as Internals
  internals.applySources([CAMERA])

  try {
    // Act: the publisher goes absent and its next catalog lists the source again
    internals.applySources([])
    internals.applySources([CAMERA])
    await settle()

    // Assert
    expect(events).toEqual(['add camera', 'remove camera attached=false', 'add camera'])
  } finally {
    await remote.dispose()
  }
})

test('a source view forwards playingAudioLevel to its player', async () => {
  // Arrange
  const remote = new RemoteBroadcast(new FakeTextTrackSession().session, ['room', 'alice'], {
    pauseHiddenVideo: false,
    onLog: () => {}
  })
  const internals = remote as unknown as Internals
  internals.applySources([CAMERA])
  const view = [...remote.sources.values()][0]!
  const level = { level: 30, voiceActivity: true }
  view.player.playingAudioLevel = () => level

  try {
    // Act
    const playing = view.playingAudioLevel()

    // Assert
    expect(playing).toEqual(level)
  } finally {
    await remote.dispose()
  }
})

test('RemoteBroadcast relays catalog decryption errors, tells a late listener, and resets on decrypt', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const remote = new RemoteBroadcast(fake.session, ['room', 'alice'], {
    pauseHiddenVideo: false,
    onLog: () => {}
  })
  const first: string[] = []
  remote.listen({ onDecryptionError: (reason) => first.push(reason) })
  await remote.catalog.start()
  const [subscription] = fake.open('catalog')

  try {
    // Act
    subscription.outcome('missing-key')
    subscription.outcome('missing-key')
    await settle()

    // Assert
    expect(first).toEqual(['missing-key'])

    // Act
    const late: string[] = []
    remote.listen({ onDecryptionError: (reason) => late.push(reason) })

    // Assert
    expect(late).toEqual(['missing-key'])

    // Act
    subscription.outcome(undefined)
    subscription.outcome('missing-key')
    await settle()

    // Assert
    expect(first).toEqual(['missing-key', 'missing-key'])
    expect(late).toEqual(['missing-key', 'missing-key'])
  } finally {
    await remote.dispose()
  }
})

test('RemoteBroadcast reports a refused catalog, keeps its sources and applies the next readable one', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const remote = new RemoteBroadcast(fake.session, ['room', 'alice'], {
    pauseHiddenVideo: false,
    onLog: () => {}
  })
  const first: Error[] = []
  remote.listen({ onCatalogError: (error) => first.push(error) })
  await remote.catalog.start()
  const [subscription] = fake.open('catalog')
  ;(remote as unknown as Internals).applySources([CAMERA])

  try {
    // Act
    subscription.deliver(1n, 'not a catalog')
    await settle()

    // Assert: the refusal is reported and the source stays
    expect(first).toHaveLength(1)
    expect(first[0]).toBeInstanceOf(Error)
    expect([...remote.sources.keys()]).toEqual(['camera'])

    // Act
    const late: Error[] = []
    remote.listen({ onCatalogError: (error) => late.push(error) })

    // Assert
    expect(late).toEqual(first)

    // Act
    subscription.deliver(2n, JSON.stringify({ tracks: [] }))
    await settle()
    const afterReadable: Error[] = []
    remote.listen({ onCatalogError: (error) => afterReadable.push(error) })

    // Assert: the readable catalog applies and ends the refusal
    expect([...remote.sources.keys()]).toEqual([])
    expect(afterReadable).toEqual([])

    // Act
    subscription.deliver(3n, 'not a catalog')
    await settle()
    subscription.end({ code: 'TRACK_ENDED', reason: 'track ended' })
    await settle()
    const afterPublisherLeft: Error[] = []
    remote.listen({ onCatalogError: (error) => afterPublisherLeft.push(error) })

    // Assert: a refusal does not outlive its publisher
    expect(first).toHaveLength(2)
    expect(afterPublisherLeft).toEqual([])
  } finally {
    await remote.dispose()
  }
})

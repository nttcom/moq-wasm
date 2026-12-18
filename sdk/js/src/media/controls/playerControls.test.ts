import { expect, test } from '@playwright/test'
import type { LivePlayer, LivePlayerState } from '../player/livePlayer'
import { PlayerControls } from './playerControls'

const SECOND_MICROS = 1_000_000

type Listener = (event?: { key?: string; preventDefault?: () => void }) => void

class FakeClassList {
  private readonly names = new Set<string>()

  add(...names: string[]): void {
    for (const name of names) {
      this.names.add(name)
    }
  }

  remove(...names: string[]): void {
    for (const name of names) {
      this.names.delete(name)
    }
  }
}

class FakeElement {
  readonly classList = new FakeClassList()
  valueAsNumber = 0
  max = '0'
  hidden = false
  textContent = ''
  private readonly listeners = new Map<string, Listener[]>()

  addEventListener(type: string, listener: Listener): void {
    const listeners = this.listeners.get(type) ?? []
    listeners.push(listener)
    this.listeners.set(type, listeners)
  }

  dispatch(type: string, event?: { key?: string; preventDefault?: () => void }): void {
    for (const listener of this.listeners.get(type) ?? []) {
      listener(event)
    }
  }

  setAttribute(): void {}
}

class FakeContainer {
  readonly classList = new FakeClassList()
  private readonly parts = new Map<string, FakeElement>()

  append(_nodes: unknown): void {}

  addEventListener(): void {}

  querySelector<T>(selector: string): T | null {
    const match = /^\[data-part="(.+)"\]$/.exec(selector)
    return match ? (this.part(match[1]!) as T) : null
  }

  querySelectorAll(): never[] {
    return []
  }

  part(name: string): FakeElement {
    let element = this.parts.get(name)
    if (!element) {
      element = new FakeElement()
      this.parts.set(name, element)
    }
    return element
  }
}

/// Models the live seek: a position at or past the newest group start goes
/// live, a position before the replayable start is unavailable, and anything
/// else enters review. `Number.POSITIVE_INFINITY` always goes live.
class FakeLivePlayer {
  mode: 'live' | 'review' = 'live'
  paused: boolean
  boundarySeconds = 100
  replayableStartSeconds = 40
  liveEdgeSeconds = 100
  anchorSeconds: number | undefined
  rewindUnavailable = false
  readonly seeks: number[] = []
  goLiveCalls = 0

  constructor(paused: boolean) {
    this.paused = paused
  }

  get state(): LivePlayerState {
    return {
      isLive: true,
      mode: this.mode,
      paused: this.paused,
      seek: {
        liveEdgeSeconds: this.liveEdgeSeconds,
        replayableStartSeconds: this.replayableStartSeconds,
        broadcastStartSeconds: undefined,
        replayableSeconds: Math.max(0, this.liveEdgeSeconds - this.replayableStartSeconds),
        seekable: true,
        anchorSeconds: this.anchorSeconds,
        playheadSeconds: undefined,
        shownSeconds: undefined
      }
    } as unknown as LivePlayerState
  }

  seek(captureMicros: number): void {
    this.seeks.push(captureMicros)
    const seconds = captureMicros / SECOND_MICROS
    if (!Number.isFinite(seconds) || seconds >= this.boundarySeconds) {
      this.mode = 'live'
      this.anchorSeconds = undefined
      return
    }
    if (seconds < this.replayableStartSeconds) {
      this.rewindUnavailable = true
      return
    }
    this.mode = 'review'
    this.anchorSeconds = seconds
  }

  goLive(): void {
    this.goLiveCalls += 1
    this.paused = false
    this.mode = 'live'
    this.anchorSeconds = undefined
  }
}

let uninstallDocument = () => {}

test.beforeEach(() => {
  const original = Object.getOwnPropertyDescriptor(globalThis, 'document')
  const fakeDocument = {
    createElement: () => ({ content: { childNodes: [] as unknown[] }, innerHTML: '' }),
    addEventListener: () => {}
  }
  Object.defineProperty(globalThis, 'document', { value: fakeDocument, configurable: true, writable: true })
  uninstallDocument = () => {
    if (original) {
      Object.defineProperty(globalThis, 'document', original)
    } else {
      Reflect.deleteProperty(globalThis, 'document')
    }
  }
})

test.afterEach(() => {
  uninstallDocument()
})

test('a seekbar drag to the right end goes live and keeps the pause while the LIVE button resumes', () => {
  // Arrange: a paused live player whose newest group starts during the drag,
  // moving the live seek boundary past the seekbar max rendered before it
  const player = new FakeLivePlayer(true)
  const container = new FakeContainer()
  const controls = new PlayerControls(container as unknown as HTMLElement, player as unknown as LivePlayer, () => {})
  const seekbar = container.part('seekbar')
  seekbar.max = '100'
  seekbar.valueAsNumber = 100
  seekbar.dispatch('input')
  player.boundarySeconds = 101
  player.liveEdgeSeconds = 101

  // Act: release the drag at the right end
  seekbar.dispatch('change')

  // Assert: the stale right end is still a seek to live, not a review of the closed group, and keeps the pause
  expect(player.mode).toBe('live')
  expect(player.seeks).toEqual([Number.POSITIVE_INFINITY])
  expect(player.goLiveCalls).toBe(0)
  expect(player.paused).toBe(true)

  // Act: click the LIVE button
  container.part('live').dispatch('click')

  // Assert: the explicit LIVE button resumes
  expect(player.goLiveCalls).toBe(1)
  expect(player.paused).toBe(false)
  controls.dispose()
})

test('End goes live even when the live seek boundary advanced after the seekbar max was rendered', () => {
  // Arrange: a live player and controls rendered before a new group started
  const player = new FakeLivePlayer(false)
  const container = new FakeContainer()
  const controls = new PlayerControls(container as unknown as HTMLElement, player as unknown as LivePlayer, () => {})
  const seekbar = container.part('seekbar')
  seekbar.max = '100'
  player.boundarySeconds = 101
  player.liveEdgeSeconds = 101

  // Act: press End
  let prevented = false
  seekbar.dispatch('keydown', {
    key: 'End',
    preventDefault: () => {
      prevented = true
    }
  })

  // Assert: End goes live instead of reviewing the closed group before the new one
  expect(prevented).toBe(true)
  expect(player.mode).toBe('live')
  expect(player.seeks).toEqual([Number.POSITIVE_INFINITY])
  controls.dispose()
})

test('a seekbar drag to the right end goes live instead of becoming unavailable after the window aged out', () => {
  // Arrange: a long silence aged the window out while the drag was held at the stale right end
  const player = new FakeLivePlayer(true)
  const container = new FakeContainer()
  const controls = new PlayerControls(container as unknown as HTMLElement, player as unknown as LivePlayer, () => {})
  const seekbar = container.part('seekbar')
  seekbar.max = '100'
  seekbar.valueAsNumber = 100
  seekbar.dispatch('input')
  player.boundarySeconds = 101
  player.liveEdgeSeconds = 170
  player.replayableStartSeconds = 110

  // Act: release the drag at the right end
  seekbar.dispatch('change')

  // Assert: the stale right end still goes live and keeps the pause
  expect(player.mode).toBe('live')
  expect(player.rewindUnavailable).toBe(false)
  expect(player.paused).toBe(true)
  controls.dispose()
})

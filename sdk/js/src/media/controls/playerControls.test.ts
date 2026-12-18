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

function liveState(paused: boolean): LivePlayerState {
  return {
    isLive: true,
    mode: 'live',
    paused,
    seek: {
      liveEdgeSeconds: 100,
      replayableStartSeconds: 40,
      broadcastStartSeconds: undefined,
      replayableSeconds: 60,
      seekable: true,
      anchorSeconds: undefined,
      playheadSeconds: undefined,
      shownSeconds: undefined
    }
  } as unknown as LivePlayerState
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

test('a seekbar drag to the right end seeks to live and keeps the pause while the LIVE button resumes', () => {
  // Arrange: a paused live player and its controls
  let state = liveState(true)
  const seeks: number[] = []
  let goLiveCalls = 0
  const player = {
    get state() {
      return state
    },
    seek: (captureMicros: number) => {
      seeks.push(captureMicros)
    },
    goLive: () => {
      goLiveCalls += 1
      state = liveState(false)
    }
  } as unknown as LivePlayer
  const container = new FakeContainer()
  const controls = new PlayerControls(container as unknown as HTMLElement, player, () => {})

  // Act: drag the seekbar to its right end
  const seekbar = container.part('seekbar')
  seekbar.max = '100'
  seekbar.valueAsNumber = 100
  seekbar.dispatch('input')
  seekbar.dispatch('change')

  // Assert: the drag is a seek to live, not the LIVE button, so the player stays paused
  expect(seeks).toEqual([100 * SECOND_MICROS])
  expect(goLiveCalls).toBe(0)
  expect(player.state.paused).toBe(true)

  // Act: click the LIVE button
  container.part('live').dispatch('click')

  // Assert: the explicit LIVE button resumes
  expect(goLiveCalls).toBe(1)
  expect(player.state.paused).toBe(false)
  controls.dispose()
})

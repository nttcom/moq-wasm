import { expect, test } from '@playwright/test'
import type { SourceView } from 'moq-wasm/media'

Object.defineProperty(globalThis, 'document', {
  value: { documentElement: { lang: 'ja' } },
  configurable: true
})

type Listener = (event: unknown) => void

class FakeElement {
  dataset: Record<string, string> = {}
  textContent = ''
  hidden = false
  disabled = false
  min = ''
  max = ''
  value = ''
  private readonly attributes = new Map<string, string>()
  private readonly listeners = new Map<string, Listener[]>()

  addEventListener(type: string, listener: Listener): void {
    const handlers = this.listeners.get(type) ?? []
    handlers.push(listener)
    this.listeners.set(type, handlers)
  }

  dispatch(type: string, event: unknown = {}): void {
    for (const listener of this.listeners.get(type) ?? []) {
      listener(event)
    }
  }

  setAttribute(name: string, value: string): void {
    this.attributes.set(name, value)
  }

  removeAttribute(name: string): void {
    this.attributes.delete(name)
  }

  getAttribute(name: string): string | null {
    return this.attributes.get(name) ?? null
  }
}

type PlayerState = {
  mode: 'live' | 'review'
  paused: boolean
  rewindStatus: { key: string; text: string; state: string; message?: string }
  seek: {
    replayableStartSeconds: number
    liveEdgeSeconds: number
    seekable: boolean
    anchorSeconds?: number
    playheadSeconds?: number
    shownSeconds?: number
  }
}

class FakePlayer {
  readonly calls: string[] = []
  readonly state: PlayerState

  constructor(state: Partial<PlayerState> = {}) {
    this.state = {
      mode: 'live',
      paused: false,
      rewindStatus: { key: 'live', text: 'Live', state: 'ok' },
      seek: { replayableStartSeconds: 90, liveEdgeSeconds: 100, seekable: true },
      ...state
    }
  }

  goLive(): void {
    this.calls.push('goLive')
    this.state.mode = 'live'
    this.state.rewindStatus = { key: 'live', text: 'Live', state: 'ok' }
  }

  seek(micros: number): void {
    this.calls.push(`seek:${micros}`)
  }

  skip(seconds: number): void {
    this.calls.push(`skip:${seconds}`)
  }

  setPaused(paused: boolean): void {
    this.calls.push(`setPaused:${paused}`)
    this.state.paused = paused
  }
}

class FakeView {
  readonly player: FakePlayer
  private listeners: Array<{ onPlayerChange?: () => void; onChange?: () => void }> = []

  constructor(player: FakePlayer) {
    this.player = player
  }

  listen(listener: { onPlayerChange?: () => void; onChange?: () => void }): () => void {
    this.listeners.push(listener)
    return () => {
      this.listeners = this.listeners.filter((existing) => existing !== listener)
    }
  }

  notifyPlayerChange(): void {
    for (const listener of this.listeners) {
      listener.onPlayerChange?.()
    }
  }

  onChange(): void {
    for (const listener of this.listeners) {
      listener.onChange?.()
    }
  }
}

function makeElements() {
  const container = new FakeElement()
  const state = new FakeElement()
  const offset = new FakeElement()
  const scrubber = new FakeElement()
  const back = new FakeElement()
  const play = new FakeElement()
  const live = new FakeElement()
  return {
    elements: {
      container: container as unknown as HTMLElement,
      state: state as unknown as HTMLElement,
      offset: offset as unknown as HTMLElement,
      scrubber: scrubber as unknown as HTMLInputElement,
      back: back as unknown as HTMLButtonElement,
      play: play as unknown as HTMLButtonElement,
      live: live as unknown as HTMLButtonElement
    },
    nodes: { container, state, offset, scrubber, back, play, live }
  }
}

async function loadControls() {
  const { RewindControls } = await import('./rewind')
  return RewindControls
}

test('a scrub released at the frozen right edge goes live even after the live edge advances', async () => {
  // Arrange: the player is 5 s behind live when the drag starts
  const RewindControls = await loadControls()
  const { elements, nodes } = makeElements()
  const player = new FakePlayer({
    mode: 'review',
    seek: {
      replayableStartSeconds: 90,
      liveEdgeSeconds: 100,
      seekable: true,
      anchorSeconds: 95,
      playheadSeconds: 95
    }
  })
  const view = new FakeView(player)
  const controls = new RewindControls(elements)
  controls.attach(view as unknown as SourceView)
  try {
    // Act: drag to the right edge, let the live edge advance while still dragging, then release
    nodes.scrubber.value = '100'
    nodes.scrubber.dispatch('input')
    player.state.seek.liveEdgeSeconds = 110
    view.notifyPlayerChange()
    expect(nodes.scrubber.max).toBe('100')
    expect(nodes.scrubber.getAttribute('aria-valuetext')).toBe('ライブ')
    nodes.scrubber.dispatch('pointerup')
    nodes.scrubber.dispatch('change')

    // Assert: the frozen right edge means live, not a seek to the old edge
    expect(player.calls).toEqual(['goLive'])
    expect(nodes.scrubber.max).toBe('110')
    expect(nodes.scrubber.getAttribute('aria-valuetext')).toBe('ライブ')
  } finally {
    controls.detach()
  }
})

test('End goes live and clears the review state', async () => {
  // Arrange
  const RewindControls = await loadControls()
  const { elements, nodes } = makeElements()
  const player = new FakePlayer({
    mode: 'review',
    seek: {
      replayableStartSeconds: 90,
      liveEdgeSeconds: 100,
      seekable: true,
      anchorSeconds: 95,
      playheadSeconds: 95
    }
  })
  const view = new FakeView(player)
  const controls = new RewindControls(elements)
  controls.attach(view as unknown as SourceView)
  try {
    let prevented = false

    // Act
    nodes.scrubber.dispatch('keydown', {
      key: 'End',
      preventDefault: () => {
        prevented = true
      }
    })

    // Assert
    expect(prevented).toBe(true)
    expect(player.calls).toEqual(['goLive'])
    expect(nodes.state.textContent).toBe('ライブ')
    expect(nodes.state.dataset.state).toBe('ok')
    expect(nodes.scrubber.getAttribute('aria-valuetext')).toBe('ライブ')
  } finally {
    controls.detach()
  }
})

test('Live clears an error state when the live button is pressed', async () => {
  // Arrange
  const RewindControls = await loadControls()
  const { elements, nodes } = makeElements()
  const player = new FakePlayer({
    mode: 'live',
    rewindStatus: { key: 'rewindFailed', text: 'boom', state: 'error', message: 'boom' }
  })
  const view = new FakeView(player)
  const controls = new RewindControls(elements)
  controls.attach(view as unknown as SourceView)
  try {
    expect(nodes.state.dataset.state).toBe('error')
    expect(nodes.live.disabled).toBe(false)

    // Act
    nodes.live.dispatch('click')

    // Assert
    expect(player.calls).toEqual(['goLive'])
    expect(nodes.state.dataset.state).toBe('ok')
    expect(nodes.state.textContent).toBe('ライブ')
    expect(nodes.live.disabled).toBe(true)
  } finally {
    controls.detach()
  }
})

test('releasing a scrub at its starting value stops scrubbing without a change event', async () => {
  // Arrange
  const RewindControls = await loadControls()
  const { elements, nodes } = makeElements()
  const player = new FakePlayer({
    mode: 'review',
    seek: {
      replayableStartSeconds: 90,
      liveEdgeSeconds: 100,
      seekable: true,
      anchorSeconds: 95,
      playheadSeconds: 95
    }
  })
  const view = new FakeView(player)
  const controls = new RewindControls(elements)
  controls.attach(view as unknown as SourceView)
  try {
    // Act: input starts a drag, then the pointer is released without a change event
    nodes.scrubber.value = '95'
    nodes.scrubber.dispatch('input')
    player.state.seek.liveEdgeSeconds = 105
    nodes.scrubber.dispatch('pointerup')
    view.notifyPlayerChange()

    // Assert: the slider follows the player again instead of staying in the scrub branch
    expect(nodes.scrubber.max).toBe('105')
    expect(nodes.scrubber.value).toBe('95')
    expect(nodes.scrubber.getAttribute('aria-valuetext')).toBe('−10.0 s')
  } finally {
    controls.detach()
  }
})

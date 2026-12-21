import { expect, test } from '@playwright/test'
import type { SourceView } from 'moq-wasm/media'

type Listener = (event: unknown) => void

class FakeElement {
  dataset: Record<string, string> = {}
  textContent = ''
  hidden = false
  disabled = false
  title = ''
  min = ''
  max = ''
  value = ''
  clientWidth = 0
  children: FakeElement[] = []
  style: Record<string, string> = {}
  private readonly attributes = new Map<string, string>()
  private readonly listeners = new Map<string, Listener[]>()

  replaceChildren(...children: FakeElement[]): void {
    this.children = children
  }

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

Object.defineProperty(globalThis, 'document', {
  value: {
    documentElement: { lang: 'ja' },
    createElement: () => new FakeElement()
  },
  configurable: true
})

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
    const seconds = micros / 1_000_000
    this.state.mode = 'review'
    this.state.seek.anchorSeconds = seconds
    this.state.seek.playheadSeconds = seconds
    this.state.seek.shownSeconds = seconds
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
  const cursor = new FakeElement()
  const edge = new FakeElement()
  const ruler = new FakeElement()
  ruler.clientWidth = 400
  return {
    elements: {
      container: container as unknown as HTMLElement,
      state: state as unknown as HTMLElement,
      offset: offset as unknown as HTMLElement,
      scrubber: scrubber as unknown as HTMLInputElement,
      back: back as unknown as HTMLButtonElement,
      play: play as unknown as HTMLButtonElement,
      live: live as unknown as HTMLButtonElement,
      cursor: cursor as unknown as HTMLElement,
      edge: edge as unknown as HTMLElement,
      ruler: ruler as unknown as HTMLElement
    },
    nodes: { container, state, offset, scrubber, back, play, live, cursor, edge, ruler }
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

test('keyboard keys step, clamp and go live at the right edge', async () => {
  // Arrange
  const RewindControls = await loadControls()
  const { elements, nodes } = makeElements()
  const player = new FakePlayer({
    mode: 'review',
    seek: {
      replayableStartSeconds: 80,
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
    const press = (key: string): void => {
      let prevented = false
      nodes.scrubber.dispatch('keydown', {
        key,
        preventDefault: () => {
          prevented = true
        }
      })
      expect(prevented).toBe(true)
    }

    // Act: one step each way, ten seconds each way, oldest, then clamped at the start
    press('ArrowLeft')
    press('ArrowDown')
    press('ArrowRight')
    press('ArrowUp')
    press('PageDown')
    press('PageUp')
    press('Home')
    press('ArrowLeft')

    // Assert
    expect(player.calls).toEqual([
      'seek:94000000',
      'seek:93000000',
      'seek:94000000',
      'seek:95000000',
      'seek:85000000',
      'seek:95000000',
      'seek:80000000',
      'seek:80000000'
    ])

    // Act: PageUp steps from the oldest, then reaches the live edge
    press('PageUp')
    expect(player.calls.at(-1)).toBe('seek:90000000')
    press('PageUp')

    // Assert
    expect(player.calls.at(-1)).toBe('goLive')
    expect(nodes.state.textContent).toBe('ライブ')
    expect(nodes.scrubber.getAttribute('aria-valuetext')).toBe('ライブ')
  } finally {
    controls.detach()
  }
})

test('the play button names and shows the action that a press will take', async () => {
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
    // Assert: a playing review offers Pause
    expect(nodes.play.dataset.action).toBe('pause')
    expect(nodes.play.getAttribute('aria-label')).toBe('一時停止')
    expect(nodes.play.title).toBe('一時停止')
    expect(nodes.play.disabled).toBe(false)

    // Act: pause the review
    nodes.play.dispatch('click')

    // Assert: the button now offers Play
    expect(player.calls).toEqual(['setPaused:true'])
    expect(nodes.play.dataset.action).toBe('play')
    expect(nodes.play.getAttribute('aria-label')).toBe('再生')
    expect(nodes.play.title).toBe('再生')

    // Act: resume the review
    nodes.play.dispatch('click')

    // Assert
    expect(player.calls).toEqual(['setPaused:true', 'setPaused:false'])
    expect(nodes.play.dataset.action).toBe('pause')
    expect(nodes.play.getAttribute('aria-label')).toBe('一時停止')
    expect(nodes.play.title).toBe('一時停止')

    // Act: live mode disables the control
    player.state.mode = 'live'
    player.state.paused = false
    view.notifyPlayerChange()

    // Assert: live keeps the disabled pause glyph
    expect(nodes.play.disabled).toBe(true)
    expect(nodes.play.dataset.action).toBe('pause')
    expect(nodes.play.getAttribute('aria-label')).toBe('一時停止')
  } finally {
    controls.detach()
  }
})

test('an attached view waits for audio, then shows live bars before seeking becomes possible', async () => {
  // Arrange: the view has no audio yet
  const RewindControls = await loadControls()
  const { elements, nodes } = makeElements()
  const player = new FakePlayer({
    mode: 'live',
    seek: { replayableStartSeconds: 0, liveEdgeSeconds: 0, seekable: false }
  })
  const view = new FakeView(player)
  const controls = new RewindControls(elements)
  controls.attach(view as unknown as SourceView)
  try {
    // Assert: waiting disables every control and hides the cursor
    expect(nodes.state.dataset.state).toBe('idle')
    expect(nodes.state.textContent).toBe('音声待ち')
    expect(nodes.offset.textContent).toBe('—')
    expect(nodes.scrubber.disabled).toBe(true)
    expect(nodes.back.disabled).toBe(true)
    expect(nodes.play.disabled).toBe(true)
    expect(nodes.live.disabled).toBe(true)
    expect(nodes.cursor.hidden).toBe(true)
    expect(nodes.edge.hidden).toBe(true)
    expect(nodes.ruler.hidden).toBe(true)

    // Act: audio arrives before a closed group makes the window seekable
    player.state.seek = { replayableStartSeconds: 95, liveEdgeSeconds: 100, seekable: false }
    view.notifyPlayerChange()

    // Assert: live shows the cursor at the right edge but keeps controls disabled
    expect(nodes.state.dataset.state).toBe('ok')
    expect(nodes.state.textContent).toBe('ライブ')
    expect(nodes.offset.textContent).toBe('0.0 s')
    expect(nodes.cursor.hidden).toBe(false)
    expect(nodes.edge.hidden).toBe(false)
    expect(nodes.ruler.hidden).toBe(false)
    expect(nodes.ruler.children.map((tick) => tick.textContent)).toEqual([
      '−5 s',
      '−4.2 s',
      '−3.3 s',
      '−2.5 s',
      '−1.7 s',
      '−0.8 s',
      '0 s'
    ])
    expect(nodes.cursor.style.left).toBe('100.00%')
    expect(nodes.scrubber.disabled).toBe(true)
    expect(nodes.back.disabled).toBe(true)
    expect(nodes.play.disabled).toBe(true)
    expect(nodes.live.disabled).toBe(true)

    // Act: the window becomes seekable
    player.state.seek = { replayableStartSeconds: 90, liveEdgeSeconds: 100, seekable: true }
    view.notifyPlayerChange()

    // Assert: back and the range enable while play and go live stay disabled
    expect(nodes.scrubber.disabled).toBe(false)
    expect(nodes.back.disabled).toBe(false)
    expect(nodes.play.disabled).toBe(true)
    expect(nodes.live.disabled).toBe(true)
  } finally {
    controls.detach()
  }
})

test('paused review shows the play glyph and keeps the absolute cursor as live advances', async () => {
  // Arrange
  const RewindControls = await loadControls()
  const { elements, nodes } = makeElements()
  const player = new FakePlayer({
    mode: 'review',
    paused: true,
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
    // Assert
    expect(nodes.state.dataset.state).toBe('paused')
    expect(nodes.state.textContent).toBe('一時停止中')
    expect(nodes.play.dataset.action).toBe('play')
    expect(nodes.play.getAttribute('aria-label')).toBe('再生')
    expect(nodes.scrubber.disabled).toBe(false)
    expect(nodes.back.disabled).toBe(false)
    expect(nodes.live.disabled).toBe(false)
    expect(nodes.cursor.style.left).toBe('50.00%')

    // Act: the live edge advances while the review stays paused
    player.state.seek.liveEdgeSeconds = 110
    view.notifyPlayerChange()

    // Assert: the offset grows and the cursor shifts left while the absolute position stays
    expect(nodes.scrubber.value).toBe('95')
    expect(nodes.offset.textContent).toBe('−15.0 s')
    expect(nodes.offset.dataset.behindSeconds).toBe('15.0')
    expect(nodes.cursor.style.left).toBe('25.00%')
  } finally {
    controls.detach()
  }
})

test('a scrub freezes the canvas projection to its starting axis', async () => {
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
    // Act: start a drag, then let the live edge advance under it
    nodes.scrubber.value = '95'
    nodes.scrubber.dispatch('input')
    player.state.seek.liveEdgeSeconds = 110
    view.notifyPlayerChange()

    // Assert: the projection stays on the drag's axis while the offset uses the current edge
    expect(nodes.scrubber.max).toBe('100')
    expect(nodes.cursor.style.left).toBe('50.00%')
    expect(nodes.offset.textContent).toBe('−15.0 s')

    // Act: release the same value without a change event
    nodes.scrubber.dispatch('pointerup')
    view.notifyPlayerChange()

    // Assert: the projection follows the live window again
    expect(nodes.scrubber.max).toBe('110')
    expect(nodes.cursor.style.left).toBe('25.00%')
  } finally {
    controls.detach()
  }
})

test('the ruler stays frozen with the projection during a drag and follows the window after release', async () => {
  // Arrange: a 10 s window with a wide plot shows six intervals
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
    expect(nodes.ruler.children.map((tick) => tick.textContent)).toEqual([
      '−10 s',
      '−8.3 s',
      '−6.7 s',
      '−5 s',
      '−3.3 s',
      '−1.7 s',
      '0 s'
    ])

    // Act: start a drag, then let the live edge advance under it
    nodes.scrubber.value = '95'
    nodes.scrubber.dispatch('input')
    player.state.seek.liveEdgeSeconds = 110
    view.notifyPlayerChange()

    // Assert: the ruler keeps the drag's axis while the offset uses the current edge
    expect(nodes.ruler.children[0].textContent).toBe('−10 s')
    expect(nodes.offset.textContent).toBe('−15.0 s')

    // Act: release the same value without a change event
    nodes.scrubber.dispatch('pointerup')
    view.notifyPlayerChange()

    // Assert: the ruler follows the live window again
    expect(nodes.ruler.children[0].textContent).toBe('−20 s')
  } finally {
    controls.detach()
  }
})

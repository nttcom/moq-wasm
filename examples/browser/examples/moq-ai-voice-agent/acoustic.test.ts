import { expect, test } from '@playwright/test'
import type { AudioLevel, SourceView } from 'moq-wasm/media'
import type { AcousticElements } from './acoustic'
import { dbfs, meterPercent } from './acousticLevels'
import { waveformBarHeight } from './botWaveform'

Object.defineProperty(globalThis, 'document', {
  value: { documentElement: { lang: 'ja' } },
  configurable: true
})

class FakeElement {
  dataset: Record<string, string> = {}
  textContent = ''
  style: Record<string, string> = {}
  private readonly attributes = new Map<string, string>()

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

type BarCall = {
  kind: 'bar'
  x: number
  y: number
  width: number
  height: number
  radius: number
  fillStyle: string
}

type RectCall = {
  kind: 'fillRect'
  x: number
  y: number
  width: number
  height: number
  fillStyle: string
}

class FakeContext {
  fillStyle = ''
  readonly calls: Array<BarCall | RectCall> = []
  private path: { x: number; y: number; width: number; height: number; radius: number } | undefined

  clearRect(): void {
    this.calls.length = 0
  }

  setTransform(): void {}

  fillRect(x: number, y: number, width: number, height: number): void {
    this.calls.push({ kind: 'fillRect', x, y, width, height, fillStyle: this.fillStyle })
  }

  beginPath(): void {
    this.path = undefined
  }

  roundRect(x: number, y: number, width: number, height: number, radius: number): void {
    this.path = { x, y, width, height, radius }
  }

  fill(): void {
    if (this.path) {
      this.calls.push({ kind: 'bar', ...this.path, fillStyle: this.fillStyle })
    }
    this.path = undefined
  }

  bars(): BarCall[] {
    return this.calls.filter((call): call is BarCall => call.kind === 'bar')
  }
}

class FakeCanvas {
  width = 640
  height = 36
  clientWidth = 480
  clientHeight = 36
  readonly context = new FakeContext()

  getContext(): FakeContext {
    return this.context
  }
}

class FakeMicAnalyser {
  fftSize = 2048
  amplitude = 0
  connect(): void {}
  disconnect(): void {}

  getFloatTimeDomainData(data: Float32Array<ArrayBuffer>): void {
    data.fill(this.amplitude)
  }
}

type SeekState = { replayableStartSeconds: number; liveEdgeSeconds: number; seekable: boolean }

function makeSeek(startSeconds: number, liveEdgeSeconds: number, seekable = true): SeekState {
  return { replayableStartSeconds: startSeconds, liveEdgeSeconds, seekable }
}

function makeBotView(seek: SeekState): SourceView {
  return {
    playingAudioLevel: () => undefined,
    player: { state: { seek } }
  } as unknown as SourceView
}

function makeMicContext(): { context: AudioContext; analyser: FakeMicAnalyser } {
  const analyser = new FakeMicAnalyser()
  const source = { connect(): void {}, disconnect(): void {} }
  const sink = { gain: { value: 0 }, connect(): void {}, disconnect(): void {} }
  const context = {
    state: 'running',
    destination: {},
    createMediaStreamSource: () => source,
    createAnalyser: () => analyser,
    createGain: () => sink
  } as unknown as AudioContext
  return { context, analyser }
}

function makeElements(): {
  elements: AcousticElements
  botMeter: FakeElement
  botFill: FakeElement
  botRms: FakeElement
  botSpeaking: FakeElement
  micCanvas: FakeCanvas
  canvas: FakeCanvas
} {
  const create = (): FakeElement => new FakeElement()
  const botMeter = create()
  const botFill = create()
  const botRms = create()
  const botSpeaking = create()
  const micCanvas = new FakeCanvas()
  const canvas = new FakeCanvas()
  return {
    elements: {
      micMeter: create() as unknown as HTMLElement,
      micFill: create() as unknown as HTMLElement,
      micPeak: create() as unknown as HTMLElement,
      micRms: create() as unknown as HTMLElement,
      micPeakValue: create() as unknown as HTMLElement,
      micSpeaking: create() as unknown as HTMLElement,
      botMeter: botMeter as unknown as HTMLElement,
      botFill: botFill as unknown as HTMLElement,
      botPeak: create() as unknown as HTMLElement,
      botRms: botRms as unknown as HTMLElement,
      botPeakValue: create() as unknown as HTMLElement,
      botSpeaking: botSpeaking as unknown as HTMLElement,
      micWaveform: micCanvas as unknown as HTMLCanvasElement,
      botWaveform: canvas as unknown as HTMLCanvasElement
    },
    botMeter,
    botFill,
    botRms,
    botSpeaking,
    micCanvas,
    canvas
  }
}

function installBrowserFakes(): {
  advanceFrame: (nowMs: number) => void
  restore: () => void
} {
  const originals = new Map<string, PropertyDescriptor | undefined>()
  const install = (name: string, value: unknown): void => {
    originals.set(name, Object.getOwnPropertyDescriptor(globalThis, name))
    Object.defineProperty(globalThis, name, { value, configurable: true, writable: true })
  }
  let frame: FrameRequestCallback | undefined
  let nextFrameId = 1
  install('requestAnimationFrame', (callback: FrameRequestCallback) => {
    frame = callback
    return nextFrameId++
  })
  install('cancelAnimationFrame', () => {
    frame = undefined
  })
  install('window', { devicePixelRatio: 1 })
  install('getComputedStyle', () => ({
    getPropertyValue: (name: string) =>
      ({
        '--accent': '#2dd4bf',
        '--text-subtle': '#7b8695',
        '--text-muted': '#9aa5b1',
        '--border-strong': '#3a4451'
      })[name] ?? ''
  }))
  return {
    advanceFrame: (nowMs: number) => {
      const callback = frame
      frame = undefined
      callback?.(nowMs)
    },
    restore: () => {
      for (const [name, descriptor] of originals) {
        if (descriptor) {
          Object.defineProperty(globalThis, name, descriptor)
        } else {
          Reflect.deleteProperty(globalThis, name)
        }
      }
    }
  }
}

test('the bot meter follows the playing audio level from the bot view and releases when none plays', async () => {
  // Arrange: fake animation frames and a bot view reporting the playing object's level
  const fakes = installBrowserFakes()
  const { AcousticMonitor } = await import('./acoustic')
  const { elements, botMeter, botFill, botRms, botSpeaking } = makeElements()
  const monitor = new AcousticMonitor(elements)
  let level: AudioLevel | undefined = { level: 20, voiceActivity: true }
  const view = { playingAudioLevel: () => level } as unknown as SourceView
  let nowMs = performance.now()
  monitor.start({} as AudioContext)
  monitor.setBotView(view)

  try {
    // Act: a frame reads the view's playing level and shows it on the bot meter
    nowMs += 16
    fakes.advanceFrame(nowMs)

    // Assert
    expect(botFill.style.width).not.toBe('0.0%')
    expect(botMeter.dataset.active).toBe('true')
    expect(botSpeaking.dataset.state).toBe('ok')
    expect(botSpeaking.textContent).toBe('発話中')

    // Act: the view reports no playing level and the meter releases back to idle
    level = undefined
    for (let frameIndex = 0; frameIndex < 60; frameIndex += 1) {
      nowMs += 50
      fakes.advanceFrame(nowMs)
    }

    // Assert
    expect(botMeter.dataset.active).toBe('false')
    expect(botSpeaking.dataset.state).toBe('idle')
    expect(botSpeaking.textContent).toBe('待機中')
    expect(botRms.textContent).toBe('−∞ dBFS')
    expect(botFill.style.width).toBe('0.0%')
  } finally {
    monitor.stop()
    fakes.restore()
  }
})

test('changing the bot view clears the waveform history', async () => {
  // Arrange: one view has collected a live bar
  const fakes = installBrowserFakes()
  const { AcousticMonitor } = await import('./acoustic')
  const { elements, canvas } = makeElements()
  const monitor = new AcousticMonitor(elements)
  const window = { startSeconds: 90, endSeconds: 100, seekable: true }
  const viewA = { playingAudioLevel: () => undefined } as unknown as SourceView
  const viewB = { playingAudioLevel: () => undefined } as unknown as SourceView
  let nowMs = performance.now()
  monitor.start({} as AudioContext)
  monitor.setBotView(viewA)
  monitor.setWaveform({ window, projectionWindow: window, positionSeconds: 100 })
  monitor.observeAudioLevel({ level: 20, voiceActivity: true }, 99.95, window)
  try {
    nowMs += 16
    fakes.advanceFrame(nowMs)
    expect(canvas.context.bars().length).toBeGreaterThan(0)

    // Act: the active bot view changes
    canvas.context.calls.length = 0
    monitor.setBotView(viewB)
    nowMs += 16
    fakes.advanceFrame(nowMs)

    // Assert: the old view's bars are gone
    expect(canvas.context.bars().length).toBe(0)
  } finally {
    monitor.stop()
    fakes.restore()
  }
})

test('levels arriving during paused replay stay in the waveform through pause, seek and mute', async () => {
  // Arrange: a review window with the cursor halfway through
  const fakes = installBrowserFakes()
  const { AcousticMonitor } = await import('./acoustic')
  const { elements, canvas } = makeElements()
  const monitor = new AcousticMonitor(elements)
  const window = { startSeconds: 90, endSeconds: 100, seekable: true }
  const view = { playingAudioLevel: () => undefined } as unknown as SourceView
  let nowMs = performance.now()
  monitor.start({} as AudioContext)
  monitor.setBotView(view)
  monitor.setWaveform({ window, projectionWindow: window, positionSeconds: 95 })
  try {
    nowMs += 16
    fakes.advanceFrame(nowMs)
    canvas.context.calls.length = 0

    // Act: live levels arrive while paused replay renders its paused snapshot again
    monitor.observeAudioLevel({ level: 20, voiceActivity: true }, 94.05, window)
    monitor.observeAudioLevel({ level: 20, voiceActivity: true }, 99.95, window)
    monitor.setWaveform({ window, projectionWindow: window, positionSeconds: 95 })
    monitor.setMicrophoneMuted(true)
    nowMs += 16
    fakes.advanceFrame(nowMs)

    // Assert: both sides of the cursor draw, with the cursor coloring them
    const bars = canvas.context.bars()
    expect(bars.length).toBeGreaterThan(1)
    expect(bars.some((bar) => bar.fillStyle === '#2dd4bf')).toBe(true)
    expect(bars.some((bar) => bar.fillStyle === '#7b8695')).toBe(true)

    // Act: another render after a seek keeps the collected history
    canvas.context.calls.length = 0
    monitor.setWaveform({ window, projectionWindow: window, positionSeconds: 92 })
    nowMs += 16
    fakes.advanceFrame(nowMs)

    // Assert
    expect(canvas.context.bars().length).toBeGreaterThan(0)
  } finally {
    monitor.stop()
    fakes.restore()
  }
})

function barX(edgeSeconds: number, startSeconds: number, endSeconds: number): number {
  const columns = 96
  const binStart = Math.floor(edgeSeconds * 10) * 0.1
  const column = Math.min(columns - 1, Math.floor(((binStart - startSeconds) / (endSeconds - startSeconds)) * columns))
  return 1 + column * 5
}

test('coincident microphone and bot peaks at one SDK edge draw on the same column in each row', async () => {
  // Arrange: both rows receive a level at the same live edge
  const fakes = installBrowserFakes()
  const { AcousticMonitor } = await import('./acoustic')
  const { elements, micCanvas, canvas } = makeElements()
  const monitor = new AcousticMonitor(elements)
  const window = { startSeconds: 90, endSeconds: 100, seekable: true }
  const seek = makeSeek(90, 99.95)
  const { context, analyser } = makeMicContext()
  analyser.amplitude = 0.5
  monitor.start(context)
  monitor.setMicrophone({} as MediaStream)
  monitor.setBotView(makeBotView(seek))
  monitor.setWaveform({ window, projectionWindow: window, positionSeconds: 100 })
  monitor.observeAudioLevel({ level: 20, voiceActivity: true }, 99.95, window)
  try {
    // Act
    fakes.advanceFrame(performance.now() + 16)

    // Assert: both rows use the same column and keep their own levels and colors
    const micBars = micCanvas.context.bars()
    const botBars = canvas.context.bars()
    expect(micBars).toHaveLength(1)
    expect(botBars).toHaveLength(1)
    expect(micBars[0].x).toBe(barX(99.95, 90, 100))
    expect(botBars[0].x).toBe(micBars[0].x)
    expect(micBars[0].fillStyle).toBe('#9aa5b1')
    expect(botBars[0].fillStyle).toBe('#2dd4bf')
    expect(micBars[0].height).toBe(waveformBarHeight(meterPercent(dbfs(0.5))))
    expect(botBars[0].height).toBe(waveformBarHeight(meterPercent(-20)))
  } finally {
    monitor.stop()
    fakes.restore()
  }
})

test('a silent microphone measurement draws a two-pixel mark while a missing bot measurement stays blank', async () => {
  // Arrange: the microphone measures digital silence and the bot reports no level
  const fakes = installBrowserFakes()
  const { AcousticMonitor } = await import('./acoustic')
  const { elements, micCanvas, canvas } = makeElements()
  const monitor = new AcousticMonitor(elements)
  const window = { startSeconds: 90, endSeconds: 100, seekable: true }
  const seek = makeSeek(90, 99.95)
  const { context, analyser } = makeMicContext()
  analyser.amplitude = 0
  monitor.start(context)
  monitor.setMicrophone({} as MediaStream)
  monitor.setBotView(makeBotView(seek))
  monitor.setWaveform({ window, projectionWindow: window, positionSeconds: 100 })
  try {
    // Act
    fakes.advanceFrame(performance.now() + 16)

    // Assert: silence is data with a zero percent bin, while no observation leaves no bar
    const micBars = micCanvas.context.bars()
    expect(micBars).toHaveLength(1)
    expect(micBars[0].height).toBe(2)
    expect(micBars[0].fillStyle).toBe('#9aa5b1')
    expect(canvas.context.bars()).toHaveLength(0)
  } finally {
    monitor.stop()
    fakes.restore()
  }
})

test('muting skips microphone bins, keeps older ones, and resumes with fresh samples only', async () => {
  // Arrange: a live window where the microphone samples before and after a muted gap
  const fakes = installBrowserFakes()
  const { AcousticMonitor } = await import('./acoustic')
  const { elements, micCanvas } = makeElements()
  const monitor = new AcousticMonitor(elements)
  const window = { startSeconds: 90, endSeconds: 100, seekable: true }
  const seek = makeSeek(90, 95.05)
  const { context, analyser } = makeMicContext()
  analyser.amplitude = 0.5
  monitor.start(context)
  monitor.setMicrophone({} as MediaStream)
  monitor.setBotView(makeBotView(seek))
  monitor.setWaveform({ window, projectionWindow: window, positionSeconds: 100 })
  let nowMs = performance.now()
  try {
    nowMs += 16
    fakes.advanceFrame(nowMs)
    expect(micCanvas.context.bars()).toHaveLength(1)

    // Act: mute while the live edge advances, then unmute at a later edge
    monitor.setMicrophoneMuted(true)
    seek.liveEdgeSeconds = 97.05
    nowMs += 16
    fakes.advanceFrame(nowMs)
    monitor.setMicrophoneMuted(false)
    seek.liveEdgeSeconds = 98.05
    nowMs += 16
    fakes.advanceFrame(nowMs)

    // Assert: the muted edge left no bin and the older bin survived
    expect(micCanvas.context.bars().map((bar) => bar.x)).toEqual([barX(95.05, 90, 100), barX(98.05, 90, 100)])
    expect(micCanvas.context.bars().some((bar) => bar.x === barX(97.05, 90, 100))).toBe(false)
  } finally {
    monitor.stop()
    fakes.restore()
  }
})

test('multiple microphone frames at a stalled edge share one bin and keep the loudest level', async () => {
  // Arrange: the SDK edge does not advance across three frames
  const fakes = installBrowserFakes()
  const { AcousticMonitor } = await import('./acoustic')
  const { elements, micCanvas } = makeElements()
  const monitor = new AcousticMonitor(elements)
  const window = { startSeconds: 90, endSeconds: 100, seekable: true }
  const seek = makeSeek(90, 99.95)
  const { context, analyser } = makeMicContext()
  monitor.start(context)
  monitor.setMicrophone({} as MediaStream)
  monitor.setBotView(makeBotView(seek))
  monitor.setWaveform({ window, projectionWindow: window, positionSeconds: 100 })
  let nowMs = performance.now()
  try {
    // Act: quiet, loud, then quiet again at the same edge
    analyser.amplitude = 0.1
    nowMs += 16
    fakes.advanceFrame(nowMs)
    analyser.amplitude = 0.5
    nowMs += 16
    fakes.advanceFrame(nowMs)
    analyser.amplitude = 0.05
    nowMs += 16
    fakes.advanceFrame(nowMs)

    // Assert: one bin holds the loudest measurement and skipped intervals stay empty
    const bars = micCanvas.context.bars()
    expect(bars).toHaveLength(1)
    expect(bars[0].x).toBe(barX(99.95, 90, 100))
    expect(bars[0].height).toBe(waveformBarHeight(meterPercent(dbfs(0.5))))
  } finally {
    monitor.stop()
    fakes.restore()
  }
})

test('replacing the bot view, detaching and stopping clear both waveform histories and canvases', async () => {
  // Arrange: both rows have a bar under the first view
  const fakes = installBrowserFakes()
  const { AcousticMonitor } = await import('./acoustic')
  const { elements, micCanvas, canvas } = makeElements()
  const monitor = new AcousticMonitor(elements)
  const window = { startSeconds: 90, endSeconds: 100, seekable: true }
  const seek = makeSeek(90, 99.95)
  const { context, analyser } = makeMicContext()
  analyser.amplitude = 0.5
  monitor.start(context)
  monitor.setMicrophone({} as MediaStream)
  monitor.setBotView(makeBotView(seek))
  monitor.setWaveform({ window, projectionWindow: window, positionSeconds: 100 })
  let nowMs = performance.now()
  const fill = (): void => {
    monitor.observeAudioLevel({ level: 20, voiceActivity: true }, 99.95, window)
    nowMs += 16
    fakes.advanceFrame(nowMs)
  }
  try {
    fill()
    expect(micCanvas.context.bars()).toHaveLength(1)
    expect(canvas.context.bars()).toHaveLength(1)

    // Act: replace the active bot view while the microphone is muted
    monitor.setMicrophoneMuted(true)
    monitor.setBotView(makeBotView(makeSeek(90, 99.95)))
    nowMs += 16
    fakes.advanceFrame(nowMs)

    // Assert
    expect(micCanvas.context.bars()).toHaveLength(0)
    expect(canvas.context.bars()).toHaveLength(0)

    // Act: collect again, then detach
    monitor.setMicrophoneMuted(false)
    fill()
    expect(micCanvas.context.bars()).toHaveLength(1)
    expect(canvas.context.bars()).toHaveLength(1)
    monitor.setMicrophoneMuted(true)
    monitor.setWaveform(undefined)
    nowMs += 16
    fakes.advanceFrame(nowMs)

    // Assert
    expect(micCanvas.context.bars()).toHaveLength(0)
    expect(canvas.context.bars()).toHaveLength(0)

    // Act: collect again, then stop
    monitor.setMicrophoneMuted(false)
    monitor.setWaveform({ window, projectionWindow: window, positionSeconds: 100 })
    fill()
    expect(micCanvas.context.bars()).toHaveLength(1)
    expect(canvas.context.bars()).toHaveLength(1)
    monitor.stop()

    // Assert
    expect(micCanvas.context.bars()).toHaveLength(0)
    expect(canvas.context.bars()).toHaveLength(0)
  } finally {
    monitor.stop()
    fakes.restore()
  }
})

test('microphone levels arriving during paused review update only the live end', async () => {
  // Arrange: a paused review with the cursor a quarter of the way through the window
  const fakes = installBrowserFakes()
  const { AcousticMonitor } = await import('./acoustic')
  const { elements, micCanvas, canvas } = makeElements()
  const monitor = new AcousticMonitor(elements)
  const window = { startSeconds: 90, endSeconds: 110, seekable: true }
  const seek = makeSeek(90, 109.95)
  const { context, analyser } = makeMicContext()
  analyser.amplitude = 0.5
  monitor.start(context)
  monitor.setMicrophone({} as MediaStream)
  monitor.setBotView(makeBotView(seek))
  monitor.setWaveform({ window, projectionWindow: window, positionSeconds: 95 })
  monitor.observeAudioLevel({ level: 20, voiceActivity: true }, 94.05, window)
  try {
    // Act: the live microphone samples while the review position stays paused
    fakes.advanceFrame(performance.now() + 16)

    // Assert: the microphone bar sits at the live end, not at the paused cursor
    const micBars = micCanvas.context.bars()
    const botBars = canvas.context.bars()
    expect(micBars).toHaveLength(1)
    expect(micBars[0].x).toBe(barX(109.95, 90, 110))
    expect(micBars[0].x).toBeGreaterThan(0.25 * 480)
    expect(micBars[0].fillStyle).toBe('#9aa5b1')
    expect(botBars).toHaveLength(1)
    expect(botBars[0].x).toBe(barX(94.05, 90, 110))
    expect(botBars[0].fillStyle).toBe('#2dd4bf')

    // Act: re-render the same paused snapshot
    monitor.setWaveform({ window, projectionWindow: window, positionSeconds: 95 })
    fakes.advanceFrame(performance.now() + 32)

    // Assert: the microphone history survives the paused re-render
    expect(micCanvas.context.bars()).toHaveLength(1)
  } finally {
    monitor.stop()
    fakes.restore()
  }
})

test('both rows stay aligned while a drag is frozen and drop bins beyond the frozen window', async () => {
  // Arrange: both rows record a peak inside a window that will be frozen by a drag
  const fakes = installBrowserFakes()
  const { AcousticMonitor } = await import('./acoustic')
  const { elements, micCanvas, canvas } = makeElements()
  const monitor = new AcousticMonitor(elements)
  const frozen = { startSeconds: 90, endSeconds: 100, seekable: true }
  const live = { startSeconds: 90, endSeconds: 110, seekable: true }
  const seek = makeSeek(90, 94.05)
  const { context, analyser } = makeMicContext()
  analyser.amplitude = 0.5
  monitor.start(context)
  monitor.setMicrophone({} as MediaStream)
  monitor.setBotView(makeBotView(seek))
  monitor.setWaveform({ window: frozen, projectionWindow: frozen, positionSeconds: 100 })
  let nowMs = performance.now()
  try {
    nowMs += 16
    fakes.advanceFrame(nowMs)
    seek.liveEdgeSeconds = 100
    monitor.observeAudioLevel({ level: 20, voiceActivity: true }, 94.05, frozen)

    // Act: freeze the projection, advance the real window, and collect levels past the frozen edge
    seek.liveEdgeSeconds = 110
    monitor.setWaveform({ window: live, projectionWindow: frozen, positionSeconds: 95 })
    monitor.observeAudioLevel({ level: 20, voiceActivity: true }, 109.95, live)
    nowMs += 16
    fakes.advanceFrame(nowMs)

    // Assert: both rows draw the in-window bin at the same column and drop the new out-of-window bins
    const micBars = micCanvas.context.bars()
    const botBars = canvas.context.bars()
    expect(micBars).toHaveLength(1)
    expect(botBars).toHaveLength(1)
    expect(micBars[0].x).toBe(barX(94.05, 90, 100))
    expect(botBars[0].x).toBe(micBars[0].x)
    expect(micBars.some((bar) => bar.x === barX(109.95, 90, 100))).toBe(false)
    expect(botBars.some((bar) => bar.x === barX(109.95, 90, 100))).toBe(false)
  } finally {
    monitor.stop()
    fakes.restore()
  }
})

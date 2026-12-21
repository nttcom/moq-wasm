import { expect, test } from '@playwright/test'
import type { AudioLevel, SourceView } from 'moq-wasm/media'
import type { AcousticElements } from './acoustic'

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

  clearRect(): void {}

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
  height = 96
  clientWidth = 480
  clientHeight = 48
  readonly context = new FakeContext()

  getContext(): FakeContext {
    return this.context
  }
}

function makeElements(): {
  elements: AcousticElements
  botMeter: FakeElement
  botFill: FakeElement
  botRms: FakeElement
  botSpeaking: FakeElement
  canvas: FakeCanvas
} {
  const create = (): FakeElement => new FakeElement()
  const botMeter = create()
  const botFill = create()
  const botRms = create()
  const botSpeaking = create()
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
      botWaveform: canvas as unknown as HTMLCanvasElement
    },
    botMeter,
    botFill,
    botRms,
    botSpeaking,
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
      ({ '--accent': '#2dd4bf', '--text-subtle': '#7b8695', '--border-strong': '#3a4451' })[name] ?? ''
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

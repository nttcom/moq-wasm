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

function makeElements(): {
  elements: AcousticElements
  botMeter: FakeElement
  botFill: FakeElement
  botRms: FakeElement
  botSpeaking: FakeElement
} {
  const create = (): FakeElement => new FakeElement()
  const botMeter = create()
  const botFill = create()
  const botRms = create()
  const botSpeaking = create()
  const canvas = { width: 640, height: 96, getContext: () => null }
  return {
    elements: {
      micMeter: create() as unknown as HTMLElement,
      micFill: create() as unknown as HTMLElement,
      micPeak: create() as unknown as HTMLElement,
      micRms: create() as unknown as HTMLElement,
      micPeakValue: create() as unknown as HTMLElement,
      micSpeaking: create() as unknown as HTMLElement,
      micCanvas: canvas as unknown as HTMLCanvasElement,
      botMeter: botMeter as unknown as HTMLElement,
      botFill: botFill as unknown as HTMLElement,
      botPeak: create() as unknown as HTMLElement,
      botRms: botRms as unknown as HTMLElement,
      botPeakValue: create() as unknown as HTMLElement,
      botSpeaking: botSpeaking as unknown as HTMLElement
    },
    botMeter,
    botFill,
    botRms,
    botSpeaking
  }
}

test('the bot meter follows the playing audio level from the bot view and releases when none plays', async () => {
  // Arrange: fake animation frames and a bot view reporting the playing object's level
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
  install('getComputedStyle', () => ({ getPropertyValue: () => '#2dd4bf' }))
  const { AcousticMonitor } = await import('./acoustic')
  const { elements, botMeter, botFill, botRms, botSpeaking } = makeElements()
  const monitor = new AcousticMonitor(elements)
  let level: AudioLevel | undefined = { level: 20, voiceActivity: true }
  const view = { playingAudioLevel: () => level } as unknown as SourceView
  let nowMs = performance.now()
  const advanceFrame = (): void => {
    const callback = frame
    frame = undefined
    callback?.(nowMs)
  }
  monitor.start({} as AudioContext)
  monitor.setBotView(view)

  try {
    // Act: a frame reads the view's playing level and shows it on the bot meter
    nowMs += 16
    advanceFrame()

    // Assert
    expect(botFill.style.width).not.toBe('0.0%')
    expect(botMeter.dataset.active).toBe('true')
    expect(botSpeaking.dataset.state).toBe('ok')
    expect(botSpeaking.textContent).toBe('発話中')

    // Act: the view reports no playing level and the meter releases back to idle
    level = undefined
    for (let frameIndex = 0; frameIndex < 60; frameIndex += 1) {
      nowMs += 50
      advanceFrame()
    }

    // Assert
    expect(botMeter.dataset.active).toBe('false')
    expect(botSpeaking.dataset.state).toBe('idle')
    expect(botSpeaking.textContent).toBe('待機中')
    expect(botRms.textContent).toBe('−∞ dBFS')
    expect(botFill.style.width).toBe('0.0%')
  } finally {
    monitor.stop()
    for (const [name, descriptor] of originals) {
      if (descriptor) {
        Object.defineProperty(globalThis, name, descriptor)
      } else {
        Reflect.deleteProperty(globalThis, name)
      }
    }
  }
})

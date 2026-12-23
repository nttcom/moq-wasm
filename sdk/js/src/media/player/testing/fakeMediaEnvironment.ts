const MILLIS_PER_SECOND = 1_000
const MICROS_PER_SECOND = 1_000_000
const FAKED_GLOBALS = [
  'performance',
  'setTimeout',
  'clearTimeout',
  'AudioContext',
  'AudioData',
  'GainNode',
  'AudioBufferSourceNode'
] as const

type Timer = { id: number; dueMs: number; callback: () => void }

export type FakeGain = { initial: number; targets: { value: number; timeConstant: number }[] }

export type FakeAudioContext = AudioContext & {
  readonly lifecycleCalls: string[]
  readonly bufferSampleRates: number[]
}

export class FakeMediaEnvironment {
  nowMs = 1_000
  outputStartUpMs = 0
  readonly sourceStarts: { when: number; offset: number; stopped: boolean }[] = []
  readonly gains: FakeGain[] = []
  readonly audioContexts: FakeAudioContext[] = []
  private timers: Timer[] = []
  private nextTimerId = 1
  private readonly originals = new Map<string, PropertyDescriptor | undefined>()

  private constructor(private readonly outputLatencySeconds: number) {}

  get pendingTimers(): number {
    return this.timers.length
  }

  static install({ outputLatencySeconds }: { outputLatencySeconds: number }): FakeMediaEnvironment {
    const environment = new FakeMediaEnvironment(outputLatencySeconds)
    const fakes = environment.fakeGlobals()
    for (const name of FAKED_GLOBALS) {
      environment.originals.set(name, Object.getOwnPropertyDescriptor(globalThis, name))
      Object.defineProperty(globalThis, name, { value: fakes[name], configurable: true, writable: true })
    }
    return environment
  }

  uninstall(): void {
    for (const [name, descriptor] of this.originals) {
      if (descriptor) {
        Object.defineProperty(globalThis, name, descriptor)
      } else {
        Reflect.deleteProperty(globalThis, name)
      }
    }
  }

  advanceTo(targetMs: number): void {
    for (let due = this.nextDueTimer(targetMs); due; due = this.nextDueTimer(targetMs)) {
      this.timers = this.timers.filter((timer) => timer !== due)
      this.nowMs = Math.max(this.nowMs, due.dueMs)
      due.callback()
    }
    this.nowMs = targetMs
  }

  private nextDueTimer(targetMs: number): Timer | undefined {
    const [earliest] = this.timers.toSorted((left, right) => left.dueMs - right.dueMs)
    return earliest && earliest.dueMs <= targetMs ? earliest : undefined
  }

  private fakeGlobals(): Record<(typeof FAKED_GLOBALS)[number], unknown> {
    const environment = this
    return {
      performance: { now: () => environment.nowMs, timeOrigin: 0 },
      setTimeout: (callback: () => void, delayMs = 0) => {
        const id = environment.nextTimerId++
        environment.timers.push({ id, dueMs: environment.nowMs + delayMs, callback })
        return id
      },
      clearTimeout: (id: number | undefined) => {
        environment.timers = environment.timers.filter((timer) => timer.id !== id)
      },
      AudioContext: class {
        readonly state = 'running'
        readonly destination = {}
        readonly sampleRate: number
        private readonly createdAtMs = environment.nowMs
        readonly lifecycleCalls: string[] = []
        readonly bufferSampleRates: number[] = []

        constructor({ sampleRate }: { sampleRate: number }) {
          this.sampleRate = sampleRate
          environment.audioContexts.push(this as unknown as FakeAudioContext)
        }

        get currentTime(): number {
          return environment.nowMs / MILLIS_PER_SECOND
        }

        get outputLatency(): number {
          const startingUp = environment.nowMs - this.createdAtMs < environment.outputStartUpMs
          return startingUp ? 0 : environment.outputLatencySeconds
        }

        createBuffer(_channelCount: number, length: number, sampleRate: number) {
          this.bufferSampleRates.push(sampleRate)
          return { duration: length / sampleRate, copyToChannel() {} }
        }

        async suspend(): Promise<void> {
          this.lifecycleCalls.push('suspend')
        }

        async resume(): Promise<void> {
          this.lifecycleCalls.push('resume')
        }

        async close(): Promise<void> {
          this.lifecycleCalls.push('close')
        }
      },
      AudioData: class {
        constructor({ sampleRate, numberOfFrames }: AudioDataInit) {
          return fakeAudioData(sampleRate, numberOfFrames)
        }
      },
      GainNode: class {
        readonly gain: { setTargetAtTime(value: number, startTime: number, timeConstant: number): void }

        constructor(_context: unknown, { gain = 1 }: GainOptions = {}) {
          const made: FakeGain = { initial: gain, targets: [] }
          environment.gains.push(made)
          this.gain = {
            setTargetAtTime: (value, _startTime, timeConstant) => {
              made.targets.push({ value, timeConstant })
            }
          }
        }

        connect() {}
        disconnect() {}
      },
      AudioBufferSourceNode: class {
        readonly buffer: unknown
        private started: { when: number; offset: number; stopped: boolean } | undefined

        constructor(_context: unknown, { buffer }: { buffer: unknown }) {
          this.buffer = buffer
        }

        connect() {}
        addEventListener() {}

        start(when: number, offset = 0) {
          this.started = { when, offset, stopped: false }
          environment.sourceStarts.push(this.started)
        }

        stop() {
          if (this.started) {
            this.started.stopped = true
          }
        }
      }
    }
  }
}

export function fakeAudioData(sampleRate: number, numberOfFrames: number): AudioData {
  return {
    sampleRate,
    numberOfFrames,
    numberOfChannels: 1,
    duration: (numberOfFrames * MICROS_PER_SECOND) / sampleRate,
    copyTo() {},
    close() {}
  } as unknown as AudioData
}

export function fakeVideoFrame(timestamp: number): VideoFrame {
  return { timestamp, close() {} } as unknown as VideoFrame
}

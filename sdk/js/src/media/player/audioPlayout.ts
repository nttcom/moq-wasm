import {
  type Channels,
  crossfadeSamples,
  insertRepetition,
  joinAfterSkip,
  lastPeriod,
  repeatPeriod,
  samplesFor,
  trimRepetition
} from './audioSplice'
import { positionMicrosFrom } from './playoutClock'

const MILLIS_PER_SECOND = 1_000
const MICROS_PER_MILLI = 1_000
/// Within this distance a chunk continues the previous one sample for sample
/// and the difference is reported as drift for the clock to absorb. Capture
/// timestamps are millisecond-precise, `currentTime` advances a render
/// quantum at a time and `outputLatency` can be revised after start-up, so a
/// chunk placed on its own target would leave a gap or an overlap each time;
/// only a hole this wide in the source is played as a hole.
const CONTIGUOUS_TOLERANCE_MS = 100
const RENDERING_POLL_MS = 10
const CONCEALMENT_LEAD_MS = 20
const CONCEALMENT_CHUNK_MS = 10
const CONCEALMENT_FADE_MS = 300
const VOLUME_RAMP_SECONDS = 0.02

type Output = {
  context: AudioContext
  gain: GainNode
}

type Chunk = {
  channels: Channels
  sampleRate: number
  captureMicros: number | undefined
  playoutTimeAt: (nowMs: number) => number
  joinFrom: Channels | undefined
  heldBack: boolean
}

/// The source has nothing to play from `captureMicros` on.
type Silence = {
  captureMicros: number
  playoutTimeAt: (nowMs: number) => number
}

type Scheduled = {
  captureMicros: number | undefined
  atMs: number
}

type Concealment = { period: Channels; played: number }

type Held = {
  sources: { buffer: AudioBuffer; startAt: number }[]
  contextTime: number
  nowMs: number
}

export class AudioPlayout {
  private output: Output | undefined
  private volume = 1
  private compressionRate = 1
  private compressionDebtSamples = 0
  private skippedHead: Channels | undefined
  private readonly sources = new Map<AudioBufferSourceNode, number>()
  private readonly waiting: (Chunk | Silence)[] = []
  private writeHead: number | undefined
  private renderingPoll: ReturnType<typeof setTimeout> | undefined
  private concealmentTimer: ReturnType<typeof setTimeout> | undefined
  private lastChunk: { channels: Channels; sampleRate: number } | undefined
  private concealment: Concealment | undefined
  private last: Scheduled | undefined
  private silent = false
  private held: Held | undefined
  breaks = 0
  shedMs = 0
  /// The sound repeated in place of lost audio, counted once the audio after
  /// it shows that it was lost and not silence.
  concealedMs = 0

  constructor(
    private readonly onDrift: (driftMs: number, captureMicros: number) => void,
    private readonly givenContext?: (sampleRate: number) => AudioContext
  ) {}

  openInput(): AudioPlayout {
    return new AudioPlayout(
      () => undefined,
      (sampleRate) => (this.output ?? this.ensureOutput(sampleRate)).context
    )
  }

  prepare(sampleRate: number): void {
    this.ensureOutput(sampleRate)
  }

  /// `heldBack` audio is the first after a silence, which its publisher sends
  /// together with the frame behind it, a frame late. What of it has passed its
  /// time is cut, so that it does not push back the sound behind it.
  play(
    audioData: AudioData,
    captureMicros: number | undefined,
    playoutTimeAt: (nowMs: number) => number,
    heldBack = false
  ): void {
    const output = this.ensureOutput(audioData.sampleRate)
    const chunk = {
      channels: copyChannels(audioData, audioData.numberOfFrames),
      sampleRate: audioData.sampleRate,
      captureMicros,
      playoutTimeAt,
      joinFrom: this.skippedHead,
      heldBack
    }
    this.skippedHead = undefined
    this.place(output, chunk)
  }

  /// The source is silent from `captureMicros` until the next chunk: that gap
  /// is neither concealed nor counted as a break, and what was concealed while
  /// the news of it was on its way was no loss.
  silence(sampleRate: number, captureMicros: number, playoutTimeAt: (nowMs: number) => number): void {
    this.place(this.ensureOutput(sampleRate), { captureMicros, playoutTimeAt })
  }

  skip(audioData: AudioData): void {
    this.skippedHead ??= copyChannels(
      audioData,
      Math.min(audioData.numberOfFrames, crossfadeSamples(audioData.sampleRate))
    )
    this.shedMs += audioData.duration / MICROS_PER_MILLI
  }

  flush(): void {
    this.countConcealed()
    this.silent = false
    this.stopSources()
    clearTimeout(this.renderingPoll)
    this.renderingPoll = undefined
    if (this.held) {
      this.held.sources = []
    }
    this.waiting.length = 0
    this.writeHead = undefined
    this.last = undefined
    this.skippedHead = undefined
    this.compressionDebtSamples = 0
    this.lastChunk = undefined
  }

  setCompressionRate(compressionRate: number): void {
    this.compressionRate = compressionRate
    if (compressionRate === 1) {
      this.compressionDebtSamples = 0
    }
  }

  setVolume(volume: number, rampSeconds = VOLUME_RAMP_SECONDS): void {
    this.volume = volume
    if (this.output) {
      const { context, gain } = this.output
      gain.gain.setTargetAtTime(volume, context.currentTime, rampSeconds)
    }
  }

  setPaused(paused: boolean): void {
    if (paused === (this.held !== undefined)) {
      return
    }
    if (paused) {
      this.hold()
    } else {
      this.release()
    }
  }

  async suspend(): Promise<void> {
    if (!this.givenContext) {
      await this.output?.context.suspend()
    }
  }

  async resume(): Promise<void> {
    if (!this.givenContext) {
      await this.output?.context.resume()
    }
  }

  close(): void {
    this.flush()
    if (this.output) {
      this.releaseOutput(this.output)
      this.output = undefined
    }
  }

  /// A context reports an output latency of 0 while it starts.
  outputReady(): boolean {
    const context = this.output?.context
    return context !== undefined && isRendering(context) && context.outputLatency > 0
  }

  outputLatencyMs(): number {
    return (this.output?.context.outputLatency || 0) * MILLIS_PER_SECOND
  }

  scheduleAheadMs(): number {
    return this.outputLatencyMs() + CONCEALMENT_LEAD_MS
  }

  positionMicrosAt(nowMs: number): number | undefined {
    return positionMicrosFrom(this.last, nowMs)
  }

  private hold(): void {
    const sources = [...this.sources].map(([source, startAt]) => ({ buffer: source.buffer!, startAt }))
    this.stopSources()
    this.held = { sources, contextTime: this.output?.context.currentTime ?? 0, nowMs: performance.now() }
  }

  private stopSources(): void {
    for (const source of this.sources.keys()) {
      source.stop()
    }
    this.sources.clear()
    clearTimeout(this.concealmentTimer)
    this.concealmentTimer = undefined
  }

  private release(): void {
    const held = this.held!
    this.held = undefined
    if (this.last) {
      this.last.atMs += performance.now() - held.nowMs
    }
    const output = this.output
    if (!output) {
      return
    }
    const shift = output.context.currentTime - held.contextTime
    for (const { buffer, startAt } of held.sources) {
      if (startAt + shift + buffer.duration > output.context.currentTime) {
        this.startBuffer(output, buffer, startAt + shift)
      }
    }
    if (this.writeHead !== undefined) {
      this.writeHead += shift
      this.armConcealment(output)
    }
    if (this.waiting.length > 0) {
      this.awaitRendering(output)
    }
  }

  private place(output: Output, item: Chunk | Silence): void {
    if (!this.held && isRendering(output.context) && this.waiting.length === 0) {
      this.schedule(output, item)
      return
    }
    this.waiting.push(item)
    if (!this.held) {
      this.awaitRendering(output)
    }
  }

  private schedule(output: Output, item: Chunk | Silence): void {
    if (!('channels' in item)) {
      this.fallSilent(item)
    } else if (this.silent) {
      this.resumeFromSilence(output, item)
    } else {
      this.scheduleChunk(output, item)
    }
  }

  private fallSilent({ captureMicros, playoutTimeAt }: Silence): void {
    clearTimeout(this.concealmentTimer)
    this.concealmentTimer = undefined
    this.concealment = undefined
    this.lastChunk = undefined
    this.silent = true
    this.last = { captureMicros, atMs: playoutTimeAt(performance.now()) }
  }

  private resumeFromSilence(output: Output, chunk: Chunk): void {
    this.silent = false
    const { context } = output
    const nowMs = performance.now()
    const atMs = chunk.playoutTimeAt(nowMs)
    const target = contextTimeFor(context, atMs, nowMs)
    const startAt = Math.max(target, context.currentTime, this.writeHead ?? 0)
    const passed = chunk.heldBack ? Math.round((startAt - target) * chunk.sampleRate) : 0
    if (!chunk.heldBack && chunk.captureMicros !== undefined) {
      this.onDrift((startAt - target) * MILLIS_PER_SECOND, chunk.captureMicros)
    }
    this.last = { captureMicros: chunk.captureMicros, atMs }
    this.writeHead = undefined
    if (passed >= chunk.channels[0].length) {
      return
    }
    const channels = chunk.channels.map((channel) => channel.subarray(passed))
    this.lastChunk = { channels, sampleRate: chunk.sampleRate }
    this.start(output, channels, chunk.sampleRate, startAt)
  }

  private scheduleChunk(output: Output, chunk: Chunk): void {
    const { context } = output
    const nowMs = performance.now()
    const atMs = chunk.playoutTimeAt(nowMs)
    const target = contextTimeFor(context, atMs, nowMs)
    const continues =
      this.writeHead !== undefined &&
      this.writeHead >= context.currentTime &&
      (this.concealment !== undefined ||
        Math.abs(this.writeHead - target) * MILLIS_PER_SECOND < CONTIGUOUS_TOLERANCE_MS)
    const startAt = continues ? this.writeHead! : Math.max(target, context.currentTime)
    if (!continues && this.writeHead !== undefined) {
      this.breaks += 1
    }
    if (chunk.captureMicros !== undefined) {
      this.onDrift((startAt - target) * MILLIS_PER_SECOND, chunk.captureMicros)
    }
    const channels = this.splice(
      { ...chunk, joinFrom: chunk.joinFrom ?? this.concealmentHead(chunk.sampleRate) },
      continues
    )
    this.countConcealed()
    this.lastChunk = { channels, sampleRate: chunk.sampleRate }
    this.start(output, channels, chunk.sampleRate, startAt)
    this.last = { captureMicros: chunk.captureMicros, atMs }
  }

  private start(output: Output, channels: Channels, sampleRate: number, startAt: number): void {
    const buffer = output.context.createBuffer(channels.length, channels[0].length, sampleRate)
    channels.forEach((channel, index) => buffer.copyToChannel(channel, index))
    this.startBuffer(output, buffer, startAt)
    this.writeHead = startAt + buffer.duration
    this.armConcealment(output)
  }

  private startBuffer({ context, gain }: Output, buffer: AudioBuffer, startAt: number): void {
    const source = new AudioBufferSourceNode(context, { buffer })
    source.connect(gain)
    source.addEventListener('ended', () => this.sources.delete(source))
    source.start(Math.max(startAt, context.currentTime), Math.max(0, context.currentTime - startAt))
    this.sources.set(source, startAt)
  }

  private armConcealment(output: Output): void {
    clearTimeout(this.concealmentTimer)
    const aheadMs = (this.writeHead! - output.context.currentTime) * MILLIS_PER_SECOND
    this.concealmentTimer = setTimeout(
      () => {
        this.concealmentTimer = undefined
        this.conceal(output)
      },
      Math.max(0, aheadMs - CONCEALMENT_LEAD_MS)
    )
  }

  private conceal(output: Output): void {
    if (
      this.output !== output ||
      this.waiting.length > 0 ||
      this.writeHead === undefined ||
      this.writeHead < output.context.currentTime ||
      !this.lastChunk
    ) {
      return
    }
    const { sampleRate } = this.lastChunk
    if (!this.concealment) {
      const period = lastPeriod(this.lastChunk.channels, sampleRate)
      if (!period) {
        return
      }
      this.concealment = { period, played: 0 }
    }
    const { period, played } = this.concealment
    const fadeSamples = samplesFor(CONCEALMENT_FADE_MS, sampleRate)
    const length = Math.min(samplesFor(CONCEALMENT_CHUNK_MS, sampleRate), fadeSamples - played)
    if (length <= 0) {
      return
    }
    this.concealment.played += length
    this.start(output, repeatPeriod(period, played, length, fadeSamples), sampleRate, this.writeHead)
  }

  private countConcealed(): void {
    if (this.concealment) {
      this.concealedMs += (this.concealment.played * MILLIS_PER_SECOND) / this.lastChunk!.sampleRate
      this.concealment = undefined
    }
  }

  private concealmentHead(sampleRate: number): Channels | undefined {
    if (!this.concealment) {
      return undefined
    }
    const { period, played } = this.concealment
    return repeatPeriod(period, played, crossfadeSamples(sampleRate), samplesFor(CONCEALMENT_FADE_MS, sampleRate))
  }

  private splice(chunk: Chunk, continues: boolean): Channels {
    const originalSamples = chunk.channels[0].length
    let channels =
      continues && chunk.joinFrom ? joinAfterSkip(chunk.joinFrom, chunk.channels, chunk.sampleRate) : chunk.channels
    if (this.compressionRate !== 1) {
      this.compressionDebtSamples += channels[0].length * (1 - 1 / this.compressionRate)
      const resized =
        this.compressionDebtSamples > 0
          ? trimRepetition(channels, chunk.sampleRate, Math.floor(this.compressionDebtSamples))
          : insertRepetition(channels, chunk.sampleRate, Math.floor(-this.compressionDebtSamples))
      if (resized) {
        this.compressionDebtSamples -= channels[0].length - resized[0].length
        channels = resized
      }
    }
    this.shedMs += ((originalSamples - channels[0].length) * MILLIS_PER_SECOND) / chunk.sampleRate
    return channels
  }

  private ensureOutput(sampleRate: number): Output {
    const given = this.givenContext?.(sampleRate)
    const current = given ? this.output?.context === given : this.output?.context.sampleRate === sampleRate
    if (this.output && !current) {
      this.flush()
      this.releaseOutput(this.output)
      this.output = undefined
    }
    if (!this.output) {
      const context = given ?? new AudioContext({ sampleRate })
      const gain = new GainNode(context, { gain: this.volume })
      gain.connect(context.destination)
      if (!given && context.state === 'suspended') {
        void context.resume()
      }
      this.output = { context, gain }
    }
    return this.output
  }

  private releaseOutput(output: Output): void {
    if (this.givenContext) {
      output.gain.disconnect()
    } else {
      void output.context.close()
    }
  }

  private awaitRendering(output: Output): void {
    if (this.renderingPoll !== undefined) {
      return
    }
    this.renderingPoll = setTimeout(() => {
      this.renderingPoll = undefined
      if (this.output !== output || this.held) {
        return
      }
      if (!isRendering(output.context)) {
        this.awaitRendering(output)
        return
      }
      for (const item of this.waiting.splice(0)) {
        this.schedule(output, item)
      }
    }, RENDERING_POLL_MS)
  }
}

function contextTimeFor(context: AudioContext, atMs: number, nowMs: number): number {
  return context.currentTime + (atMs - nowMs) / MILLIS_PER_SECOND - (context.outputLatency || 0)
}

function copyChannels(audioData: AudioData, frameCount: number): Channels {
  return Array.from({ length: audioData.numberOfChannels }, (_, planeIndex) => {
    const channel = new Float32Array(frameCount)
    audioData.copyTo(channel, { planeIndex, format: 'f32-planar', frameCount })
    return channel
  })
}

function isRendering(context: AudioContext): boolean {
  return context.state === 'running' && context.currentTime > 0
}

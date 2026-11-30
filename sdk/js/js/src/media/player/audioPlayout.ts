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

const MILLIS_PER_SECOND = 1_000
const MICROS_PER_MILLI = 1_000
const POSITION_STALE_MS = 1_000
/// Within this distance a chunk continues the previous one sample for sample
/// and the difference is reported as drift for the clock to absorb. Capture
/// timestamps are millisecond-precise, `currentTime` advances a render
/// quantum at a time and `outputLatency` can be revised after start-up, so a
/// chunk placed on its own target would leave a gap or an overlap each time;
/// only a hole this wide in the source is played as a hole.
const CONTIGUOUS_TOLERANCE_MS = 100
const RENDERING_POLL_MS = 10
/// Concealment starts this long before the scheduled sound runs out with no
/// chunk queued after it.
const CONCEALMENT_LEAD_MS = 20
const CONCEALMENT_CHUNK_MS = 10
/// How long a repetition takes to fade out to silence.
const CONCEALMENT_FADE_MS = 300
const VOLUME_RAMP_SECONDS = 0.02

type Output = {
  context: AudioContext
  gain: GainNode
}

/// The playout time is asked for when the chunk is scheduled, not when it
/// arrives: a chunk that waited for the context must be placed against the
/// clock as it stands after the chunks before it have moved it.
type Chunk = {
  channels: Channels
  sampleRate: number
  captureMicros: number | undefined
  playoutTimeAt: (nowMs: number) => number
  joinFrom: Channels | undefined
}

type Scheduled = {
  captureMicros: number | undefined
  atMs: number
}

type Concealment = { period: Channels; played: number }

/// The sound a pause stopped: each buffer with the context time it started
/// at, and where the pause fell on the context's and the page's clock.
type Held = {
  sources: { buffer: AudioBuffer; startAt: number }[]
  contextTime: number
  nowMs: number
}

/// Plays decoded audio through an AudioContext running at the stream's sample
/// rate, or through the one it is given, which resamples a stream at another
/// rate. Chunks are appended whole at a write head so the waveform stays
/// continuous, and how far the write head sits from the time the clock asked
/// for is reported as drift, which lets the clock follow the audio device: a
/// chunk that is late is not trimmed, it starts now and moves the clock. A
/// chunk without a capture timestamp is not on the clock's timeline, so it
/// reports no drift.
/// Chunks that arrive before the context renders wait for it, because a
/// context reports `running` before its clock has started, and chunks that
/// arrive while others are waiting queue behind them so the order holds.
/// Chunks that are skipped are not heard; the chunk played after them fades
/// in from the head of the first one, which is what the sound heard so far
/// continues into. A compression rate above 1 removes repetitions of the
/// waveform from the chunks until they are that much shorter; a rate below 1
/// plays repetitions again until they are that much longer. A chunk that
/// ends before or after the next one is due reports the difference as drift,
/// so the clock follows what was removed or added.
/// When the scheduled sound is about to run out with no chunk queued, its last
/// pitch period repeats, fading out, until a chunk arrives. That chunk fades in
/// from the repetition and starts where it ended, so it reports the repetition
/// as drift.
/// Pausing stops the scheduled sound and keeps it, and queues the chunks played
/// meanwhile; resuming starts it again from where it stopped. The context runs
/// on throughout, so pausing one playout leaves other sound on a shared
/// context playing.
export class AudioPlayout {
  private output: Output | undefined
  private volume = 1
  private compressionRate = 1
  private compressionDebtSamples = 0
  private skippedHead: Channels | undefined
  private readonly sources = new Map<AudioBufferSourceNode, number>()
  private readonly waiting: Chunk[] = []
  private writeHead: number | undefined
  private renderingPoll: ReturnType<typeof setTimeout> | undefined
  private concealmentTimer: ReturnType<typeof setTimeout> | undefined
  private lastChunk: { channels: Channels; sampleRate: number } | undefined
  private concealment: Concealment | undefined
  private last: Scheduled | undefined
  private held: Held | undefined
  breaks = 0
  shedMs = 0
  concealedMs = 0

  /// Without `givenContext` the playout opens and closes an AudioContext of
  /// its own. A given context belongs to the caller: the playout only
  /// disconnects its nodes from it and never suspends or closes it.
  constructor(
    private readonly onDrift: (driftMs: number, captureMicros: number) => void,
    private readonly givenContext?: (sampleRate: number) => AudioContext
  ) {}

  /// Another input mixed into this playout's context through a gain of its
  /// own. It reports no drift, so this playout alone moves the clock; closing
  /// it disconnects its gain and leaves the context open. The context stays at
  /// the rate of this playout's stream; a buffer at another rate is resampled
  /// by the context.
  openInput(): AudioPlayout {
    return new AudioPlayout(
      () => undefined,
      (sampleRate) => (this.output ?? this.ensureOutput(sampleRate)).context
    )
  }

  /// Opens the context ahead of the first chunk so that its start-up has
  /// passed by the time the chunk is due.
  prepare(sampleRate: number): void {
    this.ensureOutput(sampleRate)
  }

  play(audioData: AudioData, captureMicros: number | undefined, playoutTimeAt: (nowMs: number) => number): void {
    const output = this.ensureOutput(audioData.sampleRate)
    const chunk = {
      channels: copyChannels(audioData, audioData.numberOfFrames),
      sampleRate: audioData.sampleRate,
      captureMicros,
      playoutTimeAt,
      joinFrom: this.skippedHead
    }
    this.skippedHead = undefined
    if (!this.held && isRendering(output.context) && this.waiting.length === 0) {
      this.schedule(output, chunk)
    } else {
      this.waiting.push(chunk)
      if (!this.held) {
        this.awaitRendering(output)
      }
    }
  }

  skip(audioData: AudioData): void {
    this.skippedHead ??= copyChannels(
      audioData,
      Math.min(audioData.numberOfFrames, crossfadeSamples(audioData.sampleRate))
    )
    this.shedMs += audioData.duration / MICROS_PER_MILLI
  }

  flush(): void {
    for (const source of this.sources.keys()) {
      source.stop()
    }
    this.sources.clear()
    if (this.held) {
      this.held.sources = []
    }
    this.waiting.length = 0
    this.writeHead = undefined
    this.last = undefined
    this.skippedHead = undefined
    this.compressionDebtSamples = 0
    clearTimeout(this.concealmentTimer)
    this.concealmentTimer = undefined
    this.lastChunk = undefined
    this.concealment = undefined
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

  /// Before resuming, the caller shifts the clock the chunks are placed
  /// against by the length of the pause.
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

  /// Suspending freezes the context clock, so what is scheduled resumes in
  /// place; the caller flushes first when it should not.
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
    if (this.renderingPoll !== undefined) {
      clearTimeout(this.renderingPoll)
      this.renderingPoll = undefined
    }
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

  /// How long before it is heard a chunk has to be scheduled.
  outputLatencyMs(): number {
    return (this.output?.context.outputLatency || 0) * MILLIS_PER_SECOND
  }

  /// How long before it is heard a chunk has to be scheduled so that no
  /// repetition fills in ahead of it.
  scheduleAheadMs(): number {
    return this.outputLatencyMs() + CONCEALMENT_LEAD_MS
  }

  positionMicrosAt(nowMs: number): number | undefined {
    if (!this.last || this.last.captureMicros === undefined || nowMs - this.last.atMs > POSITION_STALE_MS) {
      return undefined
    }
    return this.last.captureMicros + (nowMs - this.last.atMs) * MICROS_PER_MILLI
  }

  private hold(): void {
    const sources = [...this.sources].map(([source, startAt]) => ({ buffer: source.buffer!, startAt }))
    for (const source of this.sources.keys()) {
      source.stop()
    }
    this.sources.clear()
    clearTimeout(this.concealmentTimer)
    this.concealmentTimer = undefined
    this.held = { sources, contextTime: this.output?.context.currentTime ?? 0, nowMs: performance.now() }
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

  private schedule(output: Output, chunk: Chunk): void {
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
    this.concealment = undefined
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

  /// A buffer whose start has passed is played from the part due now.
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

  /// A timer that fires after the sound has already run out, as in a
  /// background tab, leaves the gap silent.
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
    this.concealedMs += (length * MILLIS_PER_SECOND) / sampleRate
    this.start(output, repeatPeriod(period, played, length, fadeSamples), sampleRate, this.writeHead)
  }

  /// What the repetition would have gone on with, for the chunk that ends it
  /// to fade in from.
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

  /// The playout's own context is created on first use, after the Watch
  /// click, so the autoplay policy lets it run. It is replaced when the
  /// stream's sample rate changes so no chunk is resampled on its own. A given
  /// context is asked for on every chunk; the playout moves to whichever it
  /// returns.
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
      for (const chunk of this.waiting.splice(0)) {
        this.schedule(output, chunk)
      }
    }, RENDERING_POLL_MS)
  }
}

/// A sound started at `currentTime + x` is heard `outputLatency` later, so
/// the latency comes off the start time for the sound to be heard at `atMs`.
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

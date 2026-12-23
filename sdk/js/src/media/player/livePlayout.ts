import { AudioPlayout } from './audioPlayout'
import type { AudioLevel } from '../internal/loc'
import { type BufferPolicy, JitterBuffer } from './jitterBuffer'
import { PlayingAudioLevel } from './playingAudioLevel'
import { PlayoutClock, syncOffsetMs, type PlayoutOrigin } from './playoutClock'
import type { MediaKind } from './trackContext'
import { VideoPlayout } from './videoPlayout'

export const DEFAULT_BUFFER_POLICY: BufferPolicy = { minimumMs: 0, maximumMs: Number.POSITIVE_INFINITY }
export type CatchUp = 'speed-up' | 'skip' | 'off'
/// What a sample whose time has passed does: moves the clock back by its
/// miss, or is dropped so a fixed delay never grows.
export type LateSamples = 'move-clock' | 'drop'
/// When a frame is presented: `synced` as the sound captured with it is
/// heard, `video-ahead` as that sound is handed to the audio output, which is
/// the output's latency and 20 ms sooner. The sound follows the picture by
/// that much. `independent` as soon as it is decoded, on no clock: the sound
/// keeps its own buffer and follows the picture by its later arrival, that
/// buffer and the output latency.
export type AudioVideoSync = 'synced' | 'video-ahead' | 'independent'
const WARMUP_MS = 400
const CATCH_UP_COMPRESSION_RATE = 1.1
const CATCH_UP_EXCESS_MS = 20
const MAX_CATCH_UP_MS = 400
/// Arrival jitter is unknown at opening; excess is shed once the jitter buffer settles.
const OPENING_AUDIO_SPREAD_MS = 150
const MICROS_PER_MILLI = 1_000

type Held = { captureMicros: number; arrivedAtMs: number } & (
  { kind: 'video'; frame: VideoFrame } | { kind: 'audio'; audioData: AudioData }
)

export class LivePlayout {
  private readonly clock: PlayoutClock
  private readonly jitterBuffer = new JitterBuffer(DEFAULT_BUFFER_POLICY)
  private readonly audio: AudioPlayout
  private readonly audioLevels = new PlayingAudioLevel()
  private readonly video: VideoPlayout
  private warmup: { timer: ReturnType<typeof setTimeout>; held: Held[] } | undefined
  private newestAudioCaptureMicros: number | undefined
  private newestVideoCaptureMicros: number | undefined
  private audioChunkMs = 0
  private paused = false
  private catchUp: CatchUp = 'skip'
  private holdingOpeningAudioMargin = false
  private lateSamples: LateSamples = 'move-clock'
  audioVideoSync: AudioVideoSync = 'synced'
  private videoLeadMs = 0
  private videoShedMs = 0
  droppedLateAudio = 0
  droppedLateVideo = 0

  constructor(
    showVideo: (frame: VideoFrame) => void,
    onTimeline?: (origin: PlayoutOrigin | undefined) => void,
    audioContext?: AudioContext
  ) {
    this.audio = new AudioPlayout(
      (driftMs, captureMicros) => this.shiftClock(driftMs, captureMicros),
      audioContext && (() => audioContext)
    )
    this.video = new VideoPlayout(showVideo)
    this.clock = new PlayoutClock(onTimeline)
  }

  presentVideo(frame: VideoFrame, arrivedAtMs = performance.now()): void {
    if (this.paused) {
      frame.close()
      return
    }
    const captureMicros = frame.timestamp
    if (!captureMicros || this.audioVideoSync === 'independent') {
      this.video.present(frame, performance.now())
      return
    }
    if (!this.clock.anchored) {
      this.hold({ kind: 'video', frame, captureMicros, arrivedAtMs })
      return
    }
    this.jitterBuffer.observe('video', captureMicros, arrivedAtMs)
    const nowMs = performance.now()
    const leadMs = this.updateVideoLead()
    const master = !this.audioActive()
    const advancedMs = this.advanceVideo(captureMicros)
    if (master) {
      const shedMs = this.videoCatchUpMs((this.excessMs() ?? 0) - leadMs, advancedMs)
      if (shedMs > 0) {
        this.shiftClock(-shedMs, captureMicros)
        this.videoShedMs += shedMs
      }
    }
    if (this.lateSamples === 'drop' && this.isLate(captureMicros, nowMs, leadMs)) {
      frame.close()
      this.droppedLateVideo += 1
      return
    }
    this.video.present(frame, this.playoutTime(captureMicros, nowMs, master, leadMs))
  }

  presentCachedVideo(frame: VideoFrame): void {
    if (this.paused) {
      frame.close()
      return
    }
    this.video.present(frame, performance.now())
  }

  playAudio(audioData: AudioData, captureMicros: number | undefined): void {
    if (this.paused) {
      audioData.close()
      return
    }
    this.audio.prepare(audioData.sampleRate)
    if (!captureMicros) {
      this.audio.play(audioData, undefined, (nowMs) => nowMs)
      audioData.close()
      return
    }
    this.audioChunkMs = audioData.duration / MICROS_PER_MILLI
    if (!this.clock.anchored) {
      this.hold({ kind: 'audio', audioData, captureMicros, arrivedAtMs: performance.now() })
      return
    }
    const arrivedAtMs = performance.now()
    if (this.scheduleAudio(audioData, captureMicros)) {
      this.jitterBuffer.observe('audio', captureMicros, arrivedAtMs)
    }
  }

  setVolume(volume: number, rampSeconds?: number): void {
    this.audio.setVolume(volume, rampSeconds)
  }

  openAudioInput(): AudioPlayout {
    return this.audio.openInput()
  }

  setBufferPolicy(policy: BufferPolicy): void {
    this.jitterBuffer.policy = policy
    this.clock.reset()
    this.newestAudioCaptureMicros = undefined
  }

  bufferPolicy(): BufferPolicy {
    return this.jitterBuffer.policy
  }

  fixedBuffer(): boolean {
    return this.jitterBuffer.fixed
  }

  setCatchUp(catchUp: CatchUp): void {
    this.catchUp = catchUp
  }

  setLateSamples(lateSamples: LateSamples): void {
    this.lateSamples = lateSamples
  }

  setAudioVideoSync(audioVideoSync: AudioVideoSync): void {
    const restart = (audioVideoSync === 'independent') !== (this.audioVideoSync === 'independent')
    this.audioVideoSync = audioVideoSync
    if (restart) {
      this.resetClock()
    }
  }

  dueAt(captureMicros: number): number | undefined {
    return this.clock.dueAt(captureMicros)
  }

  audioPositionMicros(): number | undefined {
    return this.audio.positionMicrosAt(performance.now())
  }

  /// Records the LOC Audio Level of a live audio object captured at
  /// `captureMicros`; `undefined` records that the object carries none.
  recordAudioLevel(captureMicros: number, audioLevel: AudioLevel | undefined): void {
    this.audioLevels.record(captureMicros, audioLevel)
  }

  /// The LOC Audio Level (draft-ietf-moq-loc-04 §2.3.3.2) of the live audio
  /// object playing now; `undefined` when paused, nothing plays, or the object
  /// carries no level.
  playingAudioLevel(): AudioLevel | undefined {
    if (this.paused) {
      return undefined
    }
    return this.audioLevels.levelAt(this.audioPositionMicros())
  }

  targetBufferMs(): number {
    const audio = this.audioActive()
    return this.jitterBuffer.targetMs(audio ? this.audio.scheduleAheadMs() : 0, audio ? this.audioFloorMs() : 0)
  }

  fastestArrivalDelayMs(): number | undefined {
    const fastestDelayMs = this.jitterBuffer.fastestDelayMs()
    return fastestDelayMs === undefined ? undefined : fastestDelayMs + performance.timeOrigin
  }

  arrivalDelayMs(kind: MediaKind): number | undefined {
    const medianDelayMs = this.jitterBuffer.medianDelayMs(kind)
    return medianDelayMs === undefined ? undefined : medianDelayMs + performance.timeOrigin
  }

  arrivalSpreadMs(): number | undefined {
    return this.jitterBuffer.spreadMs()
  }

  outputLatencyMs(): number {
    return this.audioActive() ? this.audio.outputLatencyMs() : 0
  }

  bufferMs(): number | undefined {
    const offsetMs = this.clock.offsetMs
    const fastestDelayMs = this.jitterBuffer.fastestDelayMs()
    return offsetMs === undefined || fastestDelayMs === undefined ? undefined : offsetMs - fastestDelayMs
  }

  setPaused(paused: boolean): void {
    if (this.paused === paused) {
      return
    }
    this.paused = paused
    if (paused) {
      this.video.flush()
      this.dropHeld()
      this.audio.flush()
      void this.audio.suspend()
    } else {
      if (this.newestAudioCaptureMicros !== undefined) {
        this.clock.reset()
      }
      this.newestAudioCaptureMicros = undefined
      void this.audio.resume()
    }
  }

  reset(): void {
    this.video.flush()
    this.audio.flush()
    this.audioLevels.clear()
    this.dropHeld()
    this.resetClock()
  }

  close(): void {
    this.reset()
    this.audio.close()
  }

  audioBreaks(): number {
    return this.audio.breaks
  }

  audioConcealedMs(): number {
    return this.audio.concealedMs
  }

  videoDroppedFrames(): number {
    return this.video.dropped
  }

  videoLateFrames(): number {
    return this.video.late
  }

  shedMs(): number {
    return this.audio.shedMs + this.videoShedMs
  }

  syncOffsetMs(): number | undefined {
    return syncOffsetMs(this.video, this.audio)
  }

  positionMicros(): number | undefined {
    const nowMs = performance.now()
    return this.video.positionMicrosAt(nowMs) ?? this.audio.positionMicrosAt(nowMs)
  }

  private resetClock(): void {
    this.clock.reset()
    this.jitterBuffer.reset()
    this.newestAudioCaptureMicros = undefined
    this.newestVideoCaptureMicros = undefined
  }

  private scheduleAudio(audioData: AudioData, captureMicros: number): boolean {
    if (this.newestAudioCaptureMicros !== undefined && captureMicros <= this.newestAudioCaptureMicros) {
      audioData.close()
      return false
    }
    this.newestAudioCaptureMicros = captureMicros
    if (this.lateSamples === 'drop' && this.isLate(captureMicros, performance.now(), this.audio.outputLatencyMs())) {
      audioData.close()
      this.droppedLateAudio += 1
      return false
    }
    const excessMs = this.excessMs() ?? 0
    if (this.holdingOpeningAudioMargin && this.jitterBuffer.settled && excessMs <= CATCH_UP_EXCESS_MS) {
      this.holdingOpeningAudioMargin = false
    }
    const durationMs = audioData.duration / MICROS_PER_MILLI
    const catchUp = this.audioCatchUp()
    if (excessMs > durationMs && (catchUp === 'skip' || excessMs > MAX_CATCH_UP_MS)) {
      this.audio.skip(audioData)
      this.shiftClock(-durationMs, captureMicros)
      audioData.close()
      return true
    }
    this.audio.setCompressionRate(this.compressionRateFor(excessMs))
    this.audio.play(audioData, captureMicros, (nowMs) => this.playoutTime(captureMicros, nowMs, true))
    audioData.close()
    return true
  }

  /// Returns how far the capture time moved past the newest earlier frame.
  private advanceVideo(captureMicros: number): number {
    const previous = this.newestVideoCaptureMicros
    this.newestVideoCaptureMicros = Math.max(previous ?? captureMicros, captureMicros)
    return previous === undefined ? 0 : Math.max(0, captureMicros - previous) / MICROS_PER_MILLI
  }

  /// How much of `excessMs` a picture without sound sheds: all of it when
  /// skipping or past `MAX_CATCH_UP_MS`, and when speeding up what playing
  /// the frame's `advancedMs` at the catch-up rate saves.
  private videoCatchUpMs(excessMs: number, advancedMs: number): number {
    if (excessMs > MAX_CATCH_UP_MS || (this.catchUp === 'skip' && excessMs > CATCH_UP_EXCESS_MS)) {
      return excessMs
    }
    if (this.catchUp === 'speed-up' && excessMs > CATCH_UP_EXCESS_MS) {
      return Math.min(excessMs, advancedMs * (1 - 1 / CATCH_UP_COMPRESSION_RATE))
    }
    return 0
  }

  private isLate(captureMicros: number, nowMs: number, leadMs: number): boolean {
    const due = this.clock.dueAt(captureMicros)
    return due !== undefined && due < nowMs + leadMs
  }

  private audioCatchUp(): CatchUp {
    return this.holdingOpeningAudioMargin && this.catchUp === 'skip' ? 'speed-up' : this.catchUp
  }

  private compressionRateFor(excessMs: number): number {
    const catchUp = this.audioCatchUp()
    if (catchUp === 'speed-up' && excessMs > CATCH_UP_EXCESS_MS) {
      return CATCH_UP_COMPRESSION_RATE
    }
    if (catchUp !== 'off' && excessMs < -CATCH_UP_EXCESS_MS) {
      return 1 / CATCH_UP_COMPRESSION_RATE
    }
    return 1
  }

  private excessMs(): number | undefined {
    const bufferMs = this.bufferMs()
    if (this.catchUp === 'off' || bufferMs === undefined || !this.jitterBuffer.settled) {
      return undefined
    }
    return bufferMs - this.targetBufferMs()
  }

  private audioActive(): boolean {
    return this.audio.positionMicrosAt(performance.now()) !== undefined
  }

  private audioFloorMs(): number {
    const fastestAudioMs = this.jitterBuffer.fastestDelayMs('audio')
    const behindMs = fastestAudioMs === undefined ? 0 : fastestAudioMs - this.jitterBuffer.fastestDelayMs()!
    return behindMs + this.audio.scheduleAheadMs() + this.audioChunkMs
  }

  private updateVideoLead(): number {
    const leadMs = this.audioVideoSync === 'video-ahead' ? this.audio.scheduleAheadMs() : 0
    if (leadMs !== this.videoLeadMs) {
      this.video.shift(this.videoLeadMs - leadMs)
      this.videoLeadMs = leadMs
    }
    return leadMs
  }

  private playoutTime(captureMicros: number, nowMs: number, master: boolean, leadMs = 0): number {
    const due = (this.clock.dueAt(captureMicros) ?? nowMs) - leadMs
    if (due >= nowMs) {
      return due
    }
    if (master) {
      this.shiftClock(nowMs - due, captureMicros)
    }
    return nowMs
  }

  private shiftClock(deltaMs: number, fromCaptureMicros: number): void {
    this.clock.shift(deltaMs)
    if (this.audioVideoSync !== 'independent') {
      this.video.shift(deltaMs, fromCaptureMicros)
    }
  }

  private hold(sample: Held): void {
    this.warmup ??= { timer: setTimeout(() => this.endWarmup(), WARMUP_MS), held: [] }
    this.warmup.held.push(sample)
    if (this.audio.outputReady() && this.warmup.held.some((held) => held.kind === 'audio')) {
      this.endWarmup()
    }
  }

  private endWarmup(): void {
    if (!this.warmup) {
      return
    }
    const { held, timer } = this.warmup
    clearTimeout(timer)
    this.warmup = undefined
    if (held.length === 0) {
      return
    }
    this.holdingOpeningAudioMargin =
      held.every((sample) => sample.kind === 'audio') && this.audioVideoSync === 'synced' && this.catchUp !== 'off'
    const nowMs = performance.now()
    const newest = Math.max(...held.map((sample) => sample.captureMicros))
    const floorMs = held.some((sample) => sample.kind === 'audio') ? this.audioFloorMs() : 0
    const heldSpreadMs = openingSpreadMs(held)
    const spreadMs = this.holdingOpeningAudioMargin ? Math.max(heldSpreadMs, OPENING_AUDIO_SPREAD_MS) : heldSpreadMs
    const targetMs = this.jitterBuffer.targetMs(this.audio.scheduleAheadMs(), floorMs, spreadMs)
    this.clock.anchor(newest, nowMs + targetMs)
    const leadMs = { audio: this.audio.outputLatencyMs(), video: this.updateVideoLead() }
    for (const sample of held.sort((left, right) => left.captureMicros - right.captureMicros)) {
      const due = this.clock.dueAt(sample.captureMicros) ?? nowMs
      if (due < nowMs + leadMs[sample.kind]) {
        close(sample)
      } else if (sample.kind === 'video') {
        this.video.present(sample.frame, due - leadMs.video)
      } else {
        this.scheduleAudio(sample.audioData, sample.captureMicros)
      }
    }
  }

  private dropHeld(): void {
    if (!this.warmup) {
      return
    }
    clearTimeout(this.warmup.timer)
    for (const sample of this.warmup.held) {
      close(sample)
    }
    this.warmup = undefined
  }
}

function openingSpreadMs(held: Held[]): number {
  const audio = held.filter((sample) => sample.kind === 'audio')
  const arrivals = (audio.length > 1 ? audio : held).map((sample) => sample.arrivedAtMs).sort((a, b) => a - b)
  let longest = Math.max(0, ...audio.map((sample) => sample.audioData.duration / MICROS_PER_MILLI))
  for (let i = 1; i < arrivals.length; i += 1) {
    longest = Math.max(longest, arrivals[i] - arrivals[i - 1])
  }
  return longest
}

function close(sample: Held): void {
  if (sample.kind === 'video') {
    sample.frame.close()
  } else {
    sample.audioData.close()
  }
}

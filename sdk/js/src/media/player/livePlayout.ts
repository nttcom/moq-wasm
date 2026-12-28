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
/// miss, or is dropped so a fixed delay never grows. A late frame is still
/// shown, at most once a second, when the picture would otherwise stand still.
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
  { kind: 'video'; frame: VideoFrame } | { kind: 'audio'; audioData: AudioData; silent: boolean }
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
  private audioSilent = false
  /// Until audio that is not silent plays on the clock.
  private soundless = true
  private paused = false
  private catchUp: CatchUp = 'skip'
  private holdingOpeningAudioMargin = false
  private lateSamples: LateSamples = 'move-clock'
  private videoArrivalsPaceBuffer = true
  audioVideoSync: AudioVideoSync = 'synced'
  private videoLeadMs = 0
  private clockShedMs = 0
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
    const audioActive = this.audioActive()
    const paces = !audioActive || this.videoArrivalsPaceBuffer || this.lateSamples === 'drop'
    this.jitterBuffer.observe('video', captureMicros, arrivedAtMs, paces)
    const nowMs = performance.now()
    const leadMs = this.updateVideoLead()
    const master = !audioActive
    const advancedMs = this.advanceVideo(captureMicros)
    if (master) {
      this.shedClock(this.clockCatchUpMs((this.excessMs() ?? 0) - leadMs, advancedMs), captureMicros)
    }
    const drops = this.lateSamples === 'drop'
    // The position goes stale 1 s after the last frame shown (`POSITION_STALE_MS`).
    const standsStill = this.video.positionMicrosAt(nowMs) === undefined
    // A decoder that stays behind makes every frame late, so one is shown each time the picture stands still.
    if (drops && !standsStill && this.isLate(captureMicros, nowMs, leadMs)) {
      frame.close()
      this.droppedLateVideo += 1
      return
    }
    // The delay is fixed when late samples are dropped, so the late frame shown must not move the clock.
    this.video.present(frame, this.playoutTime(captureMicros, nowMs, master && !drops, leadMs))
  }

  presentCachedVideo(frame: VideoFrame): void {
    if (this.paused) {
      frame.close()
      return
    }
    this.video.present(frame, performance.now())
  }

  /// Late video moved the clock later while no audio played. That delay is shed,
  /// even with catch-up off, or the frames after the dropped ones wait it out.
  videoBacklogDropped(frames: number): void {
    this.video.dropped += frames
    if (this.audioVideoSync === 'independent' || this.lateSamples === 'drop' || this.audioActive()) {
      return
    }
    this.shedClock((this.bufferMs() ?? 0) - this.targetBufferMs(), Number.NEGATIVE_INFINITY)
  }

  /// `silent` audio is not played: it says that the source is silent from its
  /// capture time on, until the next audio that is not.
  playAudio(audioData: AudioData, captureMicros: number | undefined, silent = false): void {
    if (this.paused) {
      audioData.close()
      return
    }
    this.audio.prepare(audioData.sampleRate)
    if (!captureMicros) {
      if (silent) {
        audioData.close()
        return
      }
      this.audio.play(audioData, undefined, (nowMs) => nowMs)
      audioData.close()
      return
    }
    this.audioChunkMs = audioData.duration / MICROS_PER_MILLI
    const arrivedAtMs = performance.now()
    if (!this.clock.anchored) {
      this.hold({ kind: 'audio', audioData, captureMicros, silent, arrivedAtMs })
      return
    }
    if (silent) {
      this.fallSilent(audioData, captureMicros, arrivedAtMs)
      return
    }
    // The frame before the sound resumes is not observed: it would hold the
    // buffer a frame larger for the 10 s an arrival counts.
    const heldBack = this.audioSilent
    if (this.scheduleAudio(audioData, captureMicros) && !heldBack) {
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
    this.forgetAudio()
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

  /// Whether video arrivals shape the jitter buffer's target while audio
  /// plays; off for a datagram audio track, whose target follows audio arrival
  /// unless late samples are dropped, when video must still be paced.
  setVideoArrivalsPaceBuffer(pace: boolean): void {
    this.videoArrivalsPaceBuffer = pace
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
      this.forgetAudio()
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
    return this.audio.shedMs + this.clockShedMs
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
    this.forgetAudio()
    this.newestVideoCaptureMicros = undefined
  }

  private forgetAudio(): void {
    this.newestAudioCaptureMicros = undefined
    this.audioSilent = false
    this.soundless = true
  }

  private scheduleAudio(audioData: AudioData, captureMicros: number): boolean {
    if (this.newestAudioCaptureMicros !== undefined && captureMicros <= this.newestAudioCaptureMicros) {
      audioData.close()
      return false
    }
    this.newestAudioCaptureMicros = captureMicros
    const heldBack = this.audioSilent
    this.audioSilent = false
    this.soundless = false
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
    this.audio.play(
      audioData,
      captureMicros,
      (nowMs) => (heldBack ? (this.clock.dueAt(captureMicros) ?? nowMs) : this.playoutTime(captureMicros, nowMs, true)),
      heldBack
    )
    audioData.close()
    return true
  }

  /// A clock that opened on a picture alone, or before the output reported its
  /// latency, may leave the audio too little time. Moving it before any sound
  /// plays cuts none.
  private makeRoomForAudio(captureMicros: number, arrivedAtMs: number): void {
    const shortMs = arrivedAtMs + this.audio.scheduleAheadMs() - this.clock.dueAt(captureMicros)!
    if (shortMs > 0) {
      this.shiftClock(shortMs, captureMicros)
    }
  }

  /// A buffer above its target is shed while the source stays silent, where it
  /// cuts no sound, so that none is left to skip when the sound resumes.
  private fallSilent(audioData: AudioData, captureMicros: number, arrivedAtMs: number): void {
    const { sampleRate } = audioData
    audioData.close()
    const previous = this.newestAudioCaptureMicros
    if (previous !== undefined && captureMicros <= previous) {
      return
    }
    this.newestAudioCaptureMicros = captureMicros
    if (this.soundless) {
      this.makeRoomForAudio(captureMicros, arrivedAtMs)
    }
    // The publisher sends a silent frame once it has captured the one after it.
    this.jitterBuffer.observe('audio', captureMicros, arrivedAtMs - this.audioChunkMs)
    if (previous !== undefined) {
      const silentMs = (captureMicros - previous) / MICROS_PER_MILLI
      this.shedClock(Math.min(silentMs, this.clockCatchUpMs(this.excessMs() ?? 0, silentMs)), captureMicros)
    }
    this.audioSilent = true
    this.audio.silence(sampleRate, captureMicros, (nowMs) => this.clock.dueAt(captureMicros) ?? nowMs)
  }

  /// Returns how far the capture time moved past the newest earlier frame.
  private advanceVideo(captureMicros: number): number {
    const previous = this.newestVideoCaptureMicros
    this.newestVideoCaptureMicros = Math.max(previous ?? captureMicros, captureMicros)
    return previous === undefined ? 0 : Math.max(0, captureMicros - previous) / MICROS_PER_MILLI
  }

  /// How much of `excessMs` the clock sheds while no sound plays: all of it
  /// when skipping or past `MAX_CATCH_UP_MS`, and when speeding up what playing
  /// `advancedMs` of media at the catch-up rate saves.
  private clockCatchUpMs(excessMs: number, advancedMs: number): number {
    if (excessMs > MAX_CATCH_UP_MS || (this.catchUp === 'skip' && excessMs > CATCH_UP_EXCESS_MS)) {
      return excessMs
    }
    if (this.catchUp === 'speed-up' && excessMs > CATCH_UP_EXCESS_MS) {
      return Math.min(excessMs, advancedMs * (1 - 1 / CATCH_UP_COMPRESSION_RATE))
    }
    return 0
  }

  private shedClock(shedMs: number, fromCaptureMicros: number): void {
    if (shedMs > 0) {
      this.shiftClock(-shedMs, fromCaptureMicros)
      this.clockShedMs += shedMs
    }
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
    const newest = held.reduce((newest, sample) => (liveEdgeMicros(sample) > liveEdgeMicros(newest) ? sample : newest))
    // The next silent frame is up to 400 ms away, so the newest may be as old by now.
    const liveAtMs = newest.kind === 'audio' && newest.silent ? newest.arrivedAtMs : nowMs
    const floorMs = held.some((sample) => sample.kind === 'audio') ? this.audioFloorMs() : 0
    const heldSpreadMs = openingSpreadMs(held)
    const spreadMs = this.holdingOpeningAudioMargin ? Math.max(heldSpreadMs, OPENING_AUDIO_SPREAD_MS) : heldSpreadMs
    const targetMs = this.jitterBuffer.targetMs(this.audio.scheduleAheadMs(), floorMs, spreadMs)
    this.clock.anchor(liveEdgeMicros(newest), liveAtMs + targetMs)
    const leadMs = { audio: this.audio.outputLatencyMs(), video: this.updateVideoLead() }
    for (const sample of held.sort((left, right) => left.captureMicros - right.captureMicros)) {
      if (sample.kind === 'audio' && sample.silent) {
        this.fallSilent(sample.audioData, sample.captureMicros, sample.arrivedAtMs)
        continue
      }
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
  // The wait between two silent frames is the publisher's, not the network's.
  const flowing = held.filter((sample) => sample.kind === 'video' || !sample.silent)
  const sound = flowing.filter((sample) => sample.kind === 'audio')
  const arrivals = (sound.length > 1 ? sound : flowing).map((sample) => sample.arrivedAtMs).sort((a, b) => a - b)
  let longest = Math.max(0, ...audio.map((sample) => sample.audioData.duration / MICROS_PER_MILLI))
  for (let i = 1; i < arrivals.length; i += 1) {
    longest = Math.max(longest, arrivals[i] - arrivals[i - 1])
  }
  return longest
}

function liveEdgeMicros(sample: Held): number {
  return sample.captureMicros + (sample.kind === 'audio' && sample.silent ? sample.audioData.duration : 0)
}

function close(sample: Held): void {
  if (sample.kind === 'video') {
    sample.frame.close()
  } else {
    sample.audioData.close()
  }
}

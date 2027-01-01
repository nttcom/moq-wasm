import { alawToAudioData, isPcmAlawCodec } from '../internal/alaw'
import type { AudioLevel } from '../internal/loc'
import { isOpusSilence } from '../internal/opusSilence'
import { AudioPlayout } from './audioPlayout'
import { PlayingAudioLevel } from './playingAudioLevel'
import { syncOffsetMs } from './playoutClock'
import type { ClockFollower, ReviewClock } from './reviewClock'
import { VideoPlayout } from './videoPlayout'
import type { ReviewFrame } from './rewind'

const WAIT_POLL_MS = 200

export class ReviewPlayout implements ClockFollower {
  private readonly audio = new AudioPlayout(
    (driftMs) => this.clock.drift(this, driftMs),
    (sampleRate) => this.clock.audioContext(sampleRate)
  )
  private readonly audioLevels = new PlayingAudioLevel()
  private readonly video: VideoPlayout
  private audioDecoder: AudioDecoder | undefined
  /// The decoder stamps its outputs from the sample count it has produced, so
  /// each output is labelled with the capture timestamp of the chunk it was
  /// decoded from.
  private readonly pendingAudio: { captureMicros: number; silent: boolean }[] = []
  private shownFromMicros = 0
  private heldAudio: { chunks: ReviewFrame[]; config: AudioDecoderConfig }[] = []

  constructor(
    show: (frame: VideoFrame) => void,
    private readonly onError: (message: string) => void,
    private clock: ReviewClock,
    /// Called when the clock, held for a player still loading, starts.
    private readonly onStart: () => void = () => {}
  ) {
    this.video = new VideoPlayout((frame) => {
      show(frame)
      this.releaseClock()
    })
  }

  start(clock: ReviewClock, shownFromMicros: number): void {
    this.stop()
    this.clock = clock
    clock.follow(this)
    this.shownFromMicros = shownFromMicros
    if (clock.paused || clock.hold(this)) {
      this.video.setPaused(true)
      this.video.showNextWhilePaused()
      this.audio.setPaused(true)
    }
  }

  stop(): void {
    this.video.flush()
    this.video.setPaused(false)
    this.audio.flush()
    this.audioLevels.clear()
    this.audio.setPaused(false)
    this.audioDecoder?.close()
    this.audioDecoder = undefined
    this.pendingAudio.length = 0
    this.heldAudio = []
    this.clock.unfollow(this)
  }

  releaseClock(): void {
    this.clock.release(this)
  }

  followStart(shiftedMs: number): void {
    this.video.shift(shiftedMs)
    if (!this.clock.paused) {
      this.video.setPaused(false)
      this.audio.setPaused(false)
    }
    for (const { chunks, config } of this.heldAudio.splice(0)) {
      this.decodeAudio(chunks, config)
    }
    this.onStart()
  }

  followPause(paused: boolean, pausedForMs: number): void {
    if (!paused) {
      this.video.shift(pausedForMs)
    }
    this.video.setPaused(paused)
    this.audio.setPaused(paused)
  }

  presentVideo(frame: VideoFrame): void {
    if (frame.timestamp < this.shownFromMicros) {
      frame.close()
      return
    }
    this.video.present(frame, this.clock.dueAt(frame.timestamp))
  }

  get queuedVideo(): number {
    return this.video.queued
  }

  /// Every chunk is decoded, because an AAC frame needs the one before it,
  /// and the output that ends before the position is dropped.
  decodeAudio(chunks: ReviewFrame[], config: AudioDecoderConfig): void {
    if (chunks.length === 0) {
      return
    }
    if (this.clock.held) {
      this.heldAudio.push({ chunks, config })
      return
    }
    for (const chunk of chunks) {
      if (chunk.captureMicros !== undefined) {
        this.audioLevels.record(chunk.captureMicros, chunk.audioLevel)
      }
    }
    this.audio.prepare(config.sampleRate)
    if (isPcmAlawCodec(config.codec)) {
      for (const chunk of chunks) {
        const audioData = alawToAudioData(
          chunk.data,
          config.sampleRate,
          config.numberOfChannels,
          chunk.captureMicros ?? 0
        )
        if (audioData) {
          this.playDecoded(audioData, chunk.captureMicros)
        }
      }
      return
    }
    if (this.audioDecoder?.state === 'closed') {
      this.audioDecoder = undefined
    }
    this.audioDecoder ??= this.createAudioDecoder(config)
    for (const chunk of chunks) {
      if (chunk.captureMicros === undefined) {
        continue
      }
      this.audioDecoder.decode(new EncodedAudioChunk({ type: 'key', timestamp: chunk.captureMicros, data: chunk.data }))
      this.pendingAudio.push({
        captureMicros: chunk.captureMicros,
        silent: isOpusSilence(config.codec, chunk.data.byteLength)
      })
    }
  }

  setVolume(volume: number): void {
    this.audio.setVolume(volume)
  }

  /// The LOC Audio Level (draft-ietf-moq-loc-04 §2.3.3.2) of the audio playing now.
  playingAudioLevel(): AudioLevel | undefined {
    if (this.clock.paused || this.clock.held) {
      return undefined
    }
    return this.audioLevels.levelAt(this.audio.positionMicrosAt(performance.now()))
  }

  async waitUntilDue(
    captureMicros: number,
    isCurrent: () => boolean,
    onWait?: (positionMicros: number) => void
  ): Promise<void> {
    while (isCurrent()) {
      const positionMicros = this.clock.positionMicros()
      if (onWait && positionMicros !== undefined) {
        onWait(positionMicros)
      }
      const remainingMs = this.clock.dueAt(captureMicros) - performance.now()
      if (remainingMs <= 0 && !this.clock.paused) {
        return
      }
      await new Promise((resolve) => setTimeout(resolve, Math.min(Math.max(remainingMs, 20), WAIT_POLL_MS)))
    }
  }

  syncOffsetMs(): number | undefined {
    return syncOffsetMs(this.video, this.audio)
  }

  private playDecoded(audioData: AudioData, captureMicros: number | undefined, silent = false): void {
    if (
      captureMicros === undefined ||
      captureMicros + (audioData.duration ?? 0) <= this.shownFromMicros ||
      (!this.clock.movedBy(this) && this.clock.dueAt(captureMicros) < this.clock.nowMs + this.audio.scheduleAheadMs())
    ) {
      audioData.close()
      return
    }
    if (silent) {
      this.audio.silence(audioData.sampleRate, captureMicros, () => this.clock.dueAt(captureMicros))
    } else {
      this.audio.play(audioData, captureMicros, () => this.clock.dueAt(captureMicros))
    }
    audioData.close()
  }

  private createAudioDecoder(config: AudioDecoderConfig): AudioDecoder {
    const decoder = new AudioDecoder({
      output: (audioData) => {
        const pending = this.pendingAudio.shift()
        this.playDecoded(audioData, pending?.captureMicros, pending?.silent)
      },
      error: (error) => this.onError(`review audio decoder: ${error.message}`)
    })
    decoder.configure(config)
    return decoder
  }
}

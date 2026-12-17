import type { AudioLevel } from 'moq-wasm/media'
import {
  FLOOR_DB,
  SPEAKING_DB,
  type LevelSample,
  dbfs,
  formatDb,
  levelSampleAt,
  locLevelToDbfs,
  meterPercent,
  nextRms,
  nextSpectrumBar,
  spectrumLevel
} from './acousticLevels'
import { t } from '../../utils/i18n'

const LOC_LEVEL_FRESH_MS = 500
const PEAK_HOLD_MS = 700
const PEAK_FALL_DB_PER_SECOND = 24
const SPECTRUM_BARS = 48
const SPECTRUM_MIN_HZ = 50
const SPECTRUM_MAX_HZ = 8_000
const BOT_LEVEL_HISTORY_SECONDS = 90
const BOT_LEVEL_MATCH_SECONDS = 0.25
const BOT_PLAYBACK_EXTRAPOLATE_SECONDS = 1.5

export type AcousticElements = {
  micMeter: HTMLElement
  micFill: HTMLElement
  micPeak: HTMLElement
  micRms: HTMLElement
  micPeakValue: HTMLElement
  micSpeaking: HTMLElement
  micCanvas: HTMLCanvasElement
  botMeter: HTMLElement
  botFill: HTMLElement
  botPeak: HTMLElement
  botRms: HTMLElement
  botPeakValue: HTMLElement
  botSpeaking: HTMLElement
}

type Channel = {
  rms: number
  peakHold: number
  peakHoldUntil: number
  speaking: boolean
  silent: boolean
}

type Target = { rms: number; peak: number; speaking: boolean; silent: boolean }

const SILENT: Target = { rms: FLOOR_DB, peak: FLOOR_DB, speaking: false, silent: true }

function idleChannel(): Channel {
  return { rms: FLOOR_DB, peakHold: FLOOR_DB, peakHoldUntil: 0, speaking: false, silent: true }
}

type LocLevel = { db: number; voiceActivity: boolean; silent: boolean; at: number }

type BotPlayback = { seconds: number; observed: number; atMs: number; paused: boolean }

/// Measures the microphone input and shows the bot's playback level on the page in one animation
/// loop. The bot level comes from the LOC Audio Level of the bot's audio objects
/// (draft-ietf-moq-loc-04 §2.3.3.2), which the publisher measures; the page does not tap the
/// audio output.
export class AcousticMonitor {
  private context: AudioContext | undefined
  private micSource: MediaStreamAudioSourceNode | undefined
  private micAnalyser: AnalyserNode | undefined
  private micSink: GainNode | undefined
  private micTimeData: Float32Array<ArrayBuffer> | undefined
  private frequencyData: Float32Array<ArrayBuffer> | undefined
  private micMuted = false
  private accent = '#2dd4bf'
  private botLoc: LocLevel | undefined
  private botSamples: LevelSample[] = []
  private botPlayback: BotPlayback | undefined
  private mic = idleChannel()
  private bot = idleChannel()
  private micTarget = SILENT
  private botTarget = SILENT
  private readonly bars = new Float32Array(SPECTRUM_BARS)
  private frame = 0
  private lastFrameAt = 0

  constructor(private readonly elements: AcousticElements) {}

  start(context: AudioContext): void {
    cancelAnimationFrame(this.frame)
    this.frame = 0
    this.disconnectMicrophone()
    this.context = context
    this.accent = cssColor('--accent', this.accent)
    this.lastFrameAt = performance.now()
    this.frame = requestAnimationFrame(this.tick)
  }

  setMicrophone(stream: MediaStream): void {
    const context = this.context
    if (!context) {
      return
    }
    this.disconnectMicrophone()
    try {
      const source = context.createMediaStreamSource(stream)
      const analyser = context.createAnalyser()
      analyser.fftSize = 2048
      // An analyser whose output is unconnected may not be pulled in every browser. A zero-gain
      // sink to the destination keeps the graph rendering without feeding the microphone back.
      const sink = context.createGain()
      sink.gain.value = 0
      source.connect(analyser)
      analyser.connect(sink)
      sink.connect(context.destination)
      this.micSource = source
      this.micAnalyser = analyser
      this.micSink = sink
      this.micTimeData = new Float32Array(analyser.fftSize)
      this.frequencyData = new Float32Array(analyser.frequencyBinCount)
    } catch (error) {
      console.warn('[moq-ai-voice-agent] microphone meter unavailable', error)
    }
  }

  setMicrophoneMuted(muted: boolean): void {
    if (this.micMuted === muted) {
      return
    }
    this.micMuted = muted
    if (muted) {
      this.mic = idleChannel()
      this.micTarget = SILENT
      this.bars.fill(0)
      this.clearCanvas()
    }
  }

  observeBotLevel(level: AudioLevel): void {
    const now = performance.now()
    const atSeconds = (performance.timeOrigin + now) / 1000
    const db = locLevelToDbfs(level.level)
    const silent = level.level >= 127
    this.botLoc = { db, voiceActivity: level.voiceActivity, silent, at: now }
    this.botSamples.push({ atSeconds, db, voiceActivity: level.voiceActivity, silent })
    const oldest = atSeconds - BOT_LEVEL_HISTORY_SECONDS
    let drop = 0
    while (drop < this.botSamples.length && (this.botSamples[drop]?.atSeconds ?? Infinity) < oldest) {
      drop += 1
    }
    if (drop > 0) {
      this.botSamples.splice(0, drop)
    }
  }

  /// The capture position of the review playback whose sound is audible, or `undefined` while
  /// live. The player reports its audio position in one-second steps, so the estimate advances
  /// between reports and freezes while paused.
  setBotPlayback(playback: { seconds: number; paused: boolean } | undefined): void {
    if (!playback) {
      this.botPlayback = undefined
      return
    }
    const now = performance.now()
    const prior = this.botPlayback
    if (!prior) {
      this.botPlayback = { seconds: playback.seconds, observed: playback.seconds, atMs: now, paused: playback.paused }
      return
    }
    let seconds = prior.seconds + (prior.paused ? 0 : Math.max(0, now - prior.atMs) / 1000)
    if (playback.paused) {
      this.botPlayback = { seconds, observed: playback.seconds, atMs: now, paused: true }
      return
    }
    if (playback.seconds > seconds) {
      seconds = playback.seconds
    }
    const observed = Math.max(prior.observed, playback.seconds)
    this.botPlayback = {
      seconds: Math.min(seconds, observed + BOT_PLAYBACK_EXTRAPOLATE_SECONDS),
      observed,
      atMs: now,
      paused: false
    }
  }

  resetBotLevel(): void {
    this.botLoc = undefined
    this.botSamples = []
    this.botPlayback = undefined
    this.bot = idleChannel()
    this.botTarget = SILENT
  }

  stop(): void {
    cancelAnimationFrame(this.frame)
    this.frame = 0
    this.disconnectMicrophone()
    this.context = undefined
    this.micMuted = false
    this.botLoc = undefined
    this.botSamples = []
    this.botPlayback = undefined
    this.mic = idleChannel()
    this.bot = idleChannel()
    this.micTarget = SILENT
    this.botTarget = SILENT
    this.bars.fill(0)
    this.clearCanvas()
    this.renderIdle(
      this.elements.micMeter,
      this.elements.micFill,
      this.elements.micPeak,
      this.elements.micRms,
      this.elements.micPeakValue
    )
    this.setSpeaking(this.elements.micSpeaking, false)
    this.renderIdle(
      this.elements.botMeter,
      this.elements.botFill,
      this.elements.botPeak,
      this.elements.botRms,
      this.elements.botPeakValue
    )
    this.setSpeaking(this.elements.botSpeaking, false)
  }

  private disconnectMicrophone(): void {
    this.micSource?.disconnect()
    this.micAnalyser?.disconnect()
    this.micSink?.disconnect()
    this.micSource = undefined
    this.micAnalyser = undefined
    this.micSink = undefined
  }

  private readonly tick = (now: number): void => {
    const dt = Math.min(0.1, Math.max(0, (now - this.lastFrameAt) / 1000))
    this.lastFrameAt = now

    this.readMicrophone()
    this.mic = this.smooth(this.mic, this.micTarget, now, dt)
    this.renderChannel(
      this.elements.micMeter,
      this.elements.micFill,
      this.elements.micPeak,
      this.elements.micRms,
      this.elements.micPeakValue,
      this.mic,
      this.mic.speaking
    )
    this.setSpeaking(this.elements.micSpeaking, this.mic.speaking)
    this.drawSpectrum(dt)

    this.readBot(now)
    this.bot = this.smooth(this.bot, this.botTarget, now, dt)
    this.renderChannel(
      this.elements.botMeter,
      this.elements.botFill,
      this.elements.botPeak,
      this.elements.botRms,
      this.elements.botPeakValue,
      this.bot,
      this.bot.speaking
    )
    this.setSpeaking(this.elements.botSpeaking, this.bot.speaking)

    this.frame = requestAnimationFrame(this.tick)
  }

  private readMicrophone(): void {
    const analyser = this.micAnalyser
    const data = this.micTimeData
    if (this.micMuted || !analyser || !data) {
      this.micTarget = SILENT
      return
    }
    analyser.getFloatTimeDomainData(data)
    const { rms, peak, silent } = measure(data)
    this.micTarget = { rms, peak, speaking: rms > SPEAKING_DB, silent }
  }

  private readBot(now: number): void {
    const playback = this.botPlayback
    if (playback) {
      const seconds = playback.paused
        ? playback.seconds
        : playback.seconds + Math.min(BOT_PLAYBACK_EXTRAPOLATE_SECONDS, Math.max(0, now - playback.atMs) / 1000)
      const sample = levelSampleAt(this.botSamples, seconds, BOT_LEVEL_MATCH_SECONDS)
      this.botTarget = sample
        ? {
            rms: sample.db,
            peak: sample.db,
            speaking: sample.voiceActivity || sample.db > SPEAKING_DB,
            silent: sample.silent
          }
        : SILENT
      return
    }
    const loc = this.botLoc
    if (loc && now - loc.at <= LOC_LEVEL_FRESH_MS) {
      this.botTarget = {
        rms: loc.db,
        peak: loc.db,
        speaking: loc.voiceActivity || loc.db > SPEAKING_DB,
        silent: loc.silent
      }
      return
    }
    this.botTarget = SILENT
  }

  private smooth(channel: Channel, target: Target, now: number, dt: number): Channel {
    const rms = nextRms(channel.rms, target.rms, dt)
    let peakHold = channel.peakHold
    let peakHoldUntil = channel.peakHoldUntil
    if (target.peak >= peakHold) {
      peakHold = target.peak
      peakHoldUntil = now + PEAK_HOLD_MS
    } else if (now > peakHoldUntil) {
      peakHold = Math.max(target.peak, peakHold - PEAK_FALL_DB_PER_SECOND * dt)
    }
    return { rms, peakHold, peakHoldUntil, speaking: target.speaking || peakHold > SPEAKING_DB, silent: target.silent }
  }

  private renderChannel(
    meter: HTMLElement,
    fill: HTMLElement,
    peakMarker: HTMLElement,
    rmsOutput: HTMLElement,
    peakOutput: HTMLElement,
    channel: Channel,
    active: boolean
  ): void {
    fill.style.width = `${meterPercent(channel.rms).toFixed(1)}%`
    peakMarker.style.left = `${Math.min(99.5, meterPercent(channel.peakHold)).toFixed(1)}%`
    const valueNow = channel.rms.toFixed(1)
    if (meter.getAttribute('aria-valuenow') !== valueNow) {
      meter.setAttribute('aria-valuenow', valueNow)
    }
    const activeText = String(active)
    if (meter.dataset.active !== activeText) {
      meter.dataset.active = activeText
    }
    const rmsText = formatDb(channel.rms, channel.silent && channel.rms <= FLOOR_DB)
    if (rmsOutput.textContent !== rmsText) {
      rmsOutput.textContent = rmsText
    }
    const peakText = formatDb(channel.peakHold, channel.silent && channel.peakHold <= FLOOR_DB)
    if (peakOutput.textContent !== peakText) {
      peakOutput.textContent = peakText
    }
  }

  private renderIdle(
    meter: HTMLElement,
    fill: HTMLElement,
    peakMarker: HTMLElement,
    rmsOutput: HTMLElement,
    peakOutput: HTMLElement
  ): void {
    fill.style.width = '0%'
    peakMarker.style.left = '0%'
    meter.setAttribute('aria-valuenow', String(FLOOR_DB))
    delete meter.dataset.active
    rmsOutput.textContent = '—'
    peakOutput.textContent = '—'
  }

  private setSpeaking(element: HTMLElement, speaking: boolean): void {
    const state = speaking ? 'ok' : 'idle'
    const text = speaking ? t('発話中', 'Speaking') : t('待機中', 'Idle')
    if (element.dataset.state === state && element.textContent === text) {
      return
    }
    element.dataset.state = state
    element.textContent = text
  }

  private drawSpectrum(dt: number): void {
    const analyser = this.micAnalyser
    const canvas = this.elements.micCanvas
    if (this.micMuted || !analyser || !this.frequencyData) {
      this.bars.fill(0)
      this.clearCanvas()
      return
    }
    const context = canvas.getContext('2d')
    if (!context) {
      return
    }
    analyser.getFloatFrequencyData(this.frequencyData)
    const { width, height } = canvas
    context.clearRect(0, 0, width, height)
    const gap = 2
    const barWidth = (width - gap * (SPECTRUM_BARS - 1)) / SPECTRUM_BARS
    const sampleRate = analyser.context.sampleRate
    const maxHz = Math.min(SPECTRUM_MAX_HZ, sampleRate / 2)
    const binCount = this.frequencyData.length
    context.fillStyle = this.accent
    for (let index = 0; index < SPECTRUM_BARS; index += 1) {
      const fromHz = SPECTRUM_MIN_HZ * (maxHz / SPECTRUM_MIN_HZ) ** (index / SPECTRUM_BARS)
      const toHz = SPECTRUM_MIN_HZ * (maxHz / SPECTRUM_MIN_HZ) ** ((index + 1) / SPECTRUM_BARS)
      const fromBin = Math.max(0, Math.floor((fromHz * analyser.fftSize) / sampleRate))
      const toBin = Math.max(fromBin + 1, Math.min(binCount, Math.ceil((toHz * analyser.fftSize) / sampleRate)))
      let peak = -Infinity
      for (let bin = fromBin; bin < toBin; bin += 1) {
        const value = this.frequencyData[bin]
        if (value !== undefined && value > peak) {
          peak = value
        }
      }
      const level = spectrumLevel(peak)
      const held = nextSpectrumBar(this.bars[index] ?? 0, level, dt)
      this.bars[index] = held
      const barHeight = Math.max(2, Math.round(held * (height - 2)))
      context.globalAlpha = 0.4 + held * 0.6
      context.fillRect(index * (barWidth + gap), height - barHeight, barWidth, barHeight)
    }
    context.globalAlpha = 1
  }

  private clearCanvas(): void {
    const context = this.elements.micCanvas.getContext('2d')
    if (context) {
      context.clearRect(0, 0, this.elements.micCanvas.width, this.elements.micCanvas.height)
    }
  }
}

function measure(data: Float32Array<ArrayBuffer>): { rms: number; peak: number; silent: boolean } {
  let sumOfSquares = 0
  let peak = 0
  for (const sample of data) {
    sumOfSquares += sample * sample
    const magnitude = Math.abs(sample)
    if (magnitude > peak) {
      peak = magnitude
    }
  }
  return { rms: dbfs(Math.sqrt(sumOfSquares / data.length)), peak: dbfs(peak), silent: peak === 0 }
}

function cssColor(name: string, fallback: string): string {
  return getComputedStyle(document.documentElement).getPropertyValue(name).trim() || fallback
}

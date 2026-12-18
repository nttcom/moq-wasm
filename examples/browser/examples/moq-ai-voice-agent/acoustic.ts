import type { AudioLevel } from 'moq-wasm/media'
import {
  FLOOR_DB,
  SPEAKING_DB,
  dbfs,
  formatDb,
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
  private botReviewing = false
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
    if (this.botReviewing) {
      return
    }
    this.botLoc = {
      db: locLevelToDbfs(level.level),
      voiceActivity: level.voiceActivity,
      silent: level.level >= 127,
      at: performance.now()
    }
  }

  /// Shows the bot meter as idle while the page reviews past audio, which carries no live level.
  setBotReviewing(reviewing: boolean): void {
    if (this.botReviewing === reviewing) {
      return
    }
    this.botReviewing = reviewing
    if (!reviewing) {
      return
    }
    this.resetBotLevel()
    this.renderIdle(
      this.elements.botMeter,
      this.elements.botFill,
      this.elements.botPeak,
      this.elements.botRms,
      this.elements.botPeakValue
    )
    this.setStatus(this.elements.botSpeaking, 'idle', t('巻き戻し中は計測なし', 'Not measured while reviewing'))
  }

  resetBotLevel(): void {
    this.botLoc = undefined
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
    this.botReviewing = false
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

    if (!this.botReviewing) {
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
    }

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
    this.setStatus(element, speaking ? 'ok' : 'idle', speaking ? t('発話中', 'Speaking') : t('待機中', 'Idle'))
  }

  private setStatus(element: HTMLElement, state: string, text: string): void {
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

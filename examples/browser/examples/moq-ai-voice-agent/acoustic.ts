import type { AudioLevel, SourceView } from 'moq-wasm/media'
import { canvasContext } from '../../utils/canvas'
import { FLOOR_DB, SPEAKING_DB, dbfs, formatDb, locLevelToDbfs, meterPercent, nextRms } from './acousticLevels'
import {
  AudioLevelHistory,
  BotAudioLevels,
  type WaveformColors,
  drawWaveform,
  waveformColumnCount,
  waveformColumns
} from './botWaveform'
import { type ReplayWindow, projectCaptureSeconds, replayWindow } from './rewindWindow'
import { t } from '../../utils/i18n'

const PEAK_HOLD_MS = 700
const PEAK_FALL_DB_PER_SECOND = 24

export type AcousticElements = {
  micMeter: HTMLElement
  micFill: HTMLElement
  micPeak: HTMLElement
  micRms: HTMLElement
  micPeakValue: HTMLElement
  micSpeaking: HTMLElement
  botMeter: HTMLElement
  botFill: HTMLElement
  botPeak: HTMLElement
  botRms: HTMLElement
  botPeakValue: HTMLElement
  botSpeaking: HTMLElement
  micWaveform: HTMLCanvasElement
  botWaveform: HTMLCanvasElement
}

export type WaveformState = {
  window: ReplayWindow | undefined
  projectionWindow: ReplayWindow | undefined
  positionSeconds: number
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

/// Measures the microphone input and shows the bot's playback level on the page in one animation
/// loop. The bot level follows the audio object at the player's current position, live or in
/// review, through `SourceView.playingAudioLevel()` (the publisher's LOC Audio Level,
/// draft-ietf-moq-loc-04 §2.3.3.2); the page does not tap the audio output. The transport well
/// draws approximate live microphone and bot levels over the replayable window.
export class AcousticMonitor {
  private context: AudioContext | undefined
  private micSource: MediaStreamAudioSourceNode | undefined
  private micAnalyser: AnalyserNode | undefined
  private micSink: GainNode | undefined
  private micTimeData: Float32Array<ArrayBuffer> | undefined
  private micMuted = false
  private botView: SourceView | undefined
  private mic = idleChannel()
  private bot = idleChannel()
  private micTarget = SILENT
  private botTarget = SILENT
  private readonly levels = new BotAudioLevels()
  private readonly micLevels = new AudioLevelHistory()
  private waveform: WaveformState | undefined
  private waveformDirty = true
  private waveformTheme = ''
  private waveformDpr = 0
  private waveformSize = { width: 0, height: 0 }
  private frame = 0
  private lastFrameAt = 0

  constructor(private readonly elements: AcousticElements) {}

  start(context: AudioContext): void {
    cancelAnimationFrame(this.frame)
    this.frame = 0
    this.disconnectMicrophone()
    this.context = context
    this.waveformDirty = true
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
    }
  }

  setBotView(view: SourceView | undefined): void {
    if (this.botView !== view) {
      this.levels.clear()
      this.micLevels.clear()
      this.waveformDirty = true
    }
    this.botView = view
  }

  setWaveform(state: WaveformState | undefined): void {
    this.waveform = state
    if (state) {
      this.levels.retain(state.window)
      this.micLevels.retain(state.window)
    } else {
      this.levels.clear()
      this.micLevels.clear()
    }
    this.waveformDirty = true
  }

  observeAudioLevel(level: AudioLevel, edgeSeconds: number, window: ReplayWindow | undefined): void {
    if (this.levels.observe(level, edgeSeconds, window)) {
      this.waveformDirty = true
    }
  }

  stop(): void {
    cancelAnimationFrame(this.frame)
    this.frame = 0
    this.disconnectMicrophone()
    this.context = undefined
    this.micMuted = false
    this.botView = undefined
    this.mic = idleChannel()
    this.bot = idleChannel()
    this.micTarget = SILENT
    this.botTarget = SILENT
    this.levels.clear()
    this.micLevels.clear()
    this.waveform = undefined
    this.waveformDirty = true
    this.clearCanvases()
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
    this.drawWaveform()

    this.readBot()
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
    const context = this.context
    const source = this.micSource
    if (this.micMuted || !context || context.state !== 'running' || !source || !analyser || !data) {
      this.micTarget = SILENT
      return
    }
    analyser.getFloatTimeDomainData(data)
    const { rms, peak, silent } = measure(data)
    this.micTarget = { rms, peak, speaking: rms > SPEAKING_DB, silent }
    const view = this.botView
    if (!view) {
      return
    }
    const seek = view.player.state.seek
    const edgeSeconds = seek.liveEdgeSeconds
    if (!Number.isFinite(edgeSeconds) || edgeSeconds <= 0) {
      return
    }
    if (this.micLevels.observePercent(meterPercent(rms), edgeSeconds, replayWindow(seek))) {
      this.waveformDirty = true
    }
  }

  private readBot(): void {
    const level = this.botView?.playingAudioLevel()
    if (!level) {
      this.botTarget = SILENT
      return
    }
    const db = locLevelToDbfs(level.level)
    this.botTarget = {
      rms: db,
      peak: db,
      speaking: level.voiceActivity || db > SPEAKING_DB,
      silent: level.level >= 127
    }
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

  private drawWaveform(): void {
    const micCanvas = this.elements.micWaveform
    const botCanvas = this.elements.botWaveform
    const mode = document.documentElement.dataset?.accessMode ?? ''
    if (mode !== this.waveformTheme) {
      this.waveformTheme = mode
      this.waveformDirty = true
    }
    const dpr = window.devicePixelRatio || 1
    if (dpr !== this.waveformDpr) {
      this.waveformDpr = dpr
      this.waveformDirty = true
    }
    const width = botCanvas.clientWidth
    const height = botCanvas.clientHeight
    if (width !== this.waveformSize.width || height !== this.waveformSize.height) {
      this.waveformSize = { width, height }
      this.waveformDirty = true
    }
    if (!this.waveformDirty) {
      return
    }
    if (width <= 0 || height <= 0) {
      this.waveformDirty = false
      return
    }
    if (!micCanvas.getContext('2d') || !botCanvas.getContext('2d')) {
      return
    }
    this.waveformDirty = false
    const state = this.waveform
    const colors = waveformColors()
    const mic = canvasContext(micCanvas)
    const bot = canvasContext(botCanvas)
    let micColumns: (number | undefined)[] = []
    let botColumns: (number | undefined)[] = []
    let cursor: number | undefined
    const projectionWindow = state?.projectionWindow
    if (state && projectionWindow && projectionWindow.endSeconds > 0) {
      const count = waveformColumnCount(mic.width)
      micColumns = waveformColumns(this.micLevels.entries(), projectionWindow, count)
      botColumns = waveformColumns(this.levels.entries(), projectionWindow, count)
      cursor = projectCaptureSeconds(state.positionSeconds, projectionWindow)
    }
    drawWaveform(mic.ctx, mic.width, mic.height, micColumns, cursor, colors, 'mic')
    drawWaveform(bot.ctx, bot.width, bot.height, botColumns, cursor, colors, 'bot')
  }

  private clearCanvases(): void {
    for (const canvas of [this.elements.micWaveform, this.elements.botWaveform]) {
      const context = canvas.getContext('2d')
      if (context) {
        context.clearRect(0, 0, canvas.width, canvas.height)
      }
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

function waveformColors(): WaveformColors {
  const style = getComputedStyle(document.documentElement)
  return {
    accent: style.getPropertyValue('--accent').trim() || '#2dd4bf',
    subtle: style.getPropertyValue('--text-subtle').trim() || '#7b8695',
    muted: style.getPropertyValue('--text-muted').trim() || '#9aa5b1',
    rail: style.getPropertyValue('--border-strong').trim() || '#3a4451'
  }
}

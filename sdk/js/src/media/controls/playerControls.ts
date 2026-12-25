import { forwardSdkLog } from '../../core/log'
import type { BufferPolicy } from '../player/jitterBuffer'
import type { LivePlayer, LivePlayerState, LivePlayerStats, Packaging } from '../player/livePlayer'
import { type CatchUp, DEFAULT_BUFFER_POLICY } from '../player/livePlayout'
import { formatElapsed } from '../player/mediaTimeline'
import type { PlayerLogLevel } from '../player/trackContext'
import { type ControlTexts, controlTexts, controlsMarkup } from './controlsMarkup'
import { getErrorMessage } from '../internal/status'
import { callPage } from '../internal/callPage'
import type { MediaCatalogTrack } from '../catalog'

const MICROS_PER_SECOND = 1_000_000
const MILLIS_PER_SECOND = 1_000
const SKIP_SECONDS_BY_KEY: Record<string, number> = { ArrowLeft: -1, ArrowRight: 1, ArrowDown: -5, ArrowUp: 5 }
const POINTER_IDLE_MS = 2_500

/// The arrow keys skip wherever the focus is, so a page holds one of these.
/// What `onLog` throws is reported with `reportError`.
/// Titles and ARIA labels are Japanese when the nearest `lang` attribute of the
/// container, its own or an ancestor's (else the document's), starts with `ja`,
/// and English otherwise. It is read once, at construction.
export class PlayerControls {
  readonly seekbar: HTMLInputElement
  private seeking = false
  private pointerIdleTimer: ReturnType<typeof setTimeout> | undefined
  private readonly markup: ChildNode[]
  private readonly text: ControlTexts
  private readonly listeners = new AbortController()

  private readonly onLog: (level: PlayerLogLevel, message: string) => void

  constructor(
    private readonly container: HTMLElement,
    private readonly player: LivePlayer,
    onLog: (level: PlayerLogLevel, message: string) => void
  ) {
    this.onLog = (level, message) => {
      forwardSdkLog(undefined, level, 'moq-wasm::media::player_controls', message)
      callPage(() => onLog(level, message))
    }
    container.classList.add('viewer-stage')
    const template = document.createElement('template')
    this.text = controlTexts(container.closest('[lang]')?.getAttribute('lang') ?? document.documentElement.lang)
    template.innerHTML = controlsMarkup(this.text)
    this.markup = Array.from(template.content.childNodes)
    container.append(template.content)
    this.seekbar = this.part<HTMLInputElement>('seekbar')
    this.part<HTMLButtonElement>('quality-button').popoverTargetElement = this.part('quality-menu')
    this.bind()
  }

  /// Takes the controls out of the container and stops listening to it and to
  /// the page's keys.
  dispose(): void {
    this.listeners.abort()
    clearTimeout(this.pointerIdleTimer)
    for (const node of this.markup) {
      node.remove()
    }
    this.container.classList.remove('viewer-stage', 'pointer-idle')
  }

  render(): void {
    const state = this.player.state
    fillSelect(this.part('video-track'), state.videoTracks, state.selectedVideoTrack, describeVideoTrack, {
      selected: state.adaptiveVideo,
      label: `Auto${describeAutoTrack(state)}`
    })
    fillSelect(this.part('audio-track'), state.audioTracks, state.selectedAudioTrack, (track) => track.label)
    this.renderPackaging(state)
    this.renderPlayPause(state.paused)
    this.part('buffering').hidden = !state.stalled
    this.renderSeekbar(state)
  }

  renderBuffer(stats: LivePlayerStats): void {
    this.part('buffer-current').textContent =
      stats.bufferMs === undefined
        ? 'Current: -'
        : `Current: ${Math.round(stats.bufferMs)} ms (${stats.fixedBuffer ? 'fixed' : `target ${Math.round(stats.targetBufferMs)}`})`
  }

  private part<T extends HTMLElement>(name: string): T {
    const found = this.container.querySelector<T>(`[data-part="${name}"]`)
    if (!found) {
      throw new Error(`missing control: ${name}`)
    }
    return found
  }

  private onValue(part: string, type: 'change' | 'input', apply: (value: string) => void): void {
    const control = this.part<HTMLInputElement | HTMLSelectElement>(part)
    control.addEventListener(type, () => apply(control.value))
  }

  private bind(): void {
    const { player, seekbar } = this
    this.onValue('video-track', 'change', (value) =>
      value === AUTO_VIDEO_TRACK ? player.setAdaptiveVideo(true) : void player.selectVideoTrack(value)
    )
    this.onValue('audio-track', 'change', (value) => void player.selectAudioTrack(value))
    this.onValue('packaging', 'change', (value) => void player.setPackaging(value as Packaging))
    this.onValue('speed', 'change', (value) => player.setPlaybackRate(Number(value)))
    this.onValue('volume', 'input', (value) => player.setVolume(Number(value)))
    this.onValue('catch-up', 'change', (value) => player.setCatchUp(value as CatchUp))
    this.part('live').addEventListener('click', () => this.goLive())
    this.part('play-pause').addEventListener('click', () => player.setPaused(!player.state.paused))
    this.part('fullscreen').addEventListener('click', () => void this.toggleFullscreen())
    for (const part of ['min-buffer', 'max-buffer']) {
      this.part(part).addEventListener('change', () => this.applyBufferPolicy())
    }
    const { signal } = this.listeners
    this.container.addEventListener('fullscreenchange', () => this.renderFullscreen(), { signal })
    for (const type of ['pointermove', 'pointerdown', 'keydown']) {
      this.container.addEventListener(type, () => this.markPointerActive(), { signal })
    }
    for (const button of Array.from(this.container.querySelectorAll<HTMLButtonElement>('[data-skip-seconds]'))) {
      button.addEventListener('click', () => player.skip(Number(button.dataset.skipSeconds)))
    }
    document.addEventListener(
      'keydown',
      (event) => {
        const seconds = SKIP_SECONDS_BY_KEY[event.key]
        if (seconds === undefined || this.usesArrowKeys(event.target)) {
          return
        }
        event.preventDefault()
        player.skip(seconds)
      },
      { signal }
    )
    seekbar.addEventListener('input', () => {
      this.seeking = true
      this.renderSeekPosition(seekbar.valueAsNumber, seekbar.valueAsNumber, Number(seekbar.max), player.state.isLive)
    })
    seekbar.addEventListener('change', () => {
      this.seeking = false
      this.seekTo(seekbar.valueAsNumber)
    })
    /// The axis spans the whole broadcast but only the replayable window can be
    /// fetched, so Home lands on that window instead of on a position the relay no
    /// longer holds. End goes to the end of the axis here rather than through the
    /// browser, whose End fires `change` only when it moves the thumb.
    seekbar.addEventListener('keydown', (event) => {
      if (event.key === 'End') {
        event.preventDefault()
        this.seeking = false
        this.seekTo(Number(seekbar.max))
        return
      }
      if (event.key !== 'Home') {
        return
      }
      event.preventDefault()
      this.seeking = false
      const start = player.state.seek.replayableStartSeconds
      seekbar.value = String(start)
      this.seekTo(start)
    })
    for (const type of ['pointercancel', 'blur']) {
      seekbar.addEventListener(type, () => {
        this.seeking = false
        this.renderSeekbar(player.state)
      })
    }
  }

  private usesArrowKeys(target: EventTarget | null): boolean {
    return target instanceof HTMLSelectElement || (target instanceof HTMLInputElement && target !== this.seekbar)
  }

  private goLive(): void {
    this.seeking = false
    this.player.goLive()
  }

  private applyBufferPolicy(): void {
    const policy: BufferPolicy = {
      minimumMs: this.nonNegativeNumber('min-buffer', DEFAULT_BUFFER_POLICY.minimumMs),
      maximumMs: this.nonNegativeNumber('max-buffer', DEFAULT_BUFFER_POLICY.maximumMs)
    }
    this.player.setBufferPolicy(policy)
    this.onLog(
      'info',
      `playout buffer ${policy.minimumMs}–${Number.isFinite(policy.maximumMs) ? policy.maximumMs : '∞'} ms`
    )
  }

  private nonNegativeNumber(part: string, fallback: number): number {
    const text = this.part<HTMLInputElement>(part).value
    const value = Number(text)
    return text !== '' && Number.isFinite(value) && value >= 0 ? value : fallback
  }

  private renderPackaging(state: LivePlayerState): void {
    const select = this.part<HTMLSelectElement>('packaging')
    for (const option of Array.from(select.options)) {
      option.disabled = option.value === 'cmaf' && !state.cmafAvailable
    }
    if (select.value !== state.packaging) {
      select.value = state.packaging
    }
  }

  private renderPlayPause(paused: boolean): void {
    const button = this.part('play-pause')
    if (button.getAttribute('aria-pressed') === String(paused)) {
      return
    }
    button.textContent = paused ? '▶' : '❚❚'
    button.setAttribute('aria-label', paused ? this.text.play : this.text.pause)
    button.setAttribute('aria-pressed', String(paused))
  }

  private renderSpeed(state: LivePlayerState): void {
    const select = this.part<HTMLSelectElement>('speed')
    select.disabled = !state.playbackRateAdjustable
    if (select.value !== String(state.playbackRate)) {
      select.value = String(state.playbackRate)
    }
  }

  private async toggleFullscreen(): Promise<void> {
    try {
      if (document.fullscreenElement === this.container) {
        await document.exitFullscreen()
      } else {
        await this.container.requestFullscreen()
      }
    } catch (error) {
      this.onLog('error', `fullscreen: ${getErrorMessage(error)}`)
    }
  }

  private renderFullscreen(): void {
    const fullscreen = document.fullscreenElement === this.container
    const button = this.part('fullscreen')
    const label = fullscreen ? this.text.exitFullscreen : this.text.fullscreen
    button.setAttribute('aria-label', label)
    button.title = label
    this.markPointerActive()
  }

  private markPointerActive(): void {
    this.container.classList.remove('pointer-idle')
    clearTimeout(this.pointerIdleTimer)
    this.pointerIdleTimer = setTimeout(() => {
      this.container.classList.add('pointer-idle')
    }, POINTER_IDLE_MS)
  }

  private renderSeekbar(state: LivePlayerState): void {
    const { seek } = state
    const { seekbar } = this
    const reviewing = state.mode === 'review'
    this.part('seek-available-window').dataset.seconds = seek.replayableSeconds.toFixed(1)
    this.part('live').hidden = !state.isLive
    this.part('live').classList.toggle('reviewing', reviewing)
    this.renderSpeed(state)
    if (this.seeking) {
      return
    }
    const latest = seek.liveEdgeSeconds
    const anchor = seek.anchorSeconds ?? latest
    const axisStart = seek.broadcastStartSeconds ?? seek.replayableStartSeconds
    // Keep a review anchor that has aged out of the live window on the seekbar.
    seekbar.min = String(Math.min(axisStart, anchor))
    seekbar.max = String(latest)
    seekbar.disabled = !seek.seekable
    const playhead = seek.playheadSeconds ?? latest
    seekbar.valueAsNumber = anchor
    this.renderReplayableWindow(seek.replayableStartSeconds, latest, state.isLive)
    this.renderReviewProgress(reviewing, anchor, playhead, latest)
    this.renderSeekPosition(anchor, playhead, latest, state.isLive && !reviewing)
  }

  private renderReviewProgress(reviewing: boolean, anchor: number, playhead: number, latest: number): void {
    const played = this.part('seek-review-progress')
    played.hidden = !reviewing || latest <= Number(this.seekbar.min)
    if (played.hidden) {
      return
    }
    played.style.left = this.percentOfAxis(anchor - Number(this.seekbar.min), latest)
    played.style.width = this.percentOfAxis(Math.max(0, playhead - anchor), latest)
  }

  private renderReplayableWindow(replayableStart: number, latest: number, live: boolean): void {
    const min = Number(this.seekbar.min)
    const window = this.part('seek-available-window')
    window.style.left = this.percentOfAxis(replayableStart - min, latest)
    window.style.width = this.percentOfAxis(latest - replayableStart, latest)
    this.part('seek-start').textContent =
      live && min > 0 ? `-${formatElapsed((latest - min) * MILLIS_PER_SECOND)}` : this.timeLabel(min)
  }

  private percentOfAxis(seconds: number, latest: number): string {
    const axis = latest - Number(this.seekbar.min)
    return axis > 0 ? `${((seconds / axis) * 100).toFixed(3)}%` : '0%'
  }

  private seekTo(captureSeconds: number): void {
    const state = this.player.state
    if (state.isLive) {
      // The seekbar max is frozen during a drag and between renders, so the
      // right end goes live even when a newer group moved the boundary past it.
      // It is a seek, so it keeps a pause; the LIVE button resumes.
      if (captureSeconds >= Number(this.seekbar.max)) {
        this.player.seek(Number.POSITIVE_INFINITY)
        return
      }
      // The drag started before groups aged out, so its left edge is stale.
      captureSeconds = Math.max(captureSeconds, state.seek.replayableStartSeconds)
    }
    this.player.seek(captureSeconds * MICROS_PER_SECOND)
  }

  private renderSeekPosition(anchor: number, playhead: number, latest: number, live: boolean): void {
    const behind = Math.max(0, latest - playhead)
    this.part('seek-position').textContent = live && behind < 0.1 ? 'LIVE' : `-${behind.toFixed(1)}s`
    const thumbBehind = Math.max(0, latest - anchor)
    this.seekbar.setAttribute(
      'aria-valuetext',
      thumbBehind < 0.1 ? 'Live' : `${thumbBehind.toFixed(1)} seconds behind live`
    )
    this.renderSeekElapsed(playhead, latest)
  }

  private renderSeekElapsed(position: number, latest: number): void {
    const live = this.player.state.isLive
    const elapsed = this.part('seek-elapsed')
    elapsed.hidden = live
    elapsed.textContent = live ? '' : `${this.timeLabel(position)} / ${this.timeLabel(latest)}`
  }

  private timeLabel(captureSeconds: number): string {
    const elapsed = captureSeconds > 0 ? this.player.elapsedMsAt(captureSeconds * MICROS_PER_SECOND) : undefined
    return elapsed === undefined ? '--:--' : formatElapsed(elapsed)
  }
}

const AUTO_VIDEO_TRACK = '@auto'

function fillSelect(
  select: HTMLSelectElement,
  tracks: MediaCatalogTrack[],
  selected: string,
  describe: (track: MediaCatalogTrack) => string,
  auto?: { selected: boolean; label: string }
): void {
  const names = [...(auto ? [AUTO_VIDEO_TRACK] : []), ...tracks.map((track) => track.name)]
  const current = Array.from(select.options).map((option) => option.value)
  if (names.length !== current.length || names.some((name, index) => name !== current[index])) {
    select.replaceChildren(
      ...names.map((name, index) => {
        const option = document.createElement('option')
        option.value = name
        const track = tracks[auto ? index - 1 : index]
        option.textContent = track ? describe(track) : ''
        return option
      })
    )
  }
  if (auto) {
    select.options[0].textContent = auto.label
  }
  const value = auto?.selected ? AUTO_VIDEO_TRACK : selected
  if (select.value !== value) {
    select.value = value
  }
}

function describeAutoTrack(state: LivePlayerState): string {
  const track = state.videoTracks.find((candidate) => candidate.name === state.selectedVideoTrack)
  return state.adaptiveVideo && track ? ` (${track.label})` : ''
}

function describeVideoTrack(track: MediaCatalogTrack): string {
  const resolution = track.width && track.height ? ` (${track.width}x${track.height})` : ''
  return `${track.label}${resolution}`
}

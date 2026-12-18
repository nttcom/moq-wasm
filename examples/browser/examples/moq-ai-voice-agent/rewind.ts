import type { SourceView } from 'moq-wasm/media'
import { formatPlayerStatus } from '../../utils/playerStatus'
import { t } from '../../utils/i18n'
import {
  type ReplayWindow,
  behindLiveSeconds,
  formatBehind,
  isTurnReplayable,
  replayWindow,
  scrubAction,
  scrubAxis,
  turnSeekSeconds
} from './rewindWindow'

const WINDOW_REFRESH_MS = 1000

export type RewindElements = {
  container: HTMLElement
  state: HTMLElement
  offset: HTMLElement
  scrubber: HTMLInputElement
  back: HTMLButtonElement
  play: HTMLButtonElement
  live: HTMLButtonElement
}

export type RewindSnapshot = {
  mode: 'live' | 'review'
  paused: boolean
  positionSeconds: number
  window: ReplayWindow | undefined
}

/// Controls the bot player's review of the last minute of its audio: scrub the replayable window,
/// jump back ten seconds, pause or resume the review, return to live, or seek to an answer.
export class RewindControls {
  private view: SourceView | undefined
  private unlisten: (() => void) | undefined
  private refreshTimer: ReturnType<typeof setInterval> | undefined
  private scrubbing = false
  /// The drag's value and its right edge as frozen at the drag's first `input`, kept because
  /// pointerup re-renders the scrubber before `change` arrives.
  private scrub: { value: number; max: number } | undefined

  constructor(
    private readonly elements: RewindElements,
    private readonly onUpdate?: (snapshot: RewindSnapshot | undefined) => void
  ) {
    elements.scrubber.addEventListener('input', () => {
      this.scrubbing = true
      this.scrub = {
        value: Number(elements.scrubber.value),
        max: this.scrub?.max ?? Number(elements.scrubber.max)
      }
      this.render()
    })
    elements.scrubber.addEventListener('change', () => {
      const scrub = this.scrub ?? { value: Number(elements.scrubber.value), max: Number(elements.scrubber.max) }
      this.scrubbing = false
      this.scrub = undefined
      this.applyScrub(scrub)
    })
    elements.scrubber.addEventListener('pointerdown', () => {
      this.scrub = undefined
    })
    for (const type of ['pointercancel', 'blur']) {
      elements.scrubber.addEventListener(type, () => {
        this.scrubbing = false
        this.scrub = undefined
        this.render()
      })
    }
    for (const type of ['pointerup', 'lostpointercapture']) {
      elements.scrubber.addEventListener(type, () => {
        if (!this.scrubbing) {
          return
        }
        this.scrubbing = false
        this.render()
      })
    }
    elements.scrubber.addEventListener('keydown', (event) => {
      if (event.key !== 'End') {
        return
      }
      event.preventDefault()
      this.scrubbing = false
      this.scrub = undefined
      this.view?.player.goLive()
      this.render()
    })
    elements.back.addEventListener('click', () => this.view?.player.skip(-10))
    elements.play.addEventListener('click', () => {
      const player = this.view?.player
      if (!player) {
        return
      }
      player.setPaused(!player.state.paused)
      this.render()
    })
    elements.live.addEventListener('click', () => {
      this.view?.player.goLive()
      this.render()
    })
  }

  attach(view: SourceView): void {
    this.unlisten?.()
    this.stopTimer()
    this.view = view
    this.scrubbing = false
    this.scrub = undefined
    this.unlisten = view.listen({ onPlayerChange: () => this.render(), onChange: () => this.render() })
    this.elements.container.hidden = false
    this.refreshTimer = setInterval(() => this.render(), WINDOW_REFRESH_MS)
    this.render()
  }

  detach(): void {
    this.unlisten?.()
    this.unlisten = undefined
    this.stopTimer()
    this.view = undefined
    this.scrubbing = false
    this.scrub = undefined
    const { container, state, offset, scrubber, back, play, live } = this.elements
    container.hidden = true
    delete container.dataset.mode
    delete container.dataset.seekable
    state.dataset.state = 'ok'
    state.textContent = t('ライブ', 'Live')
    delete offset.dataset.behindSeconds
    offset.textContent = '0.0 s'
    scrubber.removeAttribute('aria-valuetext')
    scrubber.min = '0'
    scrubber.max = '0'
    scrubber.value = '0'
    scrubber.disabled = true
    back.disabled = true
    play.disabled = true
    live.disabled = true
    this.onUpdate?.(undefined)
  }

  /// Seeks the player to the start of the answer stamped `ms`, unless that answer lies outside
  /// the replayable window.
  seekToMs(ms: number): boolean {
    const window = this.window()
    if (!window || !this.view || !isTurnReplayable(ms, window)) {
      return false
    }
    this.view.player.seek(turnSeekSeconds(ms, window) * 1_000_000)
    return true
  }

  private stopTimer(): void {
    if (this.refreshTimer !== undefined) {
      clearInterval(this.refreshTimer)
      this.refreshTimer = undefined
    }
  }

  private window(): ReplayWindow | undefined {
    const view = this.view
    return view ? replayWindow(view.player.state.seek) : undefined
  }

  private applyScrub({ value, max }: { value: number; max: number }): void {
    const view = this.view
    const { scrubber } = this.elements
    const window = this.window()
    if (!view || !window || scrubber.disabled) {
      return
    }
    const action = scrubAction(value, { ...window, endSeconds: max })
    if (action.kind === 'live') {
      view.player.goLive()
    } else {
      view.player.seek(action.captureSeconds * 1_000_000)
    }
    this.render()
  }

  private render(): void {
    const view = this.view
    if (!view) {
      return
    }
    const state = view.player.state
    const seek = state.seek
    const window = replayWindow(seek)
    const { container, state: stateNode, offset, scrubber, back, play, live } = this.elements
    const rewind = state.rewindStatus
    if (rewind.state === 'error') {
      stateNode.dataset.state = 'error'
      stateNode.textContent = formatPlayerStatus(rewind)
    } else if (state.mode === 'review') {
      stateNode.dataset.state = 'review'
      stateNode.textContent = state.paused ? t('一時停止中', 'Paused') : t('巻き戻し再生中', 'Playing rewind')
    } else {
      stateNode.dataset.state = 'ok'
      stateNode.textContent = t('ライブ', 'Live')
    }
    const start = window.startSeconds
    const end = window.endSeconds
    const replayable = Math.max(0, end - start)
    const position =
      state.mode === 'review'
        ? Math.min(end, Math.max(start, seek.playheadSeconds ?? seek.shownSeconds ?? seek.anchorSeconds ?? end))
        : end
    const axis = scrubAxis(window)
    const seekable = !axis.disabled && replayable > 0
    scrubber.disabled = !seekable
    back.disabled = !seekable
    play.disabled = state.mode !== 'review'
    live.disabled = state.mode !== 'review' && rewind.state !== 'error'
    play.textContent = state.paused ? t('再生', 'Play') : t('一時停止', 'Pause')
    container.dataset.mode = state.mode
    container.dataset.seekable = String(seekable)
    if (!this.scrubbing) {
      scrubber.min = String(axis.min)
      scrubber.max = String(axis.max)
    }
    if (this.scrubbing) {
      const value = Number(scrubber.value)
      const behind = behindLiveSeconds(Math.min(end, Math.max(start, value)), window)
      const atLiveEdge = value >= Number(scrubber.max)
      offset.dataset.behindSeconds = behind.toFixed(1)
      offset.textContent = formatBehind(behind)
      scrubber.setAttribute('aria-valuetext', atLiveEdge ? t('ライブ', 'Live') : formatBehind(behind))
    } else {
      const behind = behindLiveSeconds(position, window)
      const atLiveEdge = state.mode !== 'review' || behind < 0.05
      scrubber.value = String(position)
      scrubber.setAttribute('aria-valuetext', atLiveEdge ? t('ライブ', 'Live') : formatBehind(behind))
      offset.dataset.behindSeconds = (state.mode === 'review' ? behind : 0).toFixed(1)
      offset.textContent = state.mode === 'review' ? formatBehind(behind) : formatBehind(0)
    }
    this.onUpdate?.({ mode: state.mode, paused: state.paused, positionSeconds: position, window })
  }
}

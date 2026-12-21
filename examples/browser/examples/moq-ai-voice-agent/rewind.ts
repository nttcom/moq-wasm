import type { SourceView } from 'moq-wasm/media'
import { formatPlayerStatus } from '../../utils/playerStatus'
import { t } from '../../utils/i18n'
import {
  type ReplayWindow,
  behindLiveSeconds,
  formatBehind,
  isTurnReplayable,
  projectCaptureSeconds,
  replayWindow,
  rulerTicks,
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
  cursor: HTMLElement
  edge: HTMLElement
  ruler: HTMLElement
}

export type RewindSnapshot = {
  mode: 'live' | 'review'
  paused: boolean
  positionSeconds: number
  window: ReplayWindow | undefined
  projectionWindow: ReplayWindow | undefined
}

type Scrub = { value: number; min: number; max: number }

/// Controls the bot player's review of the last minute of its audio: scrub the replayable window,
/// jump back ten seconds, pause or resume the review, return to live, or seek to an answer.
export class RewindControls {
  private view: SourceView | undefined
  private unlisten: (() => void) | undefined
  private refreshTimer: ReturnType<typeof setInterval> | undefined
  private resizeObserver: ResizeObserver | undefined
  private rulerKey = ''
  private scrubbing = false
  /// The drag's value and its min/max as frozen at the drag's first `input`, kept because
  /// pointerup re-renders the scrubber before `change` arrives.
  private scrub: Scrub | undefined

  constructor(
    private readonly elements: RewindElements,
    private readonly onUpdate?: (snapshot: RewindSnapshot | undefined) => void
  ) {
    elements.scrubber.addEventListener('input', () => {
      this.scrubbing = true
      const previous = this.scrub
      this.scrub = {
        value: Number(elements.scrubber.value),
        min: previous?.min ?? Number(elements.scrubber.min),
        max: previous?.max ?? Number(elements.scrubber.max)
      }
      this.render()
    })
    elements.scrubber.addEventListener('change', () => {
      const scrub = this.scrub ?? {
        value: Number(elements.scrubber.value),
        min: Number(elements.scrubber.min),
        max: Number(elements.scrubber.max)
      }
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
      const key = (event as KeyboardEvent).key
      if (!isHandledKey(key) || !this.view || elements.scrubber.disabled) {
        return
      }
      event.preventDefault()
      this.handleKey(key)
    })
    elements.back.addEventListener('click', () => this.view?.player.skip(-10))
    elements.play.addEventListener('click', () => {
      const player = this.view?.player
      if (!player || player.state.mode !== 'review') {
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
    this.resizeObserver?.disconnect()
    this.view = view
    this.scrubbing = false
    this.scrub = undefined
    this.rulerKey = ''
    this.unlisten = view.listen({ onPlayerChange: () => this.render(), onChange: () => this.render() })
    if (typeof ResizeObserver !== 'undefined') {
      this.resizeObserver = new ResizeObserver(() => this.render())
      this.resizeObserver.observe(this.elements.ruler)
    }
    this.elements.container.hidden = false
    this.refreshTimer = setInterval(() => this.render(), WINDOW_REFRESH_MS)
    this.render()
  }

  detach(): void {
    this.unlisten?.()
    this.unlisten = undefined
    this.stopTimer()
    this.resizeObserver?.disconnect()
    this.resizeObserver = undefined
    this.view = undefined
    this.scrubbing = false
    this.scrub = undefined
    this.rulerKey = ''
    const { container, state, offset, scrubber, back, play, live, cursor, edge, ruler } = this.elements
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
    play.dataset.action = 'pause'
    play.setAttribute('aria-label', t('一時停止', 'Pause'))
    play.title = t('一時停止', 'Pause')
    live.disabled = true
    cursor.hidden = true
    edge.hidden = true
    ruler.hidden = true
    ruler.replaceChildren()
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

  private handleKey(key: string): void {
    const view = this.view
    const scrubber = this.elements.scrubber
    const window = this.window()
    if (!view || !window) {
      return
    }
    const axis = scrubAxis(window)
    if (axis.disabled) {
      return
    }
    const rendered = Number(scrubber.value)
    const current = Number.isFinite(rendered) ? rendered : window.endSeconds
    let target: number
    switch (key) {
      case 'ArrowLeft':
      case 'ArrowDown':
        target = current - 1
        break
      case 'ArrowRight':
      case 'ArrowUp':
        target = current + 1
        break
      case 'PageDown':
        target = current - 10
        break
      case 'PageUp':
        target = current + 10
        break
      case 'Home':
        target = axis.min
        break
      case 'End':
        target = axis.max
        break
      default:
        return
    }
    this.scrubbing = false
    this.scrub = undefined
    const clamped = Math.min(axis.max, Math.max(axis.min, target))
    const action = scrubAction(clamped, window)
    if (action.kind === 'live') {
      view.player.goLive()
    } else {
      view.player.seek(action.captureSeconds * 1_000_000)
    }
    this.render()
  }

  private applyScrub({ value, max }: Scrub): void {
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
    const { container, state: stateNode, offset, scrubber, back, play, live, cursor, edge } = this.elements
    const rewind = state.rewindStatus
    const start = window.startSeconds
    const end = window.endSeconds
    const hasAudio = Number.isFinite(end) && end > 0
    const axis = scrubAxis(window)
    const seekable = !axis.disabled
    const position =
      state.mode === 'review'
        ? Math.min(end, Math.max(start, seek.playheadSeconds ?? seek.shownSeconds ?? seek.anchorSeconds ?? end))
        : end
    const scrub = this.scrubbing ? this.scrub : undefined
    const frozenMin = scrub ? scrub.min : axis.min
    const frozenMax = scrub ? scrub.max : axis.max
    const projectionWindow: ReplayWindow = {
      startSeconds: frozenMin,
      endSeconds: frozenMax,
      seekable: window.seekable
    }
    const renderedPosition = scrub
      ? Math.min(
          frozenMax,
          Math.max(frozenMin, Number.isFinite(Number(scrubber.value)) ? Number(scrubber.value) : frozenMax)
        )
      : position

    let visualState: string
    let label: string
    if (rewind.state === 'error') {
      visualState = 'error'
      label = formatPlayerStatus(rewind)
    } else if (!hasAudio) {
      visualState = 'idle'
      label = t('音声待ち', 'Waiting for audio')
    } else if (state.mode === 'review') {
      if (state.paused) {
        visualState = 'paused'
        label = t('一時停止中', 'Paused')
      } else {
        visualState = 'review'
        label = t('巻き戻し再生中', 'Replay')
      }
    } else {
      visualState = 'ok'
      label = t('ライブ', 'Live')
    }
    if (stateNode.dataset.state !== visualState || stateNode.textContent !== label) {
      stateNode.dataset.state = visualState
      stateNode.textContent = label
    }

    scrubber.disabled = !seekable
    back.disabled = !seekable
    play.disabled = state.mode !== 'review'
    live.disabled = state.mode !== 'review' && rewind.state !== 'error'

    const paused = state.mode === 'review' && state.paused
    const action = paused ? 'play' : 'pause'
    const playLabel = paused ? t('再生', 'Play') : t('一時停止', 'Pause')
    if (play.dataset.action !== action) {
      play.dataset.action = action
    }
    if (play.getAttribute('aria-label') !== playLabel) {
      play.setAttribute('aria-label', playLabel)
    }
    if (play.title !== playLabel) {
      play.title = playLabel
    }

    container.dataset.mode = state.mode
    container.dataset.seekable = String(seekable)
    if (!scrub) {
      scrubber.min = String(axis.min)
      scrubber.max = String(axis.max)
    }
    if (!hasAudio) {
      offset.textContent = '—'
      delete offset.dataset.behindSeconds
      scrubber.removeAttribute('aria-valuetext')
      scrubber.value = '0'
    } else if (scrub) {
      const atFrozenMax = renderedPosition >= scrub.max
      const behind = behindLiveSeconds(Math.min(end, Math.max(start, renderedPosition)), window)
      offset.dataset.behindSeconds = (atFrozenMax ? 0 : behind).toFixed(1)
      offset.textContent = formatBehind(atFrozenMax ? 0 : behind)
      scrubber.setAttribute('aria-valuetext', atFrozenMax ? t('ライブ', 'Live') : formatBehind(behind))
    } else {
      const behind = behindLiveSeconds(position, window)
      const atLiveEdge = state.mode !== 'review' || behind < 0.05
      scrubber.value = String(position)
      scrubber.setAttribute('aria-valuetext', atLiveEdge ? t('ライブ', 'Live') : formatBehind(behind))
      const showBehind = state.mode === 'review' && !atLiveEdge
      offset.dataset.behindSeconds = (showBehind ? behind : 0).toFixed(1)
      offset.textContent = formatBehind(showBehind ? behind : 0)
    }

    const fraction = hasAudio ? projectCaptureSeconds(renderedPosition, projectionWindow) : undefined
    cursor.hidden = !hasAudio
    edge.hidden = !hasAudio
    if (fraction !== undefined) {
      cursor.style.left = `${(fraction * 100).toFixed(2)}%`
    }
    this.renderRuler(hasAudio ? projectionWindow : undefined)
    this.onUpdate?.({
      mode: state.mode,
      paused: state.paused,
      positionSeconds: renderedPosition,
      window,
      projectionWindow: hasAudio ? projectionWindow : undefined
    })
  }

  private renderRuler(window: ReplayWindow | undefined): void {
    const ruler = this.elements.ruler
    if (!window || !(window.endSeconds - window.startSeconds > 0)) {
      ruler.hidden = true
      if (this.rulerKey !== '') {
        this.rulerKey = ''
        ruler.replaceChildren()
      }
      return
    }
    ruler.hidden = false
    const ticks = rulerTicks(window, ruler.clientWidth)
    const key = `${ruler.clientWidth}:${ticks.map((tick) => `${tick.fraction.toFixed(4)}:${tick.label}`).join('|')}`
    if (key === this.rulerKey) {
      return
    }
    this.rulerKey = key
    ruler.replaceChildren(
      ...ticks.map((tick) => {
        const span = document.createElement('span')
        span.style.left = `${(tick.fraction * 100).toFixed(2)}%`
        span.textContent = tick.label
        return span
      })
    )
  }
}

function isHandledKey(key: string): boolean {
  return (
    key === 'ArrowLeft' ||
    key === 'ArrowDown' ||
    key === 'ArrowRight' ||
    key === 'ArrowUp' ||
    key === 'PageDown' ||
    key === 'PageUp' ||
    key === 'Home' ||
    key === 'End'
  )
}

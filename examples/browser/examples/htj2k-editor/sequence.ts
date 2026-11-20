import type { Camera, Location } from './camera'

/// An area of the source picture in fractions of its width and height.
export type Rect = { x: number; y: number; width: number; height: number }
export const WHOLE: Rect = { x: 0, y: 0, width: 1, height: 1 }

export type ZoomMode = 'none' | 'fixed' | 'push'
export type TransitionKind = 'cut' | 'crossfade' | 'flash'
export const TRANSITION_FRAMES: Record<TransitionKind, number> = { cut: 0, crossfade: 15, flash: 12 }
export const SPEEDS = [1, 0.5, 0.25] as const

/// One piece of the highlight: frames `start` through `end` of a camera.
export type Segment = {
  id: number
  camera: Camera
  start: Location
  end: Location
  /// The wallclock span, for the timeline.
  from: number
  to: number
  speed: number
  zoomMode: ZoomMode
  zoomRect: Rect | undefined
  transition: TransitionKind
}

/// `fixed` shows the rect throughout; `push` zooms in from the whole picture to it.
export function segmentZoom(segment: Segment): { from: Rect; to: Rect } | undefined {
  if (!segment.zoomRect || segment.zoomMode === 'none') {
    return undefined
  }
  return { from: segment.zoomMode === 'push' ? WHOLE : segment.zoomRect, to: segment.zoomRect }
}

/// The segment as `clip-export`'s program takes it.
export function programSegment(segment: Segment, first: boolean) {
  const point = (location: Location) => ({ group: Number(location.group), object: Number(location.object) })
  const transition = first ? 'cut' : segment.transition
  return {
    camera: segment.camera.path,
    start: point(segment.start),
    end: point(segment.end),
    speed: segment.speed,
    zoom: segmentZoom(segment) ?? null,
    transition: { kind: transition, frames: TRANSITION_FRAMES[transition] }
  }
}

/// The list of segments with their speed, zoom and transition controls.
export class SequencePanel {
  segments: Segment[] = []
  selected: Segment | undefined
  private nextId = 1

  constructor(
    private readonly container: HTMLElement,
    private readonly onChange: () => void
  ) {}

  add(segment: Omit<Segment, 'id'>): void {
    const added = { ...segment, id: this.nextId++ }
    this.segments.push(added)
    this.selected = added
    this.changed()
  }

  removeSelected(): void {
    if (!this.selected) {
      return
    }
    const index = this.segments.indexOf(this.selected)
    this.segments.splice(index, 1)
    this.selected = this.segments[Math.min(index, this.segments.length - 1)]
    this.changed()
  }

  /// Output length in seconds, before transitions overlap.
  durationOf(segment: Segment): number {
    const frames = (segment.to - segment.from) / (1000 / 30) + 1
    return frames / segment.speed / 30
  }

  render(): void {
    this.container.replaceChildren()
    if (this.segments.length === 0) {
      const empty = document.createElement('p')
      empty.className = 'stats'
      empty.textContent =
        'I / O で範囲を決め、Enter で追加します。1〜9 で別アングルに切り替えて同じ範囲を追加できます。'
      this.container.append(empty)
    }
    this.segments.forEach((segment, index) => this.container.append(this.row(segment, index)))
    const total = this.segments.reduce((sum, segment) => sum + this.durationOf(segment), 0)
    const summary = document.createElement('div')
    summary.className = 'stats'
    summary.textContent = `${this.segments.length} 区間 · 約 ${total.toFixed(1)} 秒`
    this.container.append(summary)
  }

  private row(segment: Segment, index: number): HTMLElement {
    const row = document.createElement('div')
    row.className = `segment${segment === this.selected ? ' selected' : ''}`
    row.addEventListener('click', () => {
      this.selected = segment
      this.changed()
    })
    const title = document.createElement('span')
    title.className = 'segment-title'
    title.textContent = `${index + 1}. ${segment.camera.label}  ${this.durationOf(segment).toFixed(1)}s`
    row.append(
      title,
      this.select(
        '速度',
        SPEEDS.map((speed) => [String(speed), speed === 1 ? '1x' : `${speed}x スロー`]),
        String(segment.speed),
        (value) => (segment.speed = Number(value))
      ),
      this.select(
        'ズーム',
        [
          ['none', 'なし'],
          ['fixed', '固定'],
          ['push', 'ズームイン']
        ],
        segment.zoomMode,
        (value) => (segment.zoomMode = value as ZoomMode),
        !segment.zoomRect
      ),
      this.select(
        'つなぎ',
        [
          ['cut', 'カット'],
          ['crossfade', 'クロスフェード'],
          ['flash', 'フラッシュ']
        ],
        index === 0 ? 'cut' : segment.transition,
        (value) => (segment.transition = value as TransitionKind),
        index === 0
      ),
      this.button('↑', index === 0, () => this.move(index, -1)),
      this.button('↓', index === this.segments.length - 1, () => this.move(index, 1)),
      this.button('✕', false, () => {
        this.selected = segment
        this.removeSelected()
      })
    )
    return row
  }

  private move(index: number, by: number): void {
    const [segment] = this.segments.splice(index, 1)
    this.segments.splice(index + by, 0, segment)
    this.changed()
  }

  private select(
    label: string,
    options: [string, string][],
    value: string,
    onInput: (value: string) => void,
    disabled = false
  ): HTMLElement {
    const wrapper = document.createElement('label')
    wrapper.className = 'segment-field'
    wrapper.textContent = label
    const select = document.createElement('select')
    select.disabled = disabled
    for (const [optionValue, optionLabel] of options) {
      select.add(new Option(optionLabel, optionValue, false, optionValue === value))
    }
    select.addEventListener('click', (event) => event.stopPropagation())
    select.addEventListener('change', () => {
      onInput(select.value)
      this.changed()
    })
    wrapper.append(select)
    return wrapper
  }

  private button(text: string, disabled: boolean, onClick: () => void): HTMLElement {
    const button = document.createElement('button')
    button.className = 'btn btn-small'
    button.textContent = text
    button.disabled = disabled
    button.addEventListener('click', (event) => {
      event.stopPropagation()
      onClick()
    })
    return button
  }

  private changed(): void {
    this.render()
    this.onChange()
  }
}

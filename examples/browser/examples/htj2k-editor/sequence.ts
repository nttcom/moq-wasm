import type { Camera, Location } from './camera'
import { duration, timecode } from './timecode'

/// An area of the source picture in fractions of its width and height.
export type Rect = { x: number; y: number; width: number; height: number }
export const WHOLE: Rect = { x: 0, y: 0, width: 1, height: 1 }

export type ZoomMode = 'none' | 'fixed' | 'push'
export type TransitionKind = 'cut' | 'crossfade' | 'flash'
export const TRANSITION_FRAMES: Record<TransitionKind, number> = { cut: 0, crossfade: 15, flash: 12 }
export const SPEEDS = [1, 0.5, 0.25] as const
const HISTORY_LIMIT = 50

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

/// Source length and output length of a segment, in ms.
export function lengths(segment: Segment): { source: number; output: number } {
  const source = segment.to - segment.from + 1000 / 30
  return { source, output: source / segment.speed }
}

export type SequenceHandlers = {
  /// The segment was picked: cue its camera at its start.
  cue(segment: Segment): void
  changed(): void
  thumbnail(segment: Segment): Promise<ImageBitmap | undefined>
  /// The zoom rect the source monitor holds for `camera`, if any.
  zoomRectOf(camera: Camera): Rect | undefined
}

/// The list of segments with their speed, zoom and transition controls,
/// and an undo history of every change.
export class SequencePanel {
  segments: Segment[] = []
  selected: Segment | undefined
  /// The segment the program monitor or the air is showing.
  playing: Segment | undefined
  private nextId = 1
  private readonly history: { segments: Segment[]; selected: number | undefined }[] = []
  private readonly thumbnails = new Map<string, Promise<ImageBitmap | undefined>>()

  constructor(
    private readonly container: HTMLElement,
    private readonly handlers: SequenceHandlers
  ) {}

  add(segment: Omit<Segment, 'id'>): void {
    this.remember()
    const added = { ...segment, id: this.nextId++ }
    this.segments.push(added)
    this.selected = added
    this.changed()
  }

  removeSelected(): void {
    if (!this.selected) {
      return
    }
    this.remember()
    const index = this.segments.indexOf(this.selected)
    this.segments.splice(index, 1)
    this.selected = this.segments[Math.min(index, this.segments.length - 1)]
    this.changed()
  }

  /// Replaces the selected segment's range, keeping its effects.
  updateSelected(range: Pick<Segment, 'camera' | 'start' | 'end' | 'from' | 'to'>): void {
    if (!this.selected) {
      return
    }
    this.remember()
    Object.assign(this.selected, range)
    this.changed()
  }

  /// Applies an edit to the selected segment, remembered for undo.
  edit(change: (segment: Segment) => void): void {
    if (!this.selected) {
      return
    }
    this.remember()
    change(this.selected)
    this.changed()
  }

  select(by: number): void {
    if (this.segments.length === 0) {
      return
    }
    const index = this.selected ? this.segments.indexOf(this.selected) : -1
    this.selected = this.segments[Math.min(Math.max(index + by, 0), this.segments.length - 1)]
    this.render()
    this.handlers.cue(this.selected)
    this.handlers.changed()
  }

  selectId(id: number): void {
    const segment = this.segments.find((candidate) => candidate.id === id)
    if (segment) {
      this.selected = segment
      this.render()
      this.handlers.changed()
    }
  }

  moveSelected(by: number): void {
    if (!this.selected) {
      return
    }
    const index = this.segments.indexOf(this.selected)
    const target = index + by
    if (target < 0 || target >= this.segments.length) {
      return
    }
    this.remember()
    this.segments.splice(index, 1)
    this.segments.splice(target, 0, this.selected)
    this.changed()
  }

  /// Returns false when there is nothing to undo.
  undo(): boolean {
    const previous = this.history.pop()
    if (!previous) {
      return false
    }
    this.segments = previous.segments
    this.selected = this.segments.find((segment) => segment.id === previous.selected)
    this.changed()
    return true
  }

  setPlaying(segment: Segment | undefined): void {
    if (segment !== this.playing) {
      this.playing = segment
      this.render()
    }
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
    const total = this.segments.reduce((sum, segment) => sum + lengths(segment).output, 0)
    const summary = document.createElement('div')
    summary.className = 'stats'
    summary.textContent = `${this.segments.length} 区間 · 出力 約 ${duration(total)}`
    this.container.append(summary)
  }

  private row(segment: Segment, index: number): HTMLElement {
    const row = document.createElement('div')
    row.className = 'segment'
    row.classList.toggle('selected', segment === this.selected)
    row.classList.toggle('playing', segment === this.playing)
    row.addEventListener('click', () => {
      this.selected = segment
      this.render()
      this.handlers.cue(segment)
      this.handlers.changed()
    })
    const number = document.createElement('span')
    number.className = 'segment-index'
    number.textContent = String(index + 1)
    const canvas = document.createElement('canvas')
    canvas.width = 160
    canvas.height = 90
    void this.thumbnail(segment).then((bitmap) => bitmap && canvas.getContext('2d')?.drawImage(bitmap, 0, 0, 160, 90))
    const info = document.createElement('div')
    info.className = 'segment-info'
    const { source, output } = lengths(segment)
    const head = document.createElement('b')
    head.textContent = `${segment.camera.label}  ${duration(output)}`
    const detail = document.createElement('div')
    detail.textContent = `${timecode(segment.from)} – ${timecode(segment.to).slice(6)}`
    const scale = document.createElement('div')
    scale.textContent =
      segment.speed === 1 ? `素材 ${duration(source)}` : `素材 ${duration(source)} → ${segment.speed}x`
    info.append(head, detail, scale)
    const rectFor = segment.zoomRect ?? this.handlers.zoomRectOf(segment.camera)
    row.append(
      number,
      canvas,
      info,
      this.field(
        '速度',
        SPEEDS.map((speed) => [String(speed), speed === 1 ? '1x' : `${speed}x スロー`]),
        String(segment.speed),
        (value) => (segment.speed = Number(value))
      ),
      this.field(
        'ズーム',
        [
          ['none', 'なし'],
          ['fixed', '固定'],
          ['push', 'ズームイン']
        ],
        segment.zoomMode,
        (value) => {
          segment.zoomMode = value as ZoomMode
          segment.zoomRect ??= this.handlers.zoomRectOf(segment.camera)
        },
        !rectFor,
        rectFor ? undefined : 'ソースモニタで Z（拡大範囲）を指定すると選べます'
      ),
      this.field(
        '入りのつなぎ',
        index === 0
          ? [['cut', '— 先頭']]
          : [
              ['cut', 'カット'],
              ['crossfade', 'クロスフェード'],
              ['flash', 'フラッシュ']
            ],
        index === 0 ? 'cut' : segment.transition,
        (value) => (segment.transition = value as TransitionKind),
        index === 0,
        index === 0 ? '先頭の区間には入りのつなぎがありません' : undefined
      ),
      this.actions(segment, index)
    )
    return row
  }

  private actions(segment: Segment, index: number): HTMLElement {
    const actions = document.createElement('div')
    actions.className = 'segment-actions'
    actions.append(
      this.button('↑', '上へ移動 (⇧↑)', index === 0, () => this.moveTo(segment, -1)),
      this.button('↓', '下へ移動 (⇧↓)', index === this.segments.length - 1, () => this.moveTo(segment, 1)),
      this.button(
        '✕',
        '区間を削除 (Delete)',
        false,
        () => {
          this.selected = segment
          this.removeSelected()
        },
        'btn-danger'
      )
    )
    return actions
  }

  private moveTo(segment: Segment, by: number): void {
    this.selected = segment
    this.moveSelected(by)
  }

  private thumbnail(segment: Segment): Promise<ImageBitmap | undefined> {
    const key = `${segment.camera.path}:${segment.start.group}:${segment.start.object}`
    let bitmap = this.thumbnails.get(key)
    if (!bitmap) {
      bitmap = this.handlers.thumbnail(segment)
      this.thumbnails.set(key, bitmap)
    }
    return bitmap
  }

  private field(
    label: string,
    options: [string, string][],
    value: string,
    onInput: (value: string) => void,
    disabled = false,
    title?: string
  ): HTMLElement {
    const wrapper = document.createElement('label')
    wrapper.className = 'segment-field'
    wrapper.textContent = label
    if (title) {
      wrapper.title = title
    }
    const select = document.createElement('select')
    select.disabled = disabled
    for (const [optionValue, optionLabel] of options) {
      select.add(new Option(optionLabel, optionValue, false, optionValue === value))
    }
    select.addEventListener('click', (event) => event.stopPropagation())
    select.addEventListener('change', () => {
      this.remember()
      onInput(select.value)
      // Give the keyboard back to the shortcuts at once.
      select.blur()
      this.changed()
    })
    wrapper.append(select)
    return wrapper
  }

  private button(text: string, label: string, disabled: boolean, onClick: () => void, kind = ''): HTMLElement {
    const button = document.createElement('button')
    button.className = `btn ${kind}`
    button.textContent = text
    button.title = label
    button.setAttribute('aria-label', label)
    button.disabled = disabled
    button.addEventListener('click', (event) => {
      event.stopPropagation()
      onClick()
      button.blur()
    })
    return button
  }

  private remember(): void {
    this.history.push({ segments: this.segments.map((segment) => ({ ...segment })), selected: this.selected?.id })
    if (this.history.length > HISTORY_LIMIT) {
      this.history.shift()
    }
  }

  private changed(): void {
    // The snapshot copies segments, so the selection follows the copy by id.
    this.selected = this.segments.find((segment) => segment.id === this.selected?.id)
    this.render()
    this.handlers.changed()
  }
}

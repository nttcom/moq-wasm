import { type Camera, FRAME_MS } from './camera'
import type { DecoderPool } from './decoder'
import { timecode } from './timecode'

const RULER_HEIGHT = 24
const ROW_HEIGHT = 58
const MINIMAP_HEIGHT = 10
const LABEL_WIDTH = 72
const THUMB_HEIGHT = 54
const THUMB_WIDTH = 96
const THUMB_GAP = 2
/// A proxy thumbnail is the 1/2 resolution of the 480x270 proxy.
const THUMB_SKIP = 1
const MAX_THUMBNAILS = 400
const MIN_PX_PER_SECOND = 8
const MAX_PX_PER_SECOND = 600
/// A press this close to IN or OUT drags it instead of seeking.
const MARK_GRAB_PX = 6
const DRAG_THRESHOLD_PX = 3

const COLORS = {
  mark: '#4cc9f0',
  invalid: '#ef233c',
  live: '#ef233c',
  playhead: '#ff4d6d',
  segment: '#f4a261',
  segmentSelected: '#ffd166',
  selectedRow: '#173430',
  row: '#171c1f',
  label: '#c7d0d5',
  labelSelected: '#2dd4bf'
}

/// Marks the timeline draws over the rows, in wallclock ms.
export type TimelineMarks = {
  playhead: number | undefined
  in: number | undefined
  out: number | undefined
  segments: { id: number; camera: Camera; from: number; to: number; selected: boolean }[]
}

export type TimelineHandlers = {
  /// A click on a row, or a scrub along the ruler on the selected camera.
  seek(camera: Camera, wallclock: number): void
  selectCamera(camera: Camera): void
  selectSegment(id: number): void
  /// IN or OUT dragged to a new wallclock.
  moveMark(edge: 'in' | 'out', wallclock: number): void
}

type Drag =
  | { kind: 'pan'; x: number; right: number; moved: boolean }
  | { kind: 'scrub' }
  | { kind: 'mark'; edge: 'in' | 'out' }
  | { kind: 'minimap' }

/// Rows of thumbnails per camera on one wallclock axis, so the same moment
/// of every angle lines up vertically. Follows the live edge until panned.
export class TimelineView {
  private readonly context: CanvasRenderingContext2D
  /// Insertion order is use order, for dropping the least recently drawn.
  private readonly thumbnails = new Map<string, ImageBitmap | 'loading'>()
  private pxPerSecond = 48
  /// The wallclock at the right edge; `undefined` follows the live edge.
  private right: number | undefined
  private drag: Drag | undefined
  private hoverX: number | undefined
  private cameras: Camera[] = []
  private marks: TimelineMarks = { playhead: undefined, in: undefined, out: undefined, segments: [] }
  private liveChip: { x: number; y: number; width: number; height: number } | undefined
  selected: Camera | undefined

  constructor(
    private readonly canvas: HTMLCanvasElement,
    private readonly decoders: DecoderPool,
    private readonly handlers: TimelineHandlers
  ) {
    this.context = canvas.getContext('2d')!
    canvas.addEventListener('wheel', (event) => this.onWheel(event), { passive: false })
    canvas.addEventListener('pointerdown', (event) => this.onPointerDown(event))
    canvas.addEventListener('pointermove', (event) => this.onPointerMove(event))
    canvas.addEventListener('pointerup', (event) => this.onPointerUp(event))
    canvas.addEventListener('pointerleave', () => {
      this.hoverX = undefined
      this.draw()
    })
    new ResizeObserver(() => this.draw()).observe(canvas)
  }

  get following(): boolean {
    return this.right === undefined
  }

  setCameras(cameras: Camera[]): void {
    this.cameras = cameras
    this.canvas.style.height = `${this.height()}px`
    this.draw()
  }

  setMarks(marks: TimelineMarks): void {
    this.marks = marks
    this.draw()
  }

  /// `factor` above 1 zooms in around `x`.
  zoom(factor: number, x = this.canvas.clientWidth / 2): void {
    const anchor = this.wallclockAt(x)
    this.pxPerSecond = Math.min(MAX_PX_PER_SECOND, Math.max(MIN_PX_PER_SECOND, this.pxPerSecond * factor))
    if (this.right !== undefined || x < this.canvas.clientWidth - 10) {
      this.right = anchor + ((this.canvas.clientWidth - x) / this.pxPerSecond) * 1000
    }
    this.draw()
  }

  followLive(): void {
    this.right = undefined
    this.draw()
  }

  /// Keeps the playhead in view once it leaves it.
  reveal(wallclock: number): void {
    const width = this.canvas.clientWidth - LABEL_WIDTH
    const left = this.rightEdge() - (width / this.pxPerSecond) * 1000
    if (wallclock < left || wallclock > this.rightEdge()) {
      this.right = wallclock + (width / 2 / this.pxPerSecond) * 1000
    }
  }

  draw(): void {
    const ratio = window.devicePixelRatio
    const width = this.canvas.clientWidth
    const height = this.height()
    if (this.canvas.width !== width * ratio || this.canvas.height !== height * ratio) {
      this.canvas.width = width * ratio
      this.canvas.height = height * ratio
    }
    const context = this.context
    context.setTransform(ratio, 0, 0, ratio, 0, 0)
    context.fillStyle = '#101416'
    context.fillRect(0, 0, width, height)
    this.cameras.forEach((camera, row) => this.drawLabel(camera, row))
    context.save()
    context.beginPath()
    context.rect(LABEL_WIDTH, 0, width - LABEL_WIDTH, height)
    context.clip()
    this.drawRuler(width)
    this.cameras.forEach((camera, row) => this.drawRow(camera, row, width))
    this.drawMarks()
    this.drawLiveEdge()
    this.drawHover()
    context.restore()
    this.drawMinimap(width)
    this.drawLiveChip(width)
  }

  private height(): number {
    return RULER_HEIGHT + ROW_HEIGHT * this.cameras.length + MINIMAP_HEIGHT + 4
  }

  private rowsBottom(): number {
    return RULER_HEIGHT + ROW_HEIGHT * this.cameras.length
  }

  private drawRuler(width: number): void {
    const context = this.context
    const left = this.wallclockAt(LABEL_WIDTH)
    const step = [1, 2, 5, 10, 15, 30, 60].find((seconds) => seconds * this.pxPerSecond >= 90) ?? 120
    context.fillStyle = '#1a2023'
    context.fillRect(LABEL_WIDTH, 0, width, RULER_HEIGHT)
    context.fillStyle = '#9aa5ab'
    context.font = '11px ui-monospace, monospace'
    context.strokeStyle = '#3a454c'
    for (let time = Math.ceil(left / (step * 1000)) * step * 1000; ; time += step * 1000) {
      const x = this.xOf(time)
      if (x > width) {
        break
      }
      context.beginPath()
      context.moveTo(x, RULER_HEIGHT - 7)
      context.lineTo(x, RULER_HEIGHT)
      context.stroke()
      context.fillText(timecode(time).slice(0, 8), x + 3, 14)
    }
  }

  private drawLabel(camera: Camera, row: number): void {
    const context = this.context
    const top = RULER_HEIGHT + row * ROW_HEIGHT
    const selected = camera === this.selected
    context.fillStyle = selected ? COLORS.selectedRow : COLORS.row
    context.fillRect(0, top, LABEL_WIDTH - 2, ROW_HEIGHT - 2)
    context.fillStyle = selected ? COLORS.labelSelected : COLORS.label
    context.font = 'bold 13px system-ui'
    context.fillText(camera.label, 8, top + ROW_HEIGHT / 2 - 2)
    context.font = '10px ui-monospace, monospace'
    context.fillText(`key ${camera.index + 1}`, 8, top + ROW_HEIGHT / 2 + 13)
  }

  /// One thumbnail per slot along the row: the group's first frame, or
  /// when groups lie further apart than a thumbnail, frames inside them.
  private drawRow(camera: Camera, row: number, width: number): void {
    const context = this.context
    const top = RULER_HEIGHT + row * ROW_HEIGHT
    context.fillStyle = camera === this.selected ? COLORS.selectedRow : COLORS.row
    context.fillRect(LABEL_WIDTH, top, width, ROW_HEIGHT - 2)
    const groups = camera.groups
    let nextFree = -Infinity
    for (let index = 0; index < groups.length; index++) {
      const record = groups[index]
      const groupX = this.xOf(record.wallclock)
      const nextX = index + 1 < groups.length ? this.xOf(groups[index + 1].wallclock) : groupX + this.pxPerSecond
      if (nextX < LABEL_WIDTH) {
        continue
      }
      if (groupX > width) {
        break
      }
      for (let x = Math.max(groupX, nextFree); x < nextX; x += THUMB_WIDTH + THUMB_GAP) {
        if (x + THUMB_WIDTH < LABEL_WIDTH) {
          continue
        }
        const frame = Math.round((((x - groupX) / this.pxPerSecond) * 1000) / FRAME_MS)
        const thumbnail = this.thumbnail(camera, record.group, frame)
        if (thumbnail && thumbnail !== 'loading') {
          context.drawImage(thumbnail, x, top + 2, THUMB_WIDTH, THUMB_HEIGHT)
        } else {
          context.fillStyle = '#242c31'
          context.fillRect(x, top + 2, THUMB_WIDTH, THUMB_HEIGHT)
        }
        nextFree = x + THUMB_WIDTH + THUMB_GAP
      }
    }
  }

  private drawMarks(): void {
    const context = this.context
    const bottom = this.rowsBottom()
    for (const segment of this.marks.segments) {
      const row = this.cameras.indexOf(segment.camera)
      const top = RULER_HEIGHT + row * ROW_HEIGHT
      context.strokeStyle = segment.selected ? COLORS.segmentSelected : COLORS.segment
      context.lineWidth = segment.selected ? 3 : 2
      context.strokeRect(this.xOf(segment.from), top + 1, this.xOf(segment.to) - this.xOf(segment.from), ROW_HEIGHT - 4)
    }
    context.lineWidth = 1
    const { in: start, out: end } = this.marks
    const invalid = start !== undefined && end !== undefined && end <= start
    const color = invalid ? COLORS.invalid : COLORS.mark
    if (start !== undefined && end !== undefined && !invalid) {
      context.fillStyle = 'rgba(76, 201, 240, 0.16)'
      context.fillRect(this.xOf(start), RULER_HEIGHT, this.xOf(end) - this.xOf(start), bottom - RULER_HEIGHT)
    }
    const bracket = (wallclock: number, edge: 'in' | 'out') => {
      const x = this.xOf(wallclock)
      context.fillStyle = color
      context.fillRect(x - 1, 0, 2, bottom)
      const tip = edge === 'in' ? 7 : -7
      context.fillRect(Math.min(x, x + tip), 0, 7, 3)
      context.fillRect(Math.min(x, x + tip), bottom - 3, 7, 3)
      context.font = 'bold 10px ui-monospace, monospace'
      context.fillText(edge === 'in' ? 'IN' : 'OUT', edge === 'in' ? x + 3 : x - 22, RULER_HEIGHT - 2)
    }
    if (start !== undefined) {
      bracket(start, 'in')
    }
    if (end !== undefined) {
      bracket(end, 'out')
    }
    if (this.marks.playhead !== undefined) {
      const x = this.xOf(this.marks.playhead)
      context.fillStyle = COLORS.playhead
      context.fillRect(x - 1, 0, 2, bottom)
      context.beginPath()
      context.moveTo(x - 6, 0)
      context.lineTo(x + 6, 0)
      context.lineTo(x, 8)
      context.fill()
    }
  }

  private drawLiveEdge(): void {
    const live = this.liveWallclock()
    if (live === undefined) {
      return
    }
    const context = this.context
    const x = this.xOf(live)
    context.strokeStyle = COLORS.live
    context.setLineDash([4, 4])
    context.beginPath()
    context.moveTo(x, RULER_HEIGHT)
    context.lineTo(x, this.rowsBottom())
    context.stroke()
    context.setLineDash([])
    context.fillStyle = COLORS.live
    context.fillRect(x - 15, RULER_HEIGHT - 12, 30, 12)
    context.fillStyle = '#fff'
    context.font = 'bold 9px ui-monospace, monospace'
    context.fillText('LIVE', x - 11, RULER_HEIGHT - 3)
  }

  private drawHover(): void {
    if (this.hoverX === undefined || this.hoverX < LABEL_WIDTH || this.drag) {
      return
    }
    const context = this.context
    context.fillStyle = 'rgba(255, 255, 255, 0.35)'
    context.fillRect(this.hoverX, RULER_HEIGHT, 1, this.rowsBottom() - RULER_HEIGHT)
    const label = timecode(this.wallclockAt(this.hoverX))
    context.font = '11px ui-monospace, monospace'
    const labelWidth = context.measureText(label).width + 8
    const x = Math.min(this.hoverX + 4, this.canvas.clientWidth - labelWidth)
    context.fillStyle = 'rgba(0, 0, 0, 0.8)'
    context.fillRect(x, RULER_HEIGHT + 2, labelWidth, 15)
    context.fillStyle = '#fff'
    context.fillText(label, x + 4, RULER_HEIGHT + 13)
  }

  /// The whole cached span, with the part in view highlighted.
  private drawMinimap(width: number): void {
    const span = this.cachedSpan()
    const top = this.rowsBottom() + 3
    const context = this.context
    context.fillStyle = '#1a2023'
    context.fillRect(LABEL_WIDTH, top, width - LABEL_WIDTH, MINIMAP_HEIGHT)
    if (!span) {
      return
    }
    const scale = (width - LABEL_WIDTH) / Math.max(span.to - span.from, 1)
    const viewLeft = this.wallclockAt(LABEL_WIDTH)
    const x0 = LABEL_WIDTH + Math.max(0, viewLeft - span.from) * scale
    const x1 = LABEL_WIDTH + Math.min(span.to - span.from, this.rightEdge() - span.from) * scale
    context.fillStyle = 'rgba(45, 212, 191, 0.45)'
    context.fillRect(x0, top, Math.max(x1 - x0, 3), MINIMAP_HEIGHT)
    if (this.marks.playhead !== undefined) {
      context.fillStyle = COLORS.playhead
      context.fillRect(LABEL_WIDTH + (this.marks.playhead - span.from) * scale - 1, top, 2, MINIMAP_HEIGHT)
    }
    context.fillStyle = '#9aa5ab'
    context.font = '9px ui-monospace, monospace'
    context.fillText(timecode(span.from).slice(0, 8), 4, top + MINIMAP_HEIGHT - 1)
  }

  /// A "back to live" chip while the view does not follow the live edge.
  private drawLiveChip(width: number): void {
    this.liveChip = undefined
    if (this.following) {
      return
    }
    const context = this.context
    const chip = { x: width - 118, y: 3, width: 112, height: 17 }
    context.fillStyle = 'rgba(239, 35, 60, 0.9)'
    context.fillRect(chip.x, chip.y, chip.width, chip.height)
    context.fillStyle = '#fff'
    context.font = 'bold 11px system-ui'
    context.fillText('▶ LIVE 追従を再開', chip.x + 8, chip.y + 12)
    this.liveChip = chip
  }

  private thumbnail(camera: Camera, group: bigint, frame: number): ImageBitmap | 'loading' | undefined {
    const key = `${camera.path}:${group}:${frame}`
    const cached = this.thumbnails.get(key)
    if (cached) {
      this.thumbnails.delete(key)
      this.thumbnails.set(key, cached)
      return cached
    }
    this.thumbnails.set(key, 'loading')
    this.evict()
    void camera
      .proxyGroup(group)
      .then((frames) => {
        // Rounding may land past a closed group's last frame, but the newest
        // group may simply not hold that frame yet.
        const newest = group === camera.groups.at(-1)?.group
        const payload = frames[frame] ?? (newest ? undefined : frames.at(-1))
        return payload ? this.decoders.decode(payload, THUMB_SKIP) : undefined
      })
      .then((bitmap) => {
        if (bitmap && this.thumbnails.get(key) === 'loading') {
          this.thumbnails.set(key, bitmap)
          this.draw()
        } else {
          bitmap?.close()
          // The newest group may not hold this frame yet; ask again later.
          this.thumbnails.delete(key)
        }
      })
      .catch(() => this.thumbnails.delete(key))
    return 'loading'
  }

  private evict(): void {
    while (this.thumbnails.size > MAX_THUMBNAILS) {
      const [key, oldest] = this.thumbnails.entries().next().value!
      this.thumbnails.delete(key)
      if (oldest !== 'loading') {
        oldest.close()
      }
    }
  }

  private onWheel(event: WheelEvent): void {
    event.preventDefault()
    // A sideways swipe or Shift+wheel pans; a vertical wheel or a pinch zooms.
    const pan = event.shiftKey ? event.deltaY : event.deltaX
    if (Math.abs(pan) > Math.abs(event.shiftKey ? 0 : event.deltaY)) {
      this.right = this.rightEdge() + (pan / this.pxPerSecond) * 1000
      this.draw()
      return
    }
    this.zoom(event.deltaY < 0 ? 1.2 : 1 / 1.2, event.offsetX)
  }

  private onPointerDown(event: PointerEvent): void {
    const { offsetX: x, offsetY: y } = event
    const chip = this.liveChip
    if (chip && x >= chip.x && x <= chip.x + chip.width && y >= chip.y && y <= chip.y + chip.height) {
      this.followLive()
      return
    }
    this.canvas.setPointerCapture(event.pointerId)
    if (y > this.rowsBottom() && x > LABEL_WIDTH) {
      this.drag = { kind: 'minimap' }
      this.jumpTo(x)
      return
    }
    if (x < LABEL_WIDTH) {
      const camera = this.cameraAt(y)
      if (camera) {
        this.handlers.selectCamera(camera)
      }
      return
    }
    for (const edge of ['in', 'out'] as const) {
      const mark = this.marks[edge]
      if (mark !== undefined && Math.abs(this.xOf(mark) - x) <= MARK_GRAB_PX) {
        this.drag = { kind: 'mark', edge }
        return
      }
    }
    if (y < RULER_HEIGHT) {
      this.drag = { kind: 'scrub' }
      this.scrub(x)
      return
    }
    this.drag = { kind: 'pan', x, right: this.rightEdge(), moved: false }
  }

  private onPointerMove(event: PointerEvent): void {
    this.hoverX = event.offsetX
    const drag = this.drag
    if (!drag) {
      this.draw()
      return
    }
    if (drag.kind === 'pan') {
      if (Math.abs(event.offsetX - drag.x) > DRAG_THRESHOLD_PX) {
        drag.moved = true
        this.right = drag.right - ((event.offsetX - drag.x) / this.pxPerSecond) * 1000
        this.draw()
      }
    } else if (drag.kind === 'scrub') {
      this.scrub(event.offsetX)
    } else if (drag.kind === 'mark') {
      this.handlers.moveMark(drag.edge, this.wallclockAt(event.offsetX))
    } else {
      this.jumpTo(event.offsetX)
    }
  }

  private onPointerUp(event: PointerEvent): void {
    const drag = this.drag
    this.drag = undefined
    if (drag?.kind !== 'pan' || drag.moved) {
      this.draw()
      return
    }
    const wallclock = this.wallclockAt(event.offsetX)
    const camera = this.cameraAt(event.offsetY)
    const hit = this.marks.segments.find(
      (segment) => segment.camera === camera && wallclock >= segment.from && wallclock <= segment.to
    )
    if (hit) {
      this.handlers.selectSegment(hit.id)
    }
    if (camera) {
      this.handlers.seek(camera, wallclock)
    }
  }

  private scrub(x: number): void {
    const camera = this.selected ?? this.cameras[0]
    if (camera) {
      this.handlers.seek(camera, this.wallclockAt(Math.max(x, LABEL_WIDTH)))
    }
  }

  private jumpTo(x: number): void {
    const span = this.cachedSpan()
    if (!span) {
      return
    }
    const width = this.canvas.clientWidth - LABEL_WIDTH
    const wallclock = span.from + ((x - LABEL_WIDTH) / width) * (span.to - span.from)
    this.right = wallclock + (width / 2 / this.pxPerSecond) * 1000
    this.draw()
  }

  private cameraAt(y: number): Camera | undefined {
    return this.cameras[Math.floor((y - RULER_HEIGHT) / ROW_HEIGHT)]
  }

  private cachedSpan(): { from: number; to: number } | undefined {
    const firsts = this.cameras.flatMap((camera) => camera.groups.slice(0, 1).map((record) => record.wallclock))
    const live = this.liveWallclock()
    return firsts.length && live !== undefined ? { from: Math.min(...firsts), to: live } : undefined
  }

  private liveWallclock(): number | undefined {
    const lives = this.cameras.flatMap((camera) => (camera.liveWallclock === undefined ? [] : [camera.liveWallclock]))
    return lives.length ? Math.max(...lives) : undefined
  }

  private rightEdge(): number {
    return this.right ?? (this.liveWallclock() ?? 0) + 2000
  }

  private xOf(wallclock: number): number {
    return this.canvas.clientWidth - ((this.rightEdge() - wallclock) / 1000) * this.pxPerSecond
  }

  private wallclockAt(x: number): number {
    return this.rightEdge() - ((this.canvas.clientWidth - x) / this.pxPerSecond) * 1000
  }
}

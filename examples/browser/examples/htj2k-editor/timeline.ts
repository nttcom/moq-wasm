import type { Camera } from './camera'
import type { DecoderPool } from './decoder'

const RULER_HEIGHT = 22
const ROW_HEIGHT = 58
const LABEL_WIDTH = 64
const THUMB_HEIGHT = 54
const THUMB_WIDTH = 96
/// A proxy thumbnail is the 1/2 resolution of the 480x270 proxy.
const THUMB_SKIP = 1
const MIN_PX_PER_SECOND = 8
const MAX_PX_PER_SECOND = 400

/// Marks the timeline draws over the rows, in wallclock ms.
export type TimelineMarks = {
  playhead: number | undefined
  in: number | undefined
  out: number | undefined
  segments: { camera: Camera; from: number; to: number; selected: boolean }[]
}

/// Rows of thumbnails per camera on one wallclock axis, so the same moment
/// of every angle lines up vertically. Follows the live edge until panned.
export class TimelineView {
  private readonly context: CanvasRenderingContext2D
  private readonly thumbnails = new Map<string, ImageBitmap | 'loading'>()
  private pxPerSecond = 48
  /// The wallclock at the right edge; `undefined` follows the live edge.
  private right: number | undefined
  private drag: { x: number; right: number } | undefined
  private cameras: Camera[] = []
  private marks: TimelineMarks = { playhead: undefined, in: undefined, out: undefined, segments: [] }
  selected: Camera | undefined

  constructor(
    private readonly canvas: HTMLCanvasElement,
    private readonly decoders: DecoderPool,
    private readonly onSeek: (camera: Camera, wallclock: number) => void
  ) {
    this.context = canvas.getContext('2d')!
    canvas.addEventListener('wheel', (event) => {
      event.preventDefault()
      this.zoom(event.deltaY < 0 ? 1.25 : 0.8, event.offsetX)
    })
    canvas.addEventListener('pointerdown', (event) => {
      this.drag = { x: event.offsetX, right: this.rightEdge() }
      canvas.setPointerCapture(event.pointerId)
    })
    canvas.addEventListener('pointermove', (event) => {
      if (this.drag && Math.abs(event.offsetX - this.drag.x) > 3) {
        this.right = this.drag.right - ((event.offsetX - this.drag.x) / this.pxPerSecond) * 1000
        this.draw()
      }
    })
    canvas.addEventListener('pointerup', (event) => {
      const dragged = this.drag && Math.abs(event.offsetX - this.drag.x) > 3
      this.drag = undefined
      if (dragged) {
        return
      }
      const row = Math.floor((event.offsetY - RULER_HEIGHT) / ROW_HEIGHT)
      const camera = this.cameras[row] ?? this.selected
      if (camera && event.offsetX > LABEL_WIDTH) {
        this.onSeek(camera, this.wallclockAt(event.offsetX))
      }
    })
    new ResizeObserver(() => this.draw()).observe(canvas)
  }

  setCameras(cameras: Camera[]): void {
    this.cameras = cameras
    this.canvas.style.height = `${RULER_HEIGHT + ROW_HEIGHT * cameras.length}px`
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
    const height = RULER_HEIGHT + ROW_HEIGHT * this.cameras.length
    if (this.canvas.width !== width * ratio || this.canvas.height !== height * ratio) {
      this.canvas.width = width * ratio
      this.canvas.height = height * ratio
    }
    const context = this.context
    context.setTransform(ratio, 0, 0, ratio, 0, 0)
    context.fillStyle = '#15191c'
    context.fillRect(0, 0, width, height)
    this.drawRuler(width)
    this.cameras.forEach((camera, row) => this.drawRow(camera, row, width))
    this.drawMarks(height)
  }

  private drawRuler(width: number): void {
    const context = this.context
    const left = this.wallclockAt(LABEL_WIDTH)
    const step = [1, 2, 5, 10, 15, 30, 60].find((seconds) => seconds * this.pxPerSecond >= 70) ?? 120
    context.fillStyle = '#9aa5ab'
    context.font = '11px ui-monospace, monospace'
    context.strokeStyle = '#38424a'
    for (let time = Math.ceil(left / (step * 1000)) * step * 1000; ; time += step * 1000) {
      const x = this.xOf(time)
      if (x > width) {
        break
      }
      context.beginPath()
      context.moveTo(x, RULER_HEIGHT - 6)
      context.lineTo(x, RULER_HEIGHT)
      context.stroke()
      context.fillText(new Date(time).toLocaleTimeString(), x + 3, 13)
    }
  }

  private drawRow(camera: Camera, row: number, width: number): void {
    const context = this.context
    const top = RULER_HEIGHT + row * ROW_HEIGHT
    context.fillStyle = camera === this.selected ? '#223a36' : '#1c2226'
    context.fillRect(0, top, width, ROW_HEIGHT - 2)
    context.fillStyle = camera === this.selected ? '#5fd3bc' : '#c7d0d5'
    context.font = 'bold 12px system-ui'
    context.fillText(camera.label, 8, top + ROW_HEIGHT / 2 + 4)
    // Thumbnails at least a thumbnail apart: one per group when zoomed in.
    let nextFree = LABEL_WIDTH
    for (const record of camera.groups) {
      const x = this.xOf(record.wallclock)
      if (x + THUMB_WIDTH < LABEL_WIDTH || x < nextFree) {
        continue
      }
      if (x > width) {
        break
      }
      // A little overlap keeps groups a thumbnail apart from dropping every other one.
      nextFree = x + THUMB_WIDTH * 0.9
      const thumbnail = this.thumbnail(camera, record.group)
      if (thumbnail && thumbnail !== 'loading') {
        context.drawImage(thumbnail, x, top + 2, THUMB_WIDTH, THUMB_HEIGHT)
      } else {
        context.fillStyle = '#2a3238'
        context.fillRect(x, top + 2, THUMB_WIDTH, THUMB_HEIGHT)
      }
    }
  }

  private drawMarks(height: number): void {
    const context = this.context
    for (const segment of this.marks.segments) {
      const row = this.cameras.indexOf(segment.camera)
      const top = RULER_HEIGHT + row * ROW_HEIGHT
      context.strokeStyle = segment.selected ? '#ffd166' : '#f4a261'
      context.lineWidth = segment.selected ? 3 : 2
      context.strokeRect(this.xOf(segment.from), top + 1, this.xOf(segment.to) - this.xOf(segment.from), ROW_HEIGHT - 4)
    }
    context.lineWidth = 1
    const { in: start, out: end } = this.marks
    if (start !== undefined) {
      const x0 = this.xOf(start)
      const x1 = end !== undefined && end > start ? this.xOf(end) : x0 + 2
      context.fillStyle = 'rgba(95, 211, 188, 0.22)'
      context.fillRect(x0, RULER_HEIGHT, x1 - x0, height - RULER_HEIGHT)
      context.fillStyle = '#5fd3bc'
      context.fillRect(x0, RULER_HEIGHT, 2, height - RULER_HEIGHT)
      context.fillRect(x1 - 2, RULER_HEIGHT, 2, height - RULER_HEIGHT)
    }
    if (this.marks.playhead !== undefined) {
      const x = this.xOf(this.marks.playhead)
      context.fillStyle = '#ef476f'
      context.fillRect(x - 1, 0, 2, height)
    }
  }

  private thumbnail(camera: Camera, group: bigint): ImageBitmap | 'loading' | undefined {
    const key = `${camera.path}:${group}`
    const cached = this.thumbnails.get(key)
    if (cached) {
      return cached
    }
    // The newest group may not have its first frame cached in full yet.
    if (group === camera.groups.at(-1)?.group) {
      return undefined
    }
    this.thumbnails.set(key, 'loading')
    void camera
      .proxyGroup(group)
      .then((frames) => (frames[0] ? this.decoders.decode(frames[0], THUMB_SKIP) : undefined))
      .then((bitmap) => {
        if (bitmap) {
          this.thumbnails.set(key, bitmap)
          this.draw()
        } else {
          this.thumbnails.delete(key)
        }
      })
      .catch(() => this.thumbnails.delete(key))
    return 'loading'
  }

  private rightEdge(): number {
    if (this.right !== undefined) {
      return this.right
    }
    const live = Math.max(0, ...this.cameras.map((camera) => camera.liveWallclock ?? 0))
    return live + 2000
  }

  private xOf(wallclock: number): number {
    return this.canvas.clientWidth - ((this.rightEdge() - wallclock) / 1000) * this.pxPerSecond
  }

  private wallclockAt(x: number): number {
    return this.rightEdge() - ((this.canvas.clientWidth - x) / this.pxPerSecond) * 1000
  }
}

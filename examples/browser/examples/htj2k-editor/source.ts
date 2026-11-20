import { type Camera, FRAME_MS, type Location, PROXY_TRACK } from './camera'
import { Decoder } from './decoder'
import type { Rect } from './sequence'

export type SourceState = 'live' | 'playing' | 'paused'

/// The source monitor: plays one camera's proxy live or from a point, and
/// shows the full track's frame when paused. A zoom rect drawn on it magnifies
/// that area, from the full-size frame while paused.
export class SourcePlayer {
  private readonly context: CanvasRenderingContext2D
  private readonly decoder = new Decoder()
  /// Bumped on every mode switch, so a loop of the previous mode stops.
  private run = 0
  private shown: ImageBitmap | undefined
  private shownFull = false
  private drawing: { x: number; y: number; rect: Rect } | undefined
  camera: Camera | undefined
  position: Location | undefined
  state: SourceState = 'paused'
  zoomRect: Rect | undefined
  magnify = false
  zoomDrawing = false

  constructor(
    private readonly canvas: HTMLCanvasElement,
    private readonly onChange: () => void
  ) {
    this.context = canvas.getContext('2d')!
    canvas.addEventListener('pointerdown', (event) => this.startDrawing(event))
    canvas.addEventListener('pointermove', (event) => this.continueDrawing(event))
    canvas.addEventListener('pointerup', () => this.finishDrawing())
  }

  get wallclock(): number | undefined {
    return this.position && this.camera?.wallclockOf(this.position)
  }

  async live(camera: Camera): Promise<void> {
    const run = this.switchTo(camera, 'live')
    const subscription = await camera.session.subscribe(camera.namespace, PROXY_TRACK)
    for await (const object of subscription) {
      if (run !== this.run) {
        void subscription.close()
        return
      }
      this.position = { group: object.groupId, object: object.objectId }
      if (this.decoder.queued === 0) {
        void this.show(object.objectPayload, false)
      }
      this.onChange()
    }
  }

  /// Plays the proxy from `from` on, a group per FETCH, and goes live at the
  /// newest group.
  async play(camera: Camera, from: Location): Promise<void> {
    const run = this.switchTo(camera, 'playing')
    let group: bigint | undefined = from.group
    let object = Number(from.object)
    let next = performance.now()
    while (group !== undefined) {
      if (group === camera.groups.at(-1)?.group) {
        void this.live(camera)
        return
      }
      const frames = await camera.proxyGroup(group)
      const following = camera.nextGroup(group)
      if (following !== undefined) {
        // Fetch the next group while this one plays, so playback does not stall at the boundary.
        void camera.proxyGroup(following)
      }
      for (; object < frames.length; object++) {
        if (run !== this.run) {
          return
        }
        if (!frames[object]) {
          continue
        }
        this.position = { group, object: BigInt(object) }
        void this.show(frames[object], false)
        this.onChange()
        next += FRAME_MS
        await sleep(next - performance.now())
      }
      group = camera.nextGroup(group)
      object = 0
    }
  }

  /// Stops at the frame shown and replaces it with the full track's.
  async pause(): Promise<void> {
    const camera = this.camera
    const position = this.position
    if (!camera || !position) {
      return
    }
    const run = this.switchTo(camera, 'paused')
    const frame = await camera.fullFrame(position)
    if (frame && run === this.run) {
      await this.show(frame, true)
    }
  }

  async toggle(): Promise<void> {
    if (this.state === 'paused' && this.camera && this.position) {
      await this.play(this.camera, this.position)
    } else {
      await this.pause()
    }
  }

  /// Moves `frames` frames, across groups, and pauses there.
  async step(frames: number): Promise<void> {
    const camera = this.camera
    if (!camera || !this.position) {
      return
    }
    let { group } = this.position
    let object = Number(this.position.object) + frames
    for (;;) {
      if (object < 0) {
        const previous = camera.previousGroup(group)
        if (previous === undefined) {
          object = 0
          break
        }
        group = previous
        object += (await camera.proxyGroup(group)).length
        continue
      }
      const length = (await camera.proxyGroup(group)).length
      const next = camera.nextGroup(group)
      if (object >= length && next !== undefined) {
        object -= length
        group = next
        continue
      }
      object = Math.min(object, Math.max(length - 1, 0))
      break
    }
    this.position = { group, object: BigInt(object) }
    this.onChange()
    await this.pause()
  }

  /// Shows `camera` at `wallclock`, keeping on playing if it was.
  async seek(camera: Camera, wallclock: number): Promise<void> {
    const location = camera.locationAt(wallclock)
    if (!location) {
      return
    }
    if (this.state === 'paused') {
      this.camera = camera
      this.position = location
      this.onChange()
      await this.pause()
    } else {
      await this.play(camera, location)
    }
  }

  clearZoom(): void {
    this.zoomRect = undefined
    this.magnify = false
    this.redraw()
    this.onChange()
  }

  private switchTo(camera: Camera, state: SourceState): number {
    this.run += 1
    this.camera = camera
    this.state = state
    this.onChange()
    return this.run
  }

  private async show(payload: Uint8Array, full: boolean): Promise<void> {
    const bitmap = await this.decoder.decode(payload)
    if (!bitmap) {
      return
    }
    this.shown?.close()
    this.shown = bitmap
    this.shownFull = full
    this.redraw()
  }

  redraw(): void {
    const { width, height } = this.canvas
    const context = this.context
    context.fillStyle = '#000'
    context.fillRect(0, 0, width, height)
    const bitmap = this.shown
    if (bitmap) {
      const rect = this.magnify && this.zoomRect
      if (rect) {
        context.drawImage(
          bitmap,
          rect.x * bitmap.width,
          rect.y * bitmap.height,
          rect.width * bitmap.width,
          rect.height * bitmap.height,
          0,
          0,
          width,
          height
        )
      } else {
        context.drawImage(bitmap, 0, 0, width, height)
      }
    }
    const outline = this.drawing?.rect ?? (!this.magnify ? this.zoomRect : undefined)
    if (outline) {
      context.strokeStyle = '#ffd166'
      context.lineWidth = 4
      context.setLineDash([16, 10])
      context.strokeRect(outline.x * width, outline.y * height, outline.width * width, outline.height * height)
      context.setLineDash([])
    }
    context.fillStyle = 'rgba(0, 0, 0, 0.55)'
    context.fillRect(16, 16, 360, 44)
    context.fillStyle = '#fff'
    context.font = 'bold 26px system-ui'
    const label = this.state === 'live' ? 'LIVE' : this.state === 'playing' ? 'PLAY' : 'PAUSE'
    const quality = this.shownFull ? 'FULL 1080p' : 'PROXY'
    context.fillText(`${this.camera?.label ?? ''}  ${label}  ${quality}${this.magnify ? '  ×ZOOM' : ''}`, 28, 48)
  }

  private point(event: PointerEvent): { x: number; y: number } {
    const box = this.canvas.getBoundingClientRect()
    return {
      x: Math.min(1, Math.max(0, (event.clientX - box.left) / box.width)),
      y: Math.min(1, Math.max(0, (event.clientY - box.top) / box.height))
    }
  }

  private startDrawing(event: PointerEvent): void {
    if (!this.zoomDrawing) {
      return
    }
    const { x, y } = this.point(event)
    this.drawing = { x, y, rect: { x, y, width: 0, height: 0 } }
    this.canvas.setPointerCapture(event.pointerId)
  }

  /// Keeps the rect 16:9, the output's shape, from the corner it started at.
  private continueDrawing(event: PointerEvent): void {
    if (!this.drawing) {
      return
    }
    const { x, y } = this.point(event)
    const width = Math.max(Math.abs(x - this.drawing.x), Math.abs(y - this.drawing.y))
    const left = Math.min(Math.max(x < this.drawing.x ? this.drawing.x - width : this.drawing.x, 0), 1 - width)
    const top = Math.min(Math.max(y < this.drawing.y ? this.drawing.y - width : this.drawing.y, 0), 1 - width)
    this.drawing.rect = { x: left, y: top, width: Math.min(width, 1), height: Math.min(width, 1) }
    this.redraw()
  }

  private finishDrawing(): void {
    const rect = this.drawing?.rect
    this.drawing = undefined
    if (rect && rect.width > 0.03) {
      this.zoomRect = rect
      this.magnify = true
      this.zoomDrawing = false
    }
    this.redraw()
    this.onChange()
  }
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, Math.max(0, ms)))
}

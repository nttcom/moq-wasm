import { type Camera, FRAME_MS, type Location, PROXY_TRACK } from './camera'
import { Decoder } from './decoder'
import type { Rect } from './sequence'

export type SourceState = 'live' | 'playing' | 'paused'
/// What the monitor shows: the proxy, the full frame being fetched, the
/// full frame, or the proxy because the full frame could not be fetched.
export type SourceQuality = 'proxy' | 'loading' | 'full' | 'failed'
/// A paused frame waits this long before its full frame is fetched, so
/// stepping through frames shows proxies without a fetch per keypress.
const FULL_FRAME_DELAY_MS = 120

/// The source monitor: plays one camera's proxy live, forward or in reverse
/// at a shuttle speed, and shows the full track's frame when paused. Each
/// camera keeps its own zoom rect, which magnifies that area.
export class SourcePlayer {
  private readonly context: CanvasRenderingContext2D
  private readonly decoder = new Decoder()
  /// Bumped on every mode switch, so a loop of the previous mode stops.
  private run = 0
  private shown: ImageBitmap | undefined
  private drawing: { x: number; y: number; rect: Rect } | undefined
  private fullTimer: number | undefined
  private readonly zoomRects = new Map<Camera, Rect>()
  camera: Camera | undefined
  position: Location | undefined
  state: SourceState = 'paused'
  /// Frames advanced per frame interval; negative plays in reverse.
  speed = 0
  quality: SourceQuality = 'proxy'
  magnify = false
  zoomDrawing = false
  /// Called when playback reaches the live edge and turns live.
  onLive: () => void = () => {}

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

  get zoomRect(): Rect | undefined {
    return this.camera && this.zoomRects.get(this.camera)
  }

  /// How far the shown frame is behind the camera's live edge, in ms.
  get delay(): number | undefined {
    const live = this.camera?.liveWallclock
    const wallclock = this.wallclock
    return live !== undefined && wallclock !== undefined ? Math.max(0, live - 1000 - wallclock) : undefined
  }

  async live(camera: Camera): Promise<void> {
    const run = this.switchTo(camera, 'live', 1)
    this.onLive()
    const subscription = await camera.session.subscribe(camera.namespace, PROXY_TRACK)
    for await (const object of subscription) {
      if (run !== this.run) {
        void subscription.close()
        return
      }
      this.position = { group: object.groupId, object: object.objectId }
      if (this.decoder.queued === 0) {
        void this.show(object.objectPayload, 'proxy')
      }
      this.onChange()
    }
  }

  /// Plays the proxy from `from` at `speed` frames per interval, a group per
  /// FETCH; forward it goes live at the newest group, in reverse it stops at
  /// the oldest. `until` loops back to `from` once passed.
  async play(camera: Camera, from: Location, speed = 1, until?: Location): Promise<void> {
    const run = this.switchTo(camera, 'playing', speed)
    let position: Location | undefined = from
    let next = performance.now()
    while (position && run === this.run) {
      if (speed > 0 && position.group === camera.groups.at(-1)?.group && !until) {
        void this.live(camera)
        return
      }
      const frames = await camera.proxyGroup(position.group)
      if (run !== this.run) {
        return
      }
      const following = speed > 0 ? camera.nextGroup(position.group) : camera.previousGroup(position.group)
      if (following !== undefined) {
        // Fetch the next group while this one plays, so playback does not stall at the boundary.
        void camera.proxyGroup(following)
      }
      const index = Number(position.object)
      if (frames[index]) {
        this.position = position
        void this.show(frames[index], 'proxy')
        this.onChange()
      }
      next += FRAME_MS
      await sleep(next - performance.now())
      if (until && position.group === until.group && position.object >= until.object) {
        position = from
        continue
      }
      position = await this.offset(camera, position, speed)
    }
    if (run === this.run && this.state === 'playing') {
      await this.pause()
    }
  }

  /// Stops on the frame shown and replaces it with the full track's.
  async pause(): Promise<void> {
    if (!this.camera || !this.position) {
      return
    }
    this.switchTo(this.camera, 'paused', 0)
    this.scheduleFull()
  }

  async toggle(): Promise<void> {
    if (this.state === 'paused' && this.camera && this.position) {
      await this.play(this.camera, this.position)
    } else {
      await this.pause()
    }
  }

  /// Moves `frames` frames, across groups, shows the proxy at once and the
  /// full frame once the moving stops.
  async step(frames: number): Promise<void> {
    const camera = this.camera
    if (!camera || !this.position) {
      return
    }
    const location = await this.offset(camera, this.position, frames)
    if (location) {
      await this.showPaused(camera, location)
    }
  }

  /// Shows `camera` at `wallclock`, keeping on playing if it was.
  async seek(camera: Camera, wallclock: number): Promise<void> {
    const location = camera.locationAt(wallclock)
    if (!location) {
      return
    }
    if (this.state === 'paused') {
      await this.showPaused(camera, location)
    } else {
      await this.play(camera, location, this.state === 'live' ? 1 : this.speed)
    }
  }

  /// Draws a new zoom rect on the next drag.
  startZoomDrawing(): void {
    this.zoomDrawing = true
    this.onChange()
  }

  cancelZoomDrawing(): boolean {
    if (!this.zoomDrawing) {
      return false
    }
    this.zoomDrawing = false
    this.drawing = undefined
    this.redraw()
    this.onChange()
    return true
  }

  clearZoom(): void {
    if (this.camera) {
      this.zoomRects.delete(this.camera)
    }
    this.magnify = false
    this.redraw()
    this.onChange()
  }

  /// The camera's own rect, so a rect drawn on one angle does not carry over.
  selectCamera(camera: Camera): void {
    if (camera !== this.camera) {
      this.magnify = this.magnify && this.zoomRects.has(camera)
    }
  }

  redraw(): void {
    const { width, height } = this.canvas
    const context = this.context
    context.fillStyle = '#000'
    context.fillRect(0, 0, width, height)
    const bitmap = this.shown
    const rect = this.zoomRect
    if (bitmap) {
      if (this.magnify && rect) {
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
    const outline = this.drawing?.rect ?? (!this.magnify ? rect : undefined)
    if (outline) {
      context.strokeStyle = '#ffd166'
      context.lineWidth = 4
      context.setLineDash([16, 10])
      context.strokeRect(outline.x * width, outline.y * height, outline.width * width, outline.height * height)
      context.setLineDash([])
      context.fillStyle = '#ffd166'
      context.font = 'bold 28px ui-monospace, monospace'
      context.fillText(`${(1 / outline.width).toFixed(1)}×`, outline.x * width + 8, outline.y * height + 32)
    }
  }

  /// Pauses on `location` of `camera`: the proxy at once, the full frame once still.
  async cue(camera: Camera, location: Location): Promise<void> {
    await this.showPaused(camera, location)
  }

  private async showPaused(camera: Camera, location: Location): Promise<void> {
    this.switchTo(camera, 'paused', 0)
    this.position = location
    const frames = await camera.proxyGroup(location.group)
    const frame = frames[Number(location.object)]
    if (frame) {
      await this.show(frame, 'proxy')
    }
    this.onChange()
    this.scheduleFull()
  }

  private scheduleFull(): void {
    window.clearTimeout(this.fullTimer)
    const run = this.run
    this.fullTimer = window.setTimeout(() => void this.showFull(run), FULL_FRAME_DELAY_MS)
  }

  private async showFull(run: number): Promise<void> {
    const camera = this.camera
    const position = this.position
    if (!camera || !position || run !== this.run) {
      return
    }
    this.quality = 'loading'
    this.onChange()
    const frame = await camera.fullFrame(position).catch(() => undefined)
    if (run !== this.run) {
      return
    }
    if (frame) {
      await this.show(frame, 'full')
    } else {
      this.quality = 'failed'
    }
    this.onChange()
  }

  /// The location `frames` frames from `location`, across groups; at the
  /// first or last cached frame when that lies beyond them.
  private async offset(camera: Camera, location: Location, frames: number): Promise<Location | undefined> {
    let { group } = location
    let object = Number(location.object) + frames
    for (;;) {
      if (object < 0) {
        const previous = camera.previousGroup(group)
        if (previous === undefined) {
          return frames < 0 && Number(location.object) === 0 && group === location.group
            ? undefined
            : { group, object: 0n }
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
      return { group, object: BigInt(Math.min(object, Math.max(length - 1, 0))) }
    }
  }

  private switchTo(camera: Camera, state: SourceState, speed: number): number {
    this.run += 1
    window.clearTimeout(this.fullTimer)
    this.selectCamera(camera)
    this.camera = camera
    this.state = state
    this.speed = speed
    this.onChange()
    return this.run
  }

  private async show(payload: Uint8Array, quality: SourceQuality): Promise<void> {
    const bitmap = await this.decoder.decode(payload)
    if (!bitmap) {
      return
    }
    this.shown?.close()
    this.shown = bitmap
    this.quality = quality
    this.redraw()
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
    const size = Math.min(1, Math.max(Math.abs(x - this.drawing.x), Math.abs(y - this.drawing.y)))
    const left = Math.min(Math.max(x < this.drawing.x ? this.drawing.x - size : this.drawing.x, 0), 1 - size)
    const top = Math.min(Math.max(y < this.drawing.y ? this.drawing.y - size : this.drawing.y, 0), 1 - size)
    this.drawing.rect = { x: left, y: top, width: size, height: size }
    this.redraw()
  }

  private finishDrawing(): void {
    const rect = this.drawing?.rect
    this.drawing = undefined
    if (rect && rect.width > 0.03 && this.camera) {
      this.zoomRects.set(this.camera, rect)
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

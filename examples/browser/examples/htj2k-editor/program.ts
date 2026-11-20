import { FRAME_MS } from './camera'
import type { DecoderPool } from './decoder'
import { type Graphics, OUTPUT_HEIGHT, OUTPUT_WIDTH, drawGraphics, drawSafeArea } from './graphics'
import { type Rect, type Segment, TRANSITION_FRAMES, WHOLE, segmentZoom } from './sequence'

/// One layer of an output frame: a source frame, its crop and its opacity.
type Layer = { payload: Uint8Array; crop: Rect; alpha: number }
/// An output frame: the layers drawn in order, then a white flash, and the
/// segment it belongs to.
type OutputFrame = { layers: Layer[]; flash: number; segment: number }
const LOOKAHEAD = 8

export type ProgramState = 'idle' | 'loading' | 'playing' | 'paused'

/// Plays the sequence from the proxies with its speeds, zooms, transitions
/// and graphics, as clip-export composites it from the full tracks. It can
/// pause and resume from any frame, and keeps the last frame on screen so
/// the graphics can be judged against the picture.
export class ProgramPlayer {
  private readonly context: CanvasRenderingContext2D
  private run = 0
  private frames: OutputFrame[] = []
  private index = 0
  private last: { frame: OutputFrame; bitmaps: (ImageBitmap | undefined)[] } | undefined
  state: ProgramState = 'idle'
  safeArea = false

  constructor(
    private readonly canvas: HTMLCanvasElement,
    private readonly decoders: DecoderPool,
    private readonly graphics: () => Graphics,
    /// Called with each frame shown: its index, the frame count, and the
    /// index of its segment, or `undefined` with no frame.
    private readonly onProgress: (index: number, total: number, segment: number | undefined) => void,
    /// Segment boundaries, in output frames, of the planned program.
    private readonly onPlan: (boundaries: number[], total: number) => void
  ) {
    this.context = canvas.getContext('2d')!
    this.redraw()
  }

  /// Plans the sequence and plays it from `fromFrame`.
  async play(segments: Segment[], fromFrame = 0): Promise<void> {
    const run = ++this.run
    this.state = 'loading'
    this.onProgress(0, 0, undefined)
    const sources = await Promise.all(segments.map((segment) => proxyFrames(segment)))
    if (run !== this.run) {
      return
    }
    this.frames = plan(segments, sources)
    const boundaries = this.frames.flatMap((frame, index) =>
      index > 0 && frame.segment !== this.frames[index - 1].segment ? [index] : []
    )
    this.onPlan(boundaries, this.frames.length)
    this.index = Math.min(fromFrame, Math.max(this.frames.length - 1, 0))
    await this.loop(run)
  }

  /// Pauses, or resumes where it paused.
  async toggle(segments: Segment[]): Promise<void> {
    if (this.state === 'playing' || this.state === 'loading') {
      this.run += 1
      this.state = 'paused'
      this.onProgress(this.index, this.frames.length, this.frames[this.index]?.segment)
      return
    }
    if (this.state === 'paused' && this.frames.length) {
      await this.loop(++this.run)
      return
    }
    await this.play(segments)
  }

  /// Plays from a fraction of the planned program.
  async seek(segments: Segment[], fraction: number): Promise<void> {
    const total = this.frames.length
    await this.play(segments, Math.round(fraction * Math.max(total - 1, 0)))
  }

  stop(): void {
    this.run += 1
    this.state = 'idle'
    this.onProgress(0, this.frames.length, undefined)
  }

  /// Draws the last frame shown, or black, with the graphics over it.
  redraw(): void {
    if (this.last) {
      this.draw(this.last.frame, this.last.bitmaps)
    } else {
      this.context.fillStyle = '#000'
      this.context.fillRect(0, 0, this.canvas.width, this.canvas.height)
      this.drawOverlay()
    }
  }

  private async loop(run: number): Promise<void> {
    const frames = this.frames
    const decoded = new Map<Uint8Array, Promise<ImageBitmap | undefined>>()
    const decode = (payload: Uint8Array) => {
      let bitmap = decoded.get(payload)
      if (!bitmap) {
        bitmap = this.decoders.decode(payload)
        decoded.set(payload, bitmap)
      }
      return bitmap
    }
    this.state = 'playing'
    let next = performance.now()
    for (; this.index < frames.length; this.index++) {
      for (const ahead of frames.slice(this.index, this.index + LOOKAHEAD)) {
        ahead.layers.forEach((layer) => void decode(layer.payload))
      }
      const frame = frames[this.index]
      const bitmaps = await Promise.all(frame.layers.map((layer) => decode(layer.payload)))
      if (run !== this.run) {
        return
      }
      this.last?.bitmaps.forEach((bitmap) => bitmap && !bitmaps.includes(bitmap) && bitmap.close())
      this.last = { frame, bitmaps }
      this.draw(frame, bitmaps)
      this.onProgress(this.index, frames.length, frame.segment)
      next += FRAME_MS
      await new Promise((resolve) => setTimeout(resolve, Math.max(0, next - performance.now())))
      // Drop the frames no later output frame shows; the shown one stays for redraws.
      const keep = new Set(
        frames
          .slice(this.index, this.index + 1 + LOOKAHEAD)
          .flatMap((ahead) => ahead.layers.map((layer) => layer.payload))
      )
      for (const payload of decoded.keys()) {
        if (!keep.has(payload)) {
          decoded.delete(payload)
        }
      }
    }
    this.index = Math.max(frames.length - 1, 0)
    this.state = 'paused'
    this.onProgress(this.index, frames.length, undefined)
  }

  private draw(frame: OutputFrame, bitmaps: (ImageBitmap | undefined)[]): void {
    const context = this.context
    const { width, height } = this.canvas
    context.globalAlpha = 1
    context.fillStyle = '#000'
    context.fillRect(0, 0, width, height)
    frame.layers.forEach((layer, index) => {
      const bitmap = bitmaps[index]
      if (!bitmap) {
        return
      }
      context.globalAlpha = layer.alpha
      const crop = layer.crop
      context.drawImage(
        bitmap,
        crop.x * bitmap.width,
        crop.y * bitmap.height,
        crop.width * bitmap.width,
        crop.height * bitmap.height,
        0,
        0,
        width,
        height
      )
    })
    if (frame.flash > 0) {
      context.globalAlpha = frame.flash
      context.fillStyle = '#fff'
      context.fillRect(0, 0, width, height)
    }
    context.globalAlpha = 1
    this.drawOverlay()
  }

  private drawOverlay(): void {
    const context = this.context
    context.save()
    context.scale(this.canvas.width / OUTPUT_WIDTH, this.canvas.height / OUTPUT_HEIGHT)
    drawGraphics(context, this.graphics())
    if (this.safeArea) {
      drawSafeArea(context)
    }
    context.restore()
  }
}

/// The proxy frames of a segment, in order, from its start through its end.
async function proxyFrames(segment: Segment): Promise<Uint8Array[]> {
  const frames: Uint8Array[] = []
  let group: bigint | undefined = segment.start.group
  while (group !== undefined && group <= segment.end.group) {
    const objects = await segment.camera.proxyGroup(group)
    objects.forEach((payload, object) => {
      const before = group === segment.start.group && BigInt(object) < segment.start.object
      const after = group === segment.end.group && BigInt(object) > segment.end.object
      if (payload && !before && !after) {
        frames.push(payload)
      }
    })
    group = segment.camera.nextGroup(group)
  }
  return frames
}

/// The output frames, as `clip-export`'s `render` lays them out: slow motion
/// repeats frames, a crossfade overlaps the segments and a flash fades
/// through white at the cut.
function plan(segments: Segment[], sources: Uint8Array[][]): OutputFrame[] {
  const lengths = segments.map((segment, index) => Math.ceil(sources[index].length / segment.speed))
  const transition = (index: number) => {
    const segment = segments[index]
    if (index === 0 || !segment) {
      return { crossfade: 0, flash: 0 }
    }
    const bound = Math.min(lengths[index - 1], lengths[index])
    const frames = TRANSITION_FRAMES[segment.transition]
    return {
      crossfade: segment.transition === 'crossfade' ? Math.min(frames, bound) : 0,
      flash: segment.transition === 'flash' ? Math.min(Math.floor(frames / 2), bound) : 0
    }
  }
  const output: OutputFrame[] = []
  let held: OutputFrame[] = []
  segments.forEach((segment, index) => {
    const length = lengths[index]
    if (length === 0) {
      return
    }
    const entering = transition(index)
    const leaving = transition(index + 1)
    const zoom = segmentZoom(segment)
    for (let frame = 0; frame < length; frame++) {
      const source = sources[index][Math.min(Math.floor(frame * segment.speed), sources[index].length - 1)]
      const progress = length > 1 ? frame / (length - 1) : 0
      const crop = zoom ? towards(zoom.from, zoom.to, progress) : WHOLE
      let flash = 0
      if (frame < entering.flash) {
        flash = 1 - (frame + 1) / (entering.flash + 1)
      }
      if (frame >= length - leaving.flash) {
        flash = (frame - (length - leaving.flash) + 1) / (leaving.flash + 1)
      }
      const current: OutputFrame = { layers: [{ payload: source, crop, alpha: 1 }], flash, segment: index }
      if (leaving.crossfade > 0 && frame >= length - leaving.crossfade) {
        held.push(current)
        continue
      }
      const previous = frame < entering.crossfade ? held.shift() : undefined
      if (previous) {
        const weight = (frame + 1) / (entering.crossfade + 1)
        output.push({
          layers: [...previous.layers, { ...current.layers[0], alpha: weight }],
          flash: current.flash,
          segment: index
        })
      } else {
        output.push(current)
      }
    }
    if (index === segments.length - 1) {
      output.push(...held)
      held = []
    }
  })
  return output
}

function towards(from: Rect, to: Rect, progress: number): Rect {
  const step = (a: number, b: number) => a + (b - a) * progress
  return {
    x: step(from.x, to.x),
    y: step(from.y, to.y),
    width: step(from.width, to.width),
    height: step(from.height, to.height)
  }
}

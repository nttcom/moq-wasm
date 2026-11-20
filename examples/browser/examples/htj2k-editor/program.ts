import { FRAME_MS } from './camera'
import type { DecoderPool } from './decoder'
import { type Graphics, OUTPUT_HEIGHT, OUTPUT_WIDTH, drawGraphics } from './graphics'
import { type Rect, type Segment, TRANSITION_FRAMES, WHOLE, segmentZoom } from './sequence'

/// One layer of an output frame: a source frame, its crop and its opacity.
type Layer = { payload: Uint8Array; crop: Rect; alpha: number }
/// An output frame: the layers drawn in order, then a white flash.
type OutputFrame = { layers: Layer[]; flash: number }
const LOOKAHEAD = 8

/// Plays the sequence from the proxies with its speeds, zooms, transitions
/// and graphics, as clip-export composites it from the full tracks.
export class ProgramPlayer {
  private readonly context: CanvasRenderingContext2D
  private run = 0
  playing = false

  constructor(
    private readonly canvas: HTMLCanvasElement,
    private readonly decoders: DecoderPool,
    private readonly graphics: () => Graphics,
    private readonly onProgress: (text: string) => void
  ) {
    this.context = canvas.getContext('2d')!
    this.clear()
  }

  stop(): void {
    this.run += 1
    this.playing = false
  }

  async play(segments: Segment[]): Promise<void> {
    const run = ++this.run
    this.playing = true
    this.onProgress('読み込み中…')
    const sources = await Promise.all(segments.map((segment) => proxyFrames(segment)))
    if (run !== this.run) {
      return
    }
    const frames = plan(segments, sources)
    const decoded = new Map<Uint8Array, Promise<ImageBitmap | undefined>>()
    const decode = (payload: Uint8Array) => {
      let bitmap = decoded.get(payload)
      if (!bitmap) {
        bitmap = this.decoders.decode(payload)
        decoded.set(payload, bitmap)
      }
      return bitmap
    }
    let next = performance.now()
    for (let index = 0; index < frames.length; index++) {
      for (const ahead of frames.slice(index, index + LOOKAHEAD)) {
        ahead.layers.forEach((layer) => void decode(layer.payload))
      }
      const frame = frames[index]
      const bitmaps = await Promise.all(frame.layers.map((layer) => decode(layer.payload)))
      if (run !== this.run) {
        return
      }
      this.draw(frame, bitmaps)
      this.onProgress(`${(index / 30).toFixed(1)} / ${(frames.length / 30).toFixed(1)} 秒`)
      next += FRAME_MS
      await new Promise((resolve) => setTimeout(resolve, Math.max(0, next - performance.now())))
      // Free the frames no later output frame shows.
      const keep = new Set(
        frames.slice(index + 1, index + 1 + LOOKAHEAD).flatMap((ahead) => ahead.layers.map((layer) => layer.payload))
      )
      for (const [payload, bitmap] of decoded) {
        if (!keep.has(payload) && !frames[index].layers.some((layer) => layer.payload === payload)) {
          decoded.delete(payload)
          void bitmap.then((done) => done?.close())
        }
      }
    }
    this.playing = false
    this.onProgress('再生終了')
  }

  /// Draws only the graphics, over black, while nothing plays.
  clear(): void {
    const context = this.context
    context.fillStyle = '#000'
    context.fillRect(0, 0, this.canvas.width, this.canvas.height)
    this.drawGraphics()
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
    this.drawGraphics()
  }

  private drawGraphics(): void {
    const context = this.context
    context.save()
    context.scale(this.canvas.width / OUTPUT_WIDTH, this.canvas.height / OUTPUT_HEIGHT)
    drawGraphics(context, this.graphics())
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
      const current: OutputFrame = { layers: [{ payload: source, crop, alpha: 1 }], flash }
      if (leaving.crossfade > 0 && frame >= length - leaving.crossfade) {
        held.push(current)
        continue
      }
      const previous = frame < entering.crossfade ? held.shift() : undefined
      if (previous) {
        const weight = (frame + 1) / (entering.crossfade + 1)
        output.push({ layers: [...previous.layers, { ...current.layers[0], alpha: weight }], flash: current.flash })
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

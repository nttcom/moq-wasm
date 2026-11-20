/// The broadcast graphics drawn over the highlight, on the 1920x1080 output.
export type Graphics = {
  scoreBug: { enabled: boolean; home: string; away: string; homeScore: string; awayScore: string; clock: string }
  replay: { enabled: boolean }
  lowerThird: { enabled: boolean; title: string; subtitle: string }
}

export const OUTPUT_WIDTH = 1920
export const OUTPUT_HEIGHT = 1080

/// Where each graphic is drawn; the export sends only these areas. `x` is
/// even so the graphic's chroma pairs line up with the picture's.
const AREAS = {
  scoreBug: { x: 64, y: 48, width: 560, height: 72 },
  replay: { x: 1656, y: 48, width: 200, height: 64 },
  lowerThird: { x: 120, y: 860, width: 1100, height: 136 }
} as const

export function defaultGraphics(): Graphics {
  return {
    scoreBug: { enabled: true, home: 'TOKYO', away: 'OSAKA', homeScore: '2', awayScore: '1', clock: "67'" },
    replay: { enabled: true },
    lowerThird: { enabled: false, title: 'GOAL!', subtitle: '#10 Yamada — 67 min' }
  }
}

/// Draws the enabled graphics onto a context of the output's size.
export function drawGraphics(context: CanvasRenderingContext2D, graphics: Graphics): void {
  context.save()
  if (graphics.scoreBug.enabled) {
    const { x, y, width, height } = AREAS.scoreBug
    const bug = graphics.scoreBug
    context.fillStyle = 'rgba(10, 18, 32, 0.88)'
    roundRect(context, x, y, width, height, 10)
    context.fillStyle = '#e63946'
    context.fillRect(x + 150, y + 10, 6, height - 20)
    context.fillStyle = '#457b9d'
    context.fillRect(x + 404, y + 10, 6, height - 20)
    context.fillStyle = '#ffffff'
    context.font = 'bold 34px system-ui, sans-serif'
    context.textBaseline = 'middle'
    context.textAlign = 'right'
    context.fillText(bug.home, x + 140, y + height / 2)
    context.textAlign = 'left'
    context.fillText(bug.away, x + 420, y + height / 2)
    context.textAlign = 'center'
    context.font = 'bold 40px system-ui, sans-serif'
    context.fillText(`${bug.homeScore} - ${bug.awayScore}`, x + 280, y + height / 2)
    context.font = '24px ui-monospace, monospace'
    context.fillStyle = '#ffd166'
    context.fillText(bug.clock, x + 520, y + height / 2)
  }
  if (graphics.replay.enabled) {
    const { x, y, width, height } = AREAS.replay
    context.fillStyle = 'rgba(230, 57, 70, 0.92)'
    roundRect(context, x, y, width, height, 32)
    context.fillStyle = '#ffffff'
    context.font = 'bold italic 34px system-ui, sans-serif'
    context.textAlign = 'center'
    context.textBaseline = 'middle'
    context.fillText('REPLAY', x + width / 2, y + height / 2)
  }
  if (graphics.lowerThird.enabled) {
    const { x, y, width, height } = AREAS.lowerThird
    const third = graphics.lowerThird
    const gradient = context.createLinearGradient(x, 0, x + width, 0)
    gradient.addColorStop(0, 'rgba(230, 57, 70, 0.95)')
    gradient.addColorStop(1, 'rgba(230, 57, 70, 0)')
    context.fillStyle = gradient
    context.fillRect(x, y, width, 76)
    context.fillStyle = 'rgba(10, 18, 32, 0.85)'
    context.fillRect(x, y + 76, width * 0.7, 60)
    context.fillStyle = '#ffffff'
    context.textAlign = 'left'
    context.textBaseline = 'middle'
    context.font = 'bold 54px system-ui, sans-serif'
    context.fillText(third.title, x + 28, y + 40)
    context.font = '30px system-ui, sans-serif'
    context.fillText(third.subtitle, x + 28, y + 106)
  }
  context.restore()
}

/// The enabled graphics as the export's overlays: each area's straight-alpha
/// RGBA in Base64.
export function graphicsOverlays(
  graphics: Graphics
): { x: number; y: number; width: number; height: number; rgba: string }[] {
  const canvas = new OffscreenCanvas(OUTPUT_WIDTH, OUTPUT_HEIGHT)
  const context = canvas.getContext('2d', { willReadFrequently: true })!
  drawGraphics(context as unknown as CanvasRenderingContext2D, graphics)
  const enabled = (Object.keys(AREAS) as (keyof typeof AREAS)[]).filter((name) => graphics[name].enabled)
  return enabled.map((name) => {
    const { x, y, width, height } = AREAS[name]
    const pixels = context.getImageData(x, y, width, height).data
    return { x, y, width, height, rgba: toBase64(pixels) }
  })
}

function roundRect(
  context: CanvasRenderingContext2D,
  x: number,
  y: number,
  width: number,
  height: number,
  radius: number
): void {
  context.beginPath()
  context.roundRect(x, y, width, height, radius)
  context.fill()
}

function toBase64(bytes: Uint8ClampedArray): string {
  let binary = ''
  const chunk = 0x8000
  for (let index = 0; index < bytes.length; index += chunk) {
    binary += String.fromCharCode(...bytes.subarray(index, index + chunk))
  }
  return btoa(binary)
}

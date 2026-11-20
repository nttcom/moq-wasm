/// The broadcast graphics drawn over the highlight, on the 1920x1080 output.
export type Graphics = {
  scoreBug: { enabled: boolean; home: string; away: string; homeScore: number; awayScore: number; clock: string }
  replay: { enabled: boolean }
  lowerThird: { enabled: boolean; title: string; subtitle: string }
}

export const OUTPUT_WIDTH = 1920
export const OUTPUT_HEIGHT = 1080
/// Title safe: the inner 90% of the picture.
export const SAFE_MARGIN = { x: OUTPUT_WIDTH * 0.05, y: OUTPUT_HEIGHT * 0.05 }
const LOWER_THIRD_PRESETS = ['GOAL!', 'SAVE!', 'CHANCE', 'VAR CHECK', 'YELLOW CARD', 'RED CARD', 'FULL TIME']

/// Where each graphic is drawn, inside title safe; the export sends only
/// these areas. `x` is even so the graphic's chroma pairs line up with the
/// picture's.
const AREAS = {
  scoreBug: { x: 96, y: 54, width: 680, height: 72 },
  replay: { x: 1624, y: 54, width: 200, height: 64 },
  lowerThird: { x: 96, y: 890, width: 1100, height: 136 }
} as const

export function defaultGraphics(): Graphics {
  return {
    scoreBug: { enabled: true, home: 'TOKYO', away: 'OSAKA', homeScore: 2, awayScore: 1, clock: "67'" },
    replay: { enabled: true },
    lowerThird: { enabled: false, title: 'GOAL!', subtitle: '#10 Yamada — 67 min' }
  }
}

/// Draws the enabled graphics onto a context of the output's size. Every
/// text has a width it is squeezed into, so a long name stays in its box.
export function drawGraphics(context: CanvasRenderingContext2D, graphics: Graphics): void {
  context.save()
  context.textBaseline = 'middle'
  if (graphics.scoreBug.enabled) {
    const { x, y, width, height } = AREAS.scoreBug
    const bug = graphics.scoreBug
    const middle = y + height / 2
    context.fillStyle = 'rgba(10, 18, 32, 0.9)'
    roundRect(context, x, y, 560, height, 10)
    context.fillStyle = 'rgba(255, 209, 102, 0.95)'
    roundRect(context, x + 572, y, width - 572, height, 10)
    context.fillStyle = '#e63946'
    context.fillRect(x + 196, y + 12, 6, height - 24)
    context.fillStyle = '#457b9d'
    context.fillRect(x + 358, y + 12, 6, height - 24)
    context.fillStyle = '#ffffff'
    context.font = 'bold 34px system-ui, sans-serif'
    context.textAlign = 'right'
    context.fillText(bug.home, x + 184, middle, 168)
    context.textAlign = 'left'
    context.fillText(bug.away, x + 376, middle, 168)
    context.textAlign = 'center'
    context.font = 'bold 40px system-ui, sans-serif'
    context.fillText(`${bug.homeScore} - ${bug.awayScore}`, x + 280, middle, 140)
    context.font = 'bold 30px ui-monospace, monospace'
    context.fillStyle = '#10141c'
    context.fillText(bug.clock, x + 572 + (width - 572) / 2, middle, width - 584)
  }
  if (graphics.replay.enabled) {
    const { x, y, width, height } = AREAS.replay
    context.fillStyle = 'rgba(230, 57, 70, 0.92)'
    roundRect(context, x, y, width, height, 32)
    context.fillStyle = '#ffffff'
    context.font = 'bold italic 34px system-ui, sans-serif'
    context.textAlign = 'center'
    context.fillText('REPLAY', x + width / 2, y + height / 2, width - 24)
  }
  if (graphics.lowerThird.enabled) {
    const { x, y, width } = AREAS.lowerThird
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
    context.font = 'bold 54px system-ui, sans-serif'
    context.fillText(third.title, x + 28, y + 40, width - 56)
    context.font = '30px system-ui, sans-serif'
    context.fillText(third.subtitle, x + 28, y + 106, width * 0.7 - 56)
  }
  context.restore()
}

/// The title-safe frame, for the preview only.
export function drawSafeArea(context: CanvasRenderingContext2D): void {
  context.save()
  context.strokeStyle = 'rgba(255, 255, 255, 0.55)'
  context.setLineDash([12, 8])
  context.lineWidth = 2
  context.strokeRect(SAFE_MARGIN.x, SAFE_MARGIN.y, OUTPUT_WIDTH - 2 * SAFE_MARGIN.x, OUTPUT_HEIGHT - 2 * SAFE_MARGIN.y)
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

/// The form editing the graphics: a section per graphic, its fields dimmed
/// while it is off, score steppers and lower-third presets.
export function renderGraphicsForm(form: HTMLElement, graphics: Graphics, onChange: () => void): void {
  form.replaceChildren()
  const rerender = () => {
    renderGraphicsForm(form, graphics, onChange)
    onChange()
  }
  const section = (title: string, enabled: boolean, toggle: (on: boolean) => void) => {
    const element = document.createElement('div')
    element.className = `graphics-section${enabled ? '' : ' off'}`
    const head = document.createElement('label')
    head.className = 'section-head'
    const check = document.createElement('input')
    check.type = 'checkbox'
    check.checked = enabled
    check.addEventListener('change', () => {
      toggle(check.checked)
      rerender()
    })
    head.append(check, title)
    element.append(head)
    form.append(element)
    return element
  }
  const input = (value: string, set: (value: string) => void, size: number) => {
    const element = document.createElement('input')
    element.value = value
    element.size = size
    element.addEventListener('input', () => {
      set(element.value)
      onChange()
    })
    element.addEventListener('keydown', (event) => {
      if (event.key === 'Enter' || event.key === 'Escape') {
        element.blur()
      }
    })
    return element
  }
  const text = (parent: HTMLElement, label: string, value: string, set: (value: string) => void, size = 18) => {
    const name = document.createElement('span')
    name.textContent = label
    parent.append(name, input(value, set, size))
  }
  const button = (parent: HTMLElement, label: string, onClick: () => void) => {
    const element = document.createElement('button')
    element.className = 'btn'
    element.textContent = label
    element.addEventListener('click', () => {
      onClick()
      rerender()
    })
    parent.append(element)
  }
  const scoreValue = (value: number) => {
    const element = document.createElement('span')
    element.className = 'score-value'
    element.textContent = String(value)
    return element
  }

  const bug = graphics.scoreBug
  const score = section('スコア', bug.enabled, (on) => (bug.enabled = on))
  const row = document.createElement('div')
  row.className = 'score-row'
  row.append(input(bug.home, (value) => (bug.home = value), 8))
  button(row, '−', () => (bug.homeScore = Math.max(0, bug.homeScore - 1)))
  row.append(scoreValue(bug.homeScore))
  button(row, '+', () => (bug.homeScore += 1))
  row.append(document.createTextNode(' – '))
  button(row, '−', () => (bug.awayScore = Math.max(0, bug.awayScore - 1)))
  row.append(scoreValue(bug.awayScore))
  button(row, '+', () => (bug.awayScore += 1))
  row.append(input(bug.away, (value) => (bug.away = value), 8))
  score.append(row)
  text(score, '時間', bug.clock, (value) => (bug.clock = value), 6)

  section('REPLAY バッジ', graphics.replay.enabled, (on) => (graphics.replay.enabled = on))

  const third = graphics.lowerThird
  const lower = section('テロップ', third.enabled, (on) => (third.enabled = on))
  const presets = document.createElement('div')
  presets.className = 'presets'
  for (const preset of LOWER_THIRD_PRESETS) {
    button(presets, preset, () => {
      third.title = preset
      third.enabled = true
    })
  }
  lower.append(presets)
  text(lower, '見出し', third.title, (value) => (third.title = value))
  text(lower, '補足', third.subtitle, (value) => (third.subtitle = value), 28)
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

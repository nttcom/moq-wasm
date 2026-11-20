import { MoqSession } from 'moq-wasm'
import { LivePlayer } from 'moq-wasm/media'
import 'moq-wasm/media/player.css'
import { element, getErrorMessage } from '../../utils/page'
import { Camera, PROXY_TRACK } from './camera'
import { Decoder, DecoderPool } from './decoder'
import { type Graphics, defaultGraphics, graphicsOverlays } from './graphics'
import { ProgramPlayer } from './program'
import { SequencePanel, programSegment } from './sequence'
import { SourcePlayer } from './source'
import { TimelineView } from './timeline'

const EXPORT_POLL_MS = 500
const JUMP_MS = 5000

const KEYS: [string, string][] = [
  ['Space', '再生 / 一時停止（一時停止で full 1080p を表示）'],
  ['J / K / L', '5 秒戻って再生 / 一時停止 / 再生'],
  ['← / →', '1 フレーム戻る / 進む'],
  ['⇧← / ⇧→', '1 秒戻る / 進む'],
  ['⇧L', 'ライブに戻る'],
  ['I / O', 'IN / OUT（壁時計の時刻で記録するので、別アングルにも使える）'],
  ['1〜9', 'カメラを切り替える（同じ時刻のまま）'],
  ['Enter', 'IN〜OUT を今のカメラでシーケンスに追加'],
  ['Z', '拡大範囲をドラッグで指定 / 拡大表示の切り替え'],
  ['Esc', '拡大範囲を消す'],
  ['S', '選んだ区間の速度を 1x → 0.5x → 0.25x と切り替える'],
  ['T', '選んだ区間のつなぎを カット → クロスフェード → フラッシュ と切り替える'],
  ['Delete', '選んだ区間を消す'],
  ['P', 'プログラムをプレビュー'],
  ['E', '書き出し'],
  ['+ / −', 'タイムラインを拡大 / 縮小'],
  ['?', 'このキー操作の一覧']
]

let session: MoqSession | undefined
let cameras: Camera[] = []
let markIn: number | undefined
let markOut: number | undefined
const graphics: Graphics = defaultGraphics()

const decoders = new DecoderPool(4)
const source = new SourcePlayer(element<HTMLCanvasElement>('source'), () => renderState())
const sequence = new SequencePanel(element('sequence'), () => renderState())
const program = new ProgramPlayer(
  element<HTMLCanvasElement>('program'),
  decoders,
  () => graphics,
  (text) => (element('programInfo').textContent = text)
)
const timeline = new TimelineView(element<HTMLCanvasElement>('timeline'), decoders, (camera, wallclock) => {
  void source.seek(camera, wallclock)
})
const clipPlayer = new LivePlayer({
  container: element<HTMLDivElement>('clipStage'),
  callbacks: { onStateChange: () => {}, onLiveFrame: () => {}, onLog: () => {} }
})

element<HTMLButtonElement>('startBtn').addEventListener('click', () => void connect())
element<HTMLButtonElement>('liveBtn').addEventListener('click', () => goLive())
element<HTMLButtonElement>('backBtn').addEventListener('click', () => void jump(-JUMP_MS, true))
element<HTMLButtonElement>('playBtn').addEventListener('click', () => void source.toggle())
element<HTMLButtonElement>('zoomBtn').addEventListener('click', () => toggleZoom())
element<HTMLButtonElement>('inBtn').addEventListener('click', () => mark('in'))
element<HTMLButtonElement>('outBtn').addEventListener('click', () => mark('out'))
element<HTMLButtonElement>('addBtn').addEventListener('click', () => addSegment())
element<HTMLButtonElement>('previewBtn').addEventListener('click', () => void preview())
element<HTMLButtonElement>('exportBtn').addEventListener('click', () => void exportProgram())
element<HTMLButtonElement>('helpBtn').addEventListener('click', () => element<HTMLDialogElement>('help').showModal())
element('keys').replaceChildren(
  ...KEYS.map(([key, action]) => {
    const row = document.createElement('tr')
    const keyCell = document.createElement('td')
    const kbd = document.createElement('kbd')
    kbd.textContent = key
    keyCell.append(kbd)
    const actionCell = document.createElement('td')
    actionCell.textContent = action
    row.append(keyCell, actionCell)
    return row
  })
)
renderGraphicsForm()
sequence.render()
document.addEventListener('keydown', (event) => onKey(event))

async function connect(): Promise<void> {
  element('status').textContent = '接続中…'
  try {
    session = await MoqSession.connect(element<HTMLInputElement>('url').value.trim())
    element('status').textContent = '接続しました'
    const paths = element<HTMLInputElement>('namespaces')
      .value.split(',')
      .map((text) => text.trim())
      .filter(Boolean)
    cameras = paths.map((path, index) => new Camera(session!, path, index))
    timeline.setCameras(cameras)
    for (const camera of cameras) {
      camera.onTimeline = () => renderState()
      void camera.followTimeline().catch((error) => console.warn(camera.path, getErrorMessage(error)))
      addTile(camera)
    }
    if (cameras[0]) {
      void source.live(cameras[0])
    }
  } catch (error) {
    element('status').textContent = getErrorMessage(error)
  }
}

function addTile(camera: Camera): void {
  const tile = document.createElement('figure')
  tile.className = 'tile'
  tile.dataset.path = camera.path
  const canvas = document.createElement('canvas')
  canvas.width = 480
  canvas.height = 270
  const caption = document.createElement('figcaption')
  caption.textContent = `${camera.index + 1}  ${camera.label} · ${camera.path}`
  tile.append(canvas, caption)
  element('tiles').append(tile)
  tile.addEventListener('click', () => void selectCamera(camera))
  const decoder = new Decoder()
  const context = canvas.getContext('2d')!
  void (async () => {
    for await (const object of await camera.session.subscribe(camera.namespace, PROXY_TRACK)) {
      if (decoder.queued > 0) {
        continue
      }
      void decoder.decode(object.objectPayload).then((bitmap) => {
        if (bitmap) {
          context.drawImage(bitmap, 0, 0, canvas.width, canvas.height)
          bitmap.close()
        }
      })
    }
  })().catch((error) => (caption.textContent = getErrorMessage(error)))
}

/// Switches the source monitor to `camera` at the same moment.
async function selectCamera(camera: Camera): Promise<void> {
  const wallclock = source.wallclock
  if (source.state === 'live' || wallclock === undefined) {
    await source.live(camera)
  } else {
    await source.seek(camera, wallclock)
  }
}

function goLive(): void {
  if (source.camera) {
    void source.live(source.camera)
    timeline.followLive()
  }
}

async function jump(ms: number, play: boolean): Promise<void> {
  const wallclock = source.wallclock
  if (!source.camera || wallclock === undefined) {
    return
  }
  const location = source.camera.locationAt(wallclock + ms)
  if (!location) {
    return
  }
  if (play) {
    await source.play(source.camera, location)
  } else {
    await source.seek(source.camera, wallclock + ms)
  }
}

function toggleZoom(): void {
  if (source.zoomRect && !source.zoomDrawing) {
    source.magnify = !source.magnify
  } else {
    source.zoomDrawing = !source.zoomDrawing
  }
  source.redraw()
  renderState()
}

function mark(edge: 'in' | 'out'): void {
  const wallclock = source.wallclock
  if (wallclock === undefined) {
    return
  }
  if (edge === 'in') {
    markIn = wallclock
  } else {
    markOut = wallclock
  }
  renderState()
}

/// Adds IN to OUT of the camera on the source monitor, so marking once and
/// switching angles adds the same moment from each camera.
function addSegment(): void {
  const camera = source.camera
  if (!camera || markIn === undefined || markOut === undefined || markOut <= markIn) {
    element('range').textContent = 'IN と OUT を指定してください'
    return
  }
  const start = camera.locationAt(markIn)
  const end = camera.locationAt(markOut)
  if (!start || !end) {
    return
  }
  sequence.add({
    camera,
    start,
    end,
    from: markIn,
    to: markOut,
    speed: 1,
    zoomMode: source.zoomRect ? 'push' : 'none',
    zoomRect: source.zoomRect,
    transition: sequence.segments.length === 0 ? 'cut' : 'crossfade'
  })
}

async function preview(): Promise<void> {
  if (program.playing) {
    program.stop()
    program.clear()
    return
  }
  if (sequence.segments.length > 0) {
    await program.play(sequence.segments)
  }
}

async function exportProgram(): Promise<void> {
  const status = element('exportStatus')
  if (!session || sequence.segments.length === 0) {
    status.textContent = 'シーケンスが空です'
    return
  }
  const base = element<HTMLInputElement>('exportUrl').value.trim()
  const body = {
    segments: sequence.segments.map((segment, index) => programSegment(segment, index === 0)),
    overlays: graphicsOverlays(graphics)
  }
  status.textContent = '送信中…'
  try {
    const response = await fetch(`${base}/clips`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(body)
    })
    if (!response.ok) {
      status.textContent = `書き出しに失敗しました: ${response.status}`
      return
    }
    const clip = (await response.json()) as { id: number; namespace: string }
    element('clipLabel').textContent = clip.namespace
    let started = false
    for (;;) {
      const state = (await (await fetch(`${base}/clips/${clip.id}`)).json()) as { state: string; error?: string }
      status.textContent = state.error ? `${state.state}: ${state.error}` : state.state
      if (state.state === 'ready' && !started) {
        started = true
        await clipPlayer.start(session, clip.namespace.split('/'))
      }
      if (!['exporting', 'ready', 'playing'].includes(state.state)) {
        return
      }
      await new Promise((resolve) => setTimeout(resolve, EXPORT_POLL_MS))
    }
  } catch (error) {
    status.textContent = getErrorMessage(error)
  }
}

function onKey(event: KeyboardEvent): void {
  const target = event.target as HTMLElement
  if (target.closest('input, select, textarea')) {
    return
  }
  const segment = sequence.selected
  const handled = (() => {
    switch (event.key) {
      case ' ':
        void source.toggle()
        return true
      case 'j':
      case 'J':
        void jump(-JUMP_MS, true)
        return true
      case 'k':
      case 'K':
        void source.pause()
        return true
      case 'l':
        if (source.camera && source.position) {
          void source.play(source.camera, source.position)
        }
        return true
      case 'L':
        goLive()
        return true
      case 'ArrowLeft':
        void (event.shiftKey ? jump(-1000, false) : source.step(-1))
        return true
      case 'ArrowRight':
        void (event.shiftKey ? jump(1000, false) : source.step(1))
        return true
      case 'i':
      case 'I':
        mark('in')
        return true
      case 'o':
      case 'O':
        mark('out')
        return true
      case 'Enter':
        addSegment()
        return true
      case 'z':
      case 'Z':
        toggleZoom()
        return true
      case 'Escape':
        source.clearZoom()
        return true
      case 's':
      case 'S':
        if (segment) {
          segment.speed = segment.speed === 1 ? 0.5 : segment.speed === 0.5 ? 0.25 : 1
          sequence.render()
        }
        return true
      case 't':
      case 'T':
        if (segment && segment !== sequence.segments[0]) {
          segment.transition =
            segment.transition === 'cut' ? 'crossfade' : segment.transition === 'crossfade' ? 'flash' : 'cut'
          sequence.render()
        }
        return true
      case 'Delete':
      case 'Backspace':
        sequence.removeSelected()
        return true
      case 'p':
      case 'P':
        void preview()
        return true
      case 'e':
      case 'E':
        void exportProgram()
        return true
      case '+':
      case '=':
        timeline.zoom(1.25)
        return true
      case '-':
        timeline.zoom(0.8)
        return true
      case '?':
        element<HTMLDialogElement>('help').showModal()
        return true
    }
    const digit = Number(event.key)
    if (Number.isInteger(digit) && digit >= 1 && cameras[digit - 1]) {
      void selectCamera(cameras[digit - 1])
      return true
    }
    return false
  })()
  if (handled) {
    event.preventDefault()
  }
}

function renderState(): void {
  const camera = source.camera
  const wallclock = source.wallclock
  for (const tile of element('tiles').children) {
    tile.classList.toggle('selected', (tile as HTMLElement).dataset.path === camera?.path)
  }
  timeline.selected = camera
  if (wallclock !== undefined && source.state !== 'live') {
    timeline.reveal(wallclock)
  }
  timeline.setMarks({
    playhead: wallclock,
    in: markIn,
    out: markOut,
    segments: sequence.segments.map((segment) => ({
      camera: segment.camera,
      from: segment.from,
      to: segment.to,
      selected: segment === sequence.selected
    }))
  })
  const time = (value: number | undefined) => (value === undefined ? '--:--:--' : new Date(value).toLocaleTimeString())
  element('sourceInfo').textContent =
    `${camera?.label ?? ''} ${time(wallclock)}  g${source.position?.group ?? '-'}:${source.position?.object ?? '-'}` +
    (source.zoomDrawing ? '  拡大範囲をドラッグ' : '')
  const length = markIn !== undefined && markOut !== undefined ? ((markOut - markIn) / 1000).toFixed(1) : '-'
  element('range').textContent = `IN ${time(markIn)}  OUT ${time(markOut)}  (${length}s)`
}

function renderGraphicsForm(): void {
  const form = element('graphics')
  const field = (label: string, input: HTMLInputElement) => {
    const name = document.createElement('span')
    name.textContent = label
    form.append(name, input)
  }
  const text = (label: string, get: () => string, set: (value: string) => void) => {
    const input = document.createElement('input')
    input.value = get()
    input.addEventListener('input', () => {
      set(input.value)
      redrawProgram()
    })
    field(label, input)
  }
  const check = (label: string, get: () => boolean, set: (value: boolean) => void) => {
    const input = document.createElement('input')
    input.type = 'checkbox'
    input.checked = get()
    input.addEventListener('change', () => {
      set(input.checked)
      redrawProgram()
    })
    field(label, input)
  }
  const bug = graphics.scoreBug
  check(
    'スコア表示',
    () => bug.enabled,
    (value) => (bug.enabled = value)
  )
  text(
    'ホーム',
    () => bug.home,
    (value) => (bug.home = value)
  )
  text(
    'アウェイ',
    () => bug.away,
    (value) => (bug.away = value)
  )
  text(
    'スコア (H)',
    () => bug.homeScore,
    (value) => (bug.homeScore = value)
  )
  text(
    'スコア (A)',
    () => bug.awayScore,
    (value) => (bug.awayScore = value)
  )
  text(
    '時間',
    () => bug.clock,
    (value) => (bug.clock = value)
  )
  check(
    'REPLAY バッジ',
    () => graphics.replay.enabled,
    (value) => (graphics.replay.enabled = value)
  )
  const third = graphics.lowerThird
  check(
    'テロップ',
    () => third.enabled,
    (value) => (third.enabled = value)
  )
  text(
    '見出し',
    () => third.title,
    (value) => (third.title = value)
  )
  text(
    '補足',
    () => third.subtitle,
    (value) => (third.subtitle = value)
  )
}

function redrawProgram(): void {
  if (!program.playing) {
    program.clear()
  }
}

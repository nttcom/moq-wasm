import { MoqSession } from 'moq-wasm'
import { LivePlayer } from 'moq-wasm/media'
import 'moq-wasm/media/player.css'
import { element, getErrorMessage } from '../../utils/page'
import { Camera, PROXY_TRACK } from './camera'
import { Decoder, DecoderPool } from './decoder'
import { type Graphics, defaultGraphics, graphicsOverlays, renderGraphicsForm } from './graphics'
import { ProgramPlayer } from './program'
import { type Segment, SequencePanel, TRANSITION_FRAMES, lengths, programSegment } from './sequence'
import { SourcePlayer } from './source'
import { duration, timecode } from './timecode'
import { TimelineView } from './timeline'

const EXPORT_POLL_MS = 500
/// Consecutive failed polls before the export is reported lost.
const EXPORT_POLL_FAILURES = 10
const PREROLL_MS = 5000
const SHUTTLE_SPEEDS = [1, 2, 4]
/// A camera that sent no proxy frame for this long shows SIGNAL LOST.
const SIGNAL_TIMEOUT_MS = 3000
const TOAST_MS = 3500

const KEYS: [string, string][] = [
  ['Space', '再生 / 一時停止（一時停止で full 1080p を表示）'],
  ['⇧Space', 'IN〜OUT をループ試写'],
  ['J / K / L', '逆再生 / 停止 / 再生（J・L は連打で 2x・4x）'],
  ['B', '5 秒戻って再生'],
  ['← / →', '1 フレーム戻る / 進む'],
  ['⇧← / ⇧→', '1 秒戻る / 進む'],
  ['⇧L', 'ライブに戻る'],
  ['I / O', 'IN / OUT（壁時計の時刻で記録するので、別アングルにも使える）'],
  ['⇧I / ⇧O', 'IN / OUT へ移動'],
  ['X', 'IN / OUT を消す'],
  ['1〜9', 'カメラを切り替える（同じ時刻のまま）'],
  ['Enter', 'IN〜OUT を今のカメラでシーケンスに追加'],
  ['U', '選んだ区間の範囲を IN〜OUT で置き換える'],
  ['↑ / ↓', '区間を選ぶ（ソースもその区間へ移動）'],
  ['⇧↑ / ⇧↓', '区間を並べ替える'],
  ['S / T', '選んだ区間の速度 / 入りのつなぎを切り替える'],
  ['Z', '拡大表示の切り替え（範囲がなければ指定を始める）'],
  ['⇧Z', '拡大範囲を描き直す'],
  ['Esc', '描画を取り消す / 拡大範囲を消す'],
  ['Delete', '選んだ区間を消す'],
  ['⌘Z / Ctrl+Z', '元に戻す'],
  ['P', 'プログラムのプレビュー（再生 / 一時停止）'],
  ['⇧E', '書き出して送出'],
  ['⇧R', '最後のクリップをもう一度流す'],
  ['+ / −', 'タイムラインを拡大 / 縮小'],
  ['?', 'このキー操作の一覧']
]

let session: MoqSession | undefined
let cameras: Camera[] = []
let markIn: number | undefined
let markOut: number | undefined
let lastClip: { id: number; namespace: string } | undefined
/// Set while an export or its airing is in progress, so a second export
/// cannot start.
let exporting = false
/// When the clip went on air, with its segments, to estimate which camera
/// is on air.
let airing: { since: number; segments: Segment[] } | undefined
let toastTimer: number | undefined
const graphics: Graphics = defaultGraphics()
const tiles = new Map<string, CameraTile>()

const decoders = new DecoderPool(4)
const source = new SourcePlayer(element<HTMLCanvasElement>('source'), () => renderState())
source.onLive = () => timeline.followLive()
const sequence = new SequencePanel(element<HTMLElement>('sequence'), {
  cue: (segment) => {
    void source.cue(segment.camera, segment.start)
  },
  changed: () => renderState(),
  thumbnail: async (segment) => {
    const frames = await segment.camera.proxyGroup(segment.start.group)
    const frame = frames[Number(segment.start.object)] ?? frames[0]
    return frame ? decoders.decode(frame, 1) : undefined
  },
  zoomRectOf: (camera) => (camera === source.camera ? source.zoomRect : undefined)
})
const program = new ProgramPlayer(
  element<HTMLCanvasElement>('program'),
  decoders,
  () => graphics,
  (index, total, segment) => {
    element<HTMLElement>('programInfo').textContent = total
      ? `${timecode(index * (1000 / 30) - 9 * 3600 * 1000).slice(3)} / ${duration(total * (1000 / 30))}`
      : ''
    element<HTMLElement>('programProgress').style.width = total ? `${(index / Math.max(total - 1, 1)) * 100}%` : '0'
    sequence.setPlaying(segment === undefined ? undefined : sequence.segments[segment])
    element<HTMLElement>('previewBtn').setAttribute('aria-pressed', String(program.state === 'playing'))
  },
  (boundaries, total) => {
    const bar = element<HTMLElement>('programBar')
    bar.querySelectorAll('.boundary').forEach((boundary) => boundary.remove())
    for (const boundary of boundaries) {
      const mark = document.createElement('div')
      mark.className = 'boundary'
      mark.style.left = `${(boundary / Math.max(total, 1)) * 100}%`
      bar.append(mark)
    }
  }
)
const timeline = new TimelineView(element<HTMLCanvasElement>('timeline'), decoders, {
  seek: (camera, wallclock) => {
    void source.seek(camera, wallclock)
  },
  selectCamera: (camera) => void selectCamera(camera),
  selectSegment: (id) => sequence.selectId(id),
  moveMark: (edge, wallclock) => {
    if (edge === 'in') {
      markIn = wallclock
    } else {
      markOut = wallclock
    }
    renderState()
  }
})
const clipPlayer = new LivePlayer({
  container: element<HTMLDivElement>('clipStage'),
  callbacks: { onStateChange: () => {}, onLiveFrame: () => {}, onLog: () => {} }
})

/// A camera's live proxy in the multiview, with its tally and a SIGNAL LOST
/// overlay while no frame arrives.
class CameraTile {
  readonly element = document.createElement('figure')
  private readonly canvas = document.createElement('canvas')
  private readonly caption = document.createElement('figcaption')
  private readonly lost = document.createElement('div')
  private readonly decoder = new Decoder()
  private lastFrame = 0

  constructor(
    private readonly camera: Camera,
    onClick: () => void
  ) {
    this.element.className = 'tile'
    this.canvas.width = 480
    this.canvas.height = 270
    this.lost.className = 'signal-lost'
    this.lost.textContent = 'SIGNAL LOST'
    this.element.append(this.canvas, this.lost, this.caption)
    this.element.addEventListener('click', onClick)
    this.relabel()
  }

  relabel(): void {
    const tally = this.element.classList.contains('on-air')
      ? 'PGM'
      : this.element.classList.contains('source')
        ? 'SRC'
        : ''
    this.caption.innerHTML = ''
    const name = document.createElement('b')
    name.textContent = `${this.camera.index + 1} ${this.camera.label}`
    const path = document.createElement('span')
    path.textContent = this.camera.path.split('/').at(-1) ?? ''
    const badge = document.createElement('span')
    badge.className = 'tile-tally'
    badge.textContent = tally
    this.caption.append(name, path, badge)
  }

  setTally(source: boolean, onAir: boolean): void {
    const changed =
      this.element.classList.contains('source') !== source || this.element.classList.contains('on-air') !== onAir
    this.element.classList.toggle('source', source)
    this.element.classList.toggle('on-air', onAir)
    if (changed) {
      this.relabel()
    }
    this.lost.hidden = performance.now() - this.lastFrame < SIGNAL_TIMEOUT_MS
  }

  /// Subscribes to the proxy until the broadcast ends.
  watch(): void {
    const context = this.canvas.getContext('2d')!
    void (async () => {
      for await (const object of await this.camera.session.subscribe(this.camera.namespace, PROXY_TRACK)) {
        this.lastFrame = performance.now()
        if (this.decoder.queued > 0) {
          continue
        }
        void this.decoder.decode(object.objectPayload).then((bitmap) => {
          if (bitmap) {
            context.drawImage(bitmap, 0, 0, this.canvas.width, this.canvas.height)
            bitmap.close()
          }
        })
      }
    })().catch((error) => toast(`${this.camera.label}: ${getErrorMessage(error)}`))
  }
}

bindButtons()
renderGraphicsForm(element<HTMLElement>('graphics'), graphics, () => program.redraw())
sequence.render()
document.addEventListener('keydown', (event) => onKey(event))
window.setInterval(() => {
  element<HTMLElement>('clock').textContent = timecode(Date.now())
  renderState()
}, 250)
applyQuery()

function bindButtons(): void {
  const on = (id: string, action: () => void) =>
    element<HTMLButtonElement>(id).addEventListener('click', (event) => {
      action()
      ;(event.currentTarget as HTMLElement).blur()
    })
  on('startBtn', () => void connect())
  on('liveBtn', () => goLive())
  on('backBtn', () => void preroll())
  on('reverseBtn', () => shuttle(-1))
  on('stopBtn', () => void source.pause())
  on('forwardBtn', () => shuttle(1))
  on('zoomBtn', () => toggleZoom(false))
  on('inBtn', () => mark('in'))
  on('outBtn', () => mark('out'))
  on('addBtn', () => addSegment())
  on('previewBtn', () => void previewToggle())
  on('exportBtn', () => void exportProgram())
  on('replayBtn', () => void replayClip())
  on('previewTab', () => showTab('preview'))
  on('airTab', () => showTab('air'))
  on('helpBtn', () => toggleHelp())
  element<HTMLInputElement>('safeArea').addEventListener('change', (event) => {
    program.safeArea = (event.target as HTMLInputElement).checked
    program.redraw()
    ;(event.target as HTMLElement).blur()
  })
  element<HTMLElement>('programBar').addEventListener('click', (event: MouseEvent) => {
    const bar = event.currentTarget as HTMLElement
    const box = bar.getBoundingClientRect()
    showTab('preview')
    void program.seek(sequence.segments, (event.clientX - box.left) / box.width)
  })
  element<HTMLElement>('keys').replaceChildren(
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
}

/// `?relay=`, `?export=` and `?cameras=` fill the settings, as the demo
/// script opens the page; a relay given this way connects at once.
function applyQuery(): void {
  const query = new URLSearchParams(location.search)
  const fill = (id: string, name: string) => {
    const value = query.get(name)
    if (value) {
      element<HTMLInputElement>(id).value = value
    }
  }
  fill('url', 'relay')
  fill('exportUrl', 'export')
  fill('namespaces', 'cameras')
  if (query.get('relay')) {
    void connect()
  }
}

async function connect(): Promise<void> {
  const status = element<HTMLElement>('status')
  status.textContent = '接続中…'
  try {
    session = await MoqSession.connect(element<HTMLInputElement>('url').value.trim())
    status.textContent = 'RELAY 接続中'
    status.classList.add('connected')
    element<HTMLDetailsElement>('settings').open = false
    const prefix = element<HTMLInputElement>('namespaces').value.split('/').filter(Boolean)
    void watchCameras(session, prefix).catch((error) => toast(getErrorMessage(error)))
  } catch (error) {
    status.textContent = '未接続'
    toast(`接続できません: ${getErrorMessage(error)}`)
  }
}

/// Adds each camera broadcast announced directly under `prefix`, in name
/// order, and follows it again when the ingest restarts it.
async function watchCameras(session: MoqSession, prefix: string[]): Promise<void> {
  for await (const event of await session.watchNamespaces(prefix)) {
    if (event.namespace.length !== prefix.length + 1) {
      continue
    }
    const path = event.namespace.join('/')
    let camera = cameras.find((known) => known.path === path)
    if (event.kind === 'withdrawn') {
      continue
    }
    if (!camera) {
      camera = new Camera(session, path, 0)
      camera.onTimeline = () => renderState()
      cameras.push(camera)
      cameras.sort((a, b) => a.path.localeCompare(b.path, undefined, { numeric: true }))
      cameras.forEach((known, index) => (known.index = index))
      timeline.setCameras(cameras)
      const selected = camera
      tiles.set(path, new CameraTile(camera, () => void selectCamera(selected)))
      for (const known of cameras) {
        element<HTMLElement>('tiles').append(tiles.get(known.path)!.element)
        tiles.get(known.path)!.relabel()
      }
    }
    const followed = camera
    void followed.followTimeline().catch((error) => console.warn(followed.path, getErrorMessage(error)))
    tiles.get(path)!.watch()
    if (!source.camera) {
      void source.live(camera)
    }
  }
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

async function preroll(): Promise<void> {
  const wallclock = source.wallclock
  const location =
    source.camera && wallclock !== undefined ? source.camera.locationAt(wallclock - PREROLL_MS) : undefined
  if (source.camera && location) {
    await source.play(source.camera, location)
  }
}

/// J and L: start at 1x in that direction, or step up to 2x and 4x when
/// already playing that way.
function shuttle(direction: 1 | -1): void {
  const camera = source.camera
  const position = source.position
  if (!camera || !position) {
    return
  }
  const current = source.state === 'playing' && Math.sign(source.speed) === direction ? Math.abs(source.speed) : 0
  const next = SHUTTLE_SPEEDS.find((speed) => speed > current) ?? SHUTTLE_SPEEDS.at(-1)!
  void source.play(camera, position, next * direction)
}

async function jump(ms: number): Promise<void> {
  const wallclock = source.wallclock
  if (source.camera && wallclock !== undefined) {
    await source.seek(source.camera, wallclock + ms)
  }
}

async function goToMark(edge: 'in' | 'out'): Promise<void> {
  const wallclock = edge === 'in' ? markIn : markOut
  const location = wallclock !== undefined ? source.camera?.locationAt(wallclock) : undefined
  if (source.camera && location) {
    await source.cue(source.camera, location)
  } else {
    toast(`${edge === 'in' ? 'IN' : 'OUT'} がありません`)
  }
}

function loopRange(): void {
  const camera = source.camera
  const from = markIn !== undefined ? camera?.locationAt(markIn) : undefined
  const until = markOut !== undefined ? camera?.locationAt(markOut) : undefined
  if (camera && from && until && markOut! > markIn!) {
    void source.play(camera, from, 1, until)
  } else {
    toast('IN と OUT を指定してください')
  }
}

/// Z: magnify the rect, or start drawing one; Shift+Z always draws anew.
function toggleZoom(redraw: boolean): void {
  if (redraw || !source.zoomRect) {
    source.startZoomDrawing()
  } else {
    source.magnify = !source.magnify
    source.redraw()
  }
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

function markedRange(): Pick<Segment, 'camera' | 'start' | 'end' | 'from' | 'to'> | undefined {
  const camera = source.camera
  if (!camera || markIn === undefined || markOut === undefined || markOut <= markIn) {
    toast('IN と OUT を指定してください（OUT は IN より後）')
    return undefined
  }
  const start = camera.locationAt(markIn)
  const end = camera.locationAt(markOut)
  if (!start || !end) {
    toast('この範囲はキャッシュにありません')
    return undefined
  }
  return { camera, start, end, from: markIn, to: markOut }
}

/// Adds IN to OUT of the camera on the source monitor, so marking once and
/// switching angles adds the same moment from each camera.
function addSegment(): void {
  const range = markedRange()
  if (!range) {
    return
  }
  const zoomRect = source.zoomRect
  sequence.add({
    ...range,
    speed: 1,
    zoomMode: zoomRect ? 'push' : 'none',
    zoomRect,
    transition: sequence.segments.length === 0 ? 'cut' : 'crossfade'
  })
}

function updateSegment(): void {
  if (!sequence.selected) {
    toast('区間を選んでください')
    return
  }
  const range = markedRange()
  if (range) {
    sequence.updateSelected(range)
    toast('区間の範囲を更新しました', 'info')
  }
}

async function previewToggle(): Promise<void> {
  if (sequence.segments.length === 0) {
    toast('シーケンスが空です')
    return
  }
  showTab('preview')
  await program.toggle(sequence.segments)
}

function showTab(tab: 'preview' | 'air'): void {
  element<HTMLElement>('previewTab').setAttribute('aria-selected', String(tab === 'preview'))
  element<HTMLElement>('airTab').setAttribute('aria-selected', String(tab === 'air'))
  element<HTMLElement>('program').hidden = tab !== 'preview'
  element<HTMLElement>('clipStage').hidden = tab !== 'air'
  element<HTMLElement>('programBar').hidden = tab !== 'preview'
}

async function exportProgram(): Promise<void> {
  if (exporting) {
    toast('書き出し中です。終わるまで次の書き出しはできません')
    return
  }
  if (!session || sequence.segments.length === 0) {
    toast('シーケンスが空です')
    return
  }
  const base = element<HTMLInputElement>('exportUrl').value.trim()
  const segments = sequence.segments.map((segment) => ({ ...segment }))
  const body = {
    segments: segments.map((segment, index) => programSegment(segment, index === 0)),
    overlays: graphicsOverlays(graphics)
  }
  exporting = true
  renderExport('送信中…', undefined)
  try {
    const response = await fetch(`${base}/clips`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(body)
    })
    if (!response.ok) {
      throw new Error(`HTTP ${response.status}`)
    }
    const clip = (await response.json()) as { id: number; namespace: string }
    lastClip = clip
    element<HTMLElement>('clipLabel').textContent = clip.namespace
    await followClip(base, clip, segments)
  } catch (error) {
    toast(`書き出しに失敗しました: ${getErrorMessage(error)}`)
    renderExport('失敗', undefined)
  } finally {
    exporting = false
    renderState()
  }
}

type ClipStatus = { state: string; rendered?: number; total?: number; error?: string }

const CLIP_STATE_LABELS: Record<string, string> = {
  ready: '視聴者待ち',
  playing: '送出中',
  done: '送出済み',
  failed: '失敗'
}

/// Polls the clip's state, switches to ON AIR once it is encoded and starts
/// the player there. A few failed polls in a row are retried.
async function followClip(base: string, clip: { id: number; namespace: string }, segments: Segment[]): Promise<void> {
  element<HTMLElement>('replayBtn').hidden = true
  let started = false
  let failures = 0
  for (;;) {
    let state: ClipStatus
    try {
      state = (await (await fetch(`${base}/clips/${clip.id}`)).json()) as ClipStatus
      failures = 0
    } catch (error) {
      failures += 1
      if (failures >= EXPORT_POLL_FAILURES) {
        throw new Error(`書き出しサービスに届きません: ${getErrorMessage(error)}`)
      }
      await sleep(EXPORT_POLL_MS * failures)
      continue
    }
    if (state.state === 'exporting') {
      renderExport(
        state.total ? `合成中 ${state.rendered} / ${state.total}` : '素材を取得中…',
        state.total ? state.rendered! / state.total : 0
      )
    } else {
      renderExport(
        `${CLIP_STATE_LABELS[state.state] ?? state.state}${state.error ? `: ${state.error}` : ''}`,
        undefined
      )
    }
    if (state.state === 'ready' && !started && session) {
      started = true
      showTab('air')
      await clipPlayer.stop()
      await clipPlayer.start(session, clip.namespace.split('/'))
    }
    if (state.state === 'playing' && !airing) {
      airing = { since: performance.now(), segments }
    }
    if (state.state === 'done' || state.state === 'failed') {
      airing = undefined
      element<HTMLElement>('replayBtn').hidden = state.state !== 'done'
      if (state.state === 'failed') {
        toast(`書き出しに失敗しました: ${state.error ?? ''}`)
      }
      return
    }
    await sleep(EXPORT_POLL_MS)
  }
}

async function replayClip(): Promise<void> {
  if (!lastClip || exporting) {
    return
  }
  const base = element<HTMLInputElement>('exportUrl').value.trim()
  exporting = true
  try {
    const response = await fetch(`${base}/clips/${lastClip.id}/play`, { method: 'POST' })
    if (!response.ok) {
      throw new Error(`HTTP ${response.status}`)
    }
    await followClip(base, lastClip, airing?.segments ?? sequence.segments.map((segment) => ({ ...segment })))
  } catch (error) {
    toast(`もう一度流せません: ${getErrorMessage(error)}`)
  } finally {
    exporting = false
    renderState()
  }
}

function renderExport(text: string, fraction: number | undefined): void {
  element<HTMLElement>('exportStatus').textContent = text
  const progress = element<HTMLElement>('exportProgress')
  progress.hidden = fraction === undefined
  ;(progress.firstElementChild as HTMLElement).style.width = `${(fraction ?? 0) * 100}%`
}

/// The camera on air, estimated from the clip's start and its segments'
/// lengths, as the server does not report its position.
function onAirCamera(): Camera | undefined {
  if (!airing) {
    return undefined
  }
  let elapsed = performance.now() - airing.since
  for (const [index, segment] of airing.segments.entries()) {
    const overlap = index + 1 < airing.segments.length && airing.segments[index + 1].transition === 'crossfade'
    const length = lengths(segment).output - (overlap ? (TRANSITION_FRAMES.crossfade * 1000) / 30 : 0)
    if (elapsed < length) {
      return segment.camera
    }
    elapsed -= length
  }
  return undefined
}

function toggleHelp(): void {
  const help = element<HTMLDialogElement>('help')
  if (help.open) {
    help.close()
  } else {
    help.showModal()
  }
}

function toast(message: string, kind: 'error' | 'info' = 'error'): void {
  const box = element<HTMLElement>('toast')
  box.textContent = message
  box.className = `toast ${kind === 'info' ? 'info' : ''}`
  box.hidden = false
  window.clearTimeout(toastTimer)
  toastTimer = window.setTimeout(() => (box.hidden = true), TOAST_MS)
}

function onKey(event: KeyboardEvent): void {
  const target = event.target as HTMLElement
  if (target.closest('input, select, textarea') || (element<HTMLDialogElement>('help').open && event.key !== '?')) {
    return
  }
  // Only Cmd/Ctrl+Z is a modified shortcut; other modified keys stay the browser's.
  if (event.metaKey || event.ctrlKey || event.altKey) {
    if ((event.metaKey || event.ctrlKey) && !event.altKey && event.code === 'KeyZ') {
      event.preventDefault()
      if (!sequence.undo()) {
        toast('元に戻す操作がありません', 'info')
      }
    }
    return
  }
  const shift = event.shiftKey
  const handled = (() => {
    // `code` names the physical key, so Caps Lock does not change the action.
    switch (event.code) {
      case 'Space':
        if (shift) {
          loopRange()
        } else {
          void source.toggle()
        }
        return true
      case 'KeyJ':
        shuttle(-1)
        return true
      case 'KeyK':
        void source.pause()
        return true
      case 'KeyL':
        if (shift) {
          goLive()
        } else {
          shuttle(1)
        }
        return true
      case 'KeyB':
        void preroll()
        return true
      case 'ArrowLeft':
        void (shift ? jump(-1000) : source.step(-1))
        return true
      case 'ArrowRight':
        void (shift ? jump(1000) : source.step(1))
        return true
      case 'ArrowUp':
        if (shift) {
          sequence.moveSelected(-1)
        } else {
          sequence.select(-1)
        }
        return true
      case 'ArrowDown':
        if (shift) {
          sequence.moveSelected(1)
        } else {
          sequence.select(1)
        }
        return true
      case 'KeyI':
        if (shift) {
          void goToMark('in')
        } else {
          mark('in')
        }
        return true
      case 'KeyO':
        if (shift) {
          void goToMark('out')
        } else {
          mark('out')
        }
        return true
      case 'KeyX':
        markIn = undefined
        markOut = undefined
        renderState()
        return true
      case 'Enter':
      case 'NumpadEnter':
        addSegment()
        return true
      case 'KeyU':
        updateSegment()
        return true
      case 'KeyZ':
        toggleZoom(shift)
        return true
      case 'Escape':
        if (!source.cancelZoomDrawing()) {
          source.clearZoom()
        }
        return true
      case 'KeyS':
        sequence.edit((segment) => (segment.speed = segment.speed === 1 ? 0.5 : segment.speed === 0.5 ? 0.25 : 1))
        return true
      case 'KeyT':
        if (sequence.selected && sequence.selected !== sequence.segments[0]) {
          sequence.edit(
            (segment) =>
              (segment.transition =
                segment.transition === 'cut' ? 'crossfade' : segment.transition === 'crossfade' ? 'flash' : 'cut')
          )
        }
        return true
      case 'Delete':
      case 'Backspace':
        sequence.removeSelected()
        return true
      case 'KeyP':
        void previewToggle()
        return true
      case 'KeyE':
        if (shift) {
          void exportProgram()
        } else {
          toast('書き出しは ⇧E です', 'info')
        }
        return true
      case 'KeyR':
        if (shift) {
          void replayClip()
          return true
        }
        return false
      case 'Equal':
      case 'NumpadAdd':
        timeline.zoom(1.25)
        return true
      case 'Minus':
      case 'NumpadSubtract':
        timeline.zoom(0.8)
        return true
    }
    if (event.key === '?') {
      toggleHelp()
      return true
    }
    const digit = /^(Digit|Numpad)([1-9])$/.exec(event.code)?.[2]
    if (digit && cameras[Number(digit) - 1]) {
      void selectCamera(cameras[Number(digit) - 1])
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
  const onAir = onAirCamera()
  for (const [path, tile] of tiles) {
    tile.setTally(path === camera?.path, path === onAir?.path)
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
      id: segment.id,
      camera: segment.camera,
      from: segment.from,
      to: segment.to,
      selected: segment === sequence.selected
    }))
  })
  const panel = element<HTMLElement>('sourcePanel')
  panel.classList.toggle('state-live', source.state === 'live')
  panel.classList.toggle('state-playing', source.state === 'playing')
  panel.classList.toggle('state-paused', source.state === 'paused')
  panel.classList.toggle('zoom-drawing', source.zoomDrawing)
  const tally = element<HTMLElement>('sourceTally')
  tally.className = `tally ${source.state}`
  const speed = source.speed === 1 ? '' : ` ${source.speed < 0 ? '◀' : '▶'}${Math.abs(source.speed)}x`
  tally.textContent = camera
    ? source.state === 'live'
      ? 'LIVE'
      : source.state === 'playing'
        ? `PLAY${speed}`
        : 'PAUSE'
    : ''
  const quality = element<HTMLElement>('sourceQuality')
  const qualityLabels = {
    proxy: 'PROXY',
    loading: 'LOADING 1080p…',
    full: 'FULL 1080p',
    failed: 'PROXY（FULL 取得失敗）'
  }
  quality.textContent = camera ? qualityLabels[source.quality] : ''
  quality.className = `pill ${source.quality}`
  const rect = source.zoomRect
  element<HTMLElement>('sourceZoom').textContent = source.magnify && rect ? `ZOOM ${(1 / rect.width).toFixed(1)}×` : ''
  element<HTMLElement>('zoomHint').hidden = !source.zoomDrawing
  element<HTMLElement>('zoomBtn').setAttribute('aria-pressed', String(source.magnify || source.zoomDrawing))
  element<HTMLElement>('liveBtn').setAttribute('aria-pressed', String(source.state === 'live'))
  element<HTMLElement>('sourceTimecode').textContent = `${camera?.label ?? ''}  ${timecode(wallclock)}`
  element<HTMLElement>('sourceTimecode').title = source.position
    ? `group ${source.position.group} · object ${source.position.object}`
    : ''
  const delay = source.delay
  element<HTMLElement>('sourceDelay').textContent =
    source.state !== 'live' && delay !== undefined ? `LIVE −${(delay / 1000).toFixed(1)}s` : ''
  const range = element<HTMLElement>('range')
  const invalid = markIn !== undefined && markOut !== undefined && markOut <= markIn
  range.classList.toggle('invalid', invalid)
  range.textContent =
    `IN ${timecode(markIn)}  OUT ${timecode(markOut)}` +
    (markIn !== undefined && markOut !== undefined
      ? invalid
        ? '  OUT が IN より前'
        : `  ${duration(markOut - markIn)}`
      : '')
  const air = airing !== undefined
  element<HTMLElement>('programPanel').classList.toggle('on-air', air)
  element<HTMLElement>('airTally').hidden = !air
  element<HTMLButtonElement>('exportBtn').disabled = exporting
  element<HTMLButtonElement>('replayBtn').disabled = exporting
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

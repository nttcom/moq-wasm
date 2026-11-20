import { MoqSession, type MoqLocation } from 'moq-wasm'
import { LivePlayer } from 'moq-wasm/media'
import 'moq-wasm/media/player.css'
import { element, getErrorMessage } from '../../utils/page'

/// The ingest publishes each camera as `<namespace>/cam<N>` with these tracks.
const FULL_TRACK = 'full'
const PROXY_TRACK = 'proxy'
const TIMELINE_TRACK = 'full_timeline'
const FRAME_INTERVAL_MS = 1000 / 30
const STATS_INTERVAL_MS = 1000
const EXPORT_POLL_MS = 500

type Position = { group: bigint; object: bigint }
/// A media timeline record (draft-ietf-moq-msf-02 §7.1.1): presentation
/// time, location, wallclock.
type TimelineRecord = [number, [number, number], number]

/// Draws HTJ2K codestreams on a canvas. A frame that arrives while the
/// previous one is still decoding is dropped, so the picture stays live.
class FrameView {
  private readonly worker = new Worker(new URL('./decodeWorker.ts', import.meta.url), { type: 'module' })
  private decoding = false
  private frames = 0
  private bytes = 0
  private decodeMs = 0
  private dropped = 0

  constructor(
    private readonly canvas: HTMLCanvasElement,
    private readonly stats: HTMLElement
  ) {
    this.worker.onmessage = (event: MessageEvent<{ bitmap?: ImageBitmap; decodeMs?: number }>) => {
      this.decoding = false
      const { bitmap } = event.data
      if (!bitmap) {
        return
      }
      if (this.canvas.width !== bitmap.width || this.canvas.height !== bitmap.height) {
        this.canvas.width = bitmap.width
        this.canvas.height = bitmap.height
      }
      this.canvas.getContext('2d')?.drawImage(bitmap, 0, 0)
      bitmap.close()
      this.frames += 1
      this.decodeMs += event.data.decodeMs ?? 0
    }
    window.setInterval(() => this.renderStats(), STATS_INTERVAL_MS)
  }

  show(payload: Uint8Array): boolean {
    this.bytes += payload.length
    if (this.decoding) {
      this.dropped += 1
      return false
    }
    this.decoding = true
    const copy = payload.slice().buffer
    this.worker.postMessage({ payload: copy }, [copy])
    return true
  }

  private renderStats(): void {
    const seconds = STATS_INTERVAL_MS / 1000
    const decode = this.frames ? (this.decodeMs / this.frames).toFixed(1) : '-'
    this.stats.textContent =
      `${this.canvas.width}x${this.canvas.height}  ${(this.frames / seconds).toFixed(1)} fps  ` +
      `${((this.bytes * 8) / seconds / 1e6).toFixed(1)} Mbps  decode ${decode} ms  dropped ${this.dropped}`
    this.frames = 0
    this.bytes = 0
    this.decodeMs = 0
    this.dropped = 0
  }
}

type Camera = { path: string; namespace: string[]; records: TimelineRecord[] }

const urlInput = element<HTMLInputElement>('url')
const namespacesInput = element<HTMLInputElement>('namespaces')
const exportUrlInput = element<HTMLInputElement>('exportUrl')
const status = element('status')
const tiles = element('tiles')
const monitorLabel = element('monitorLabel')
const timeline = element<HTMLInputElement>('timeline')
const positionLabel = element('position')
const rangeLabel = element('range')
const exportStatus = element('exportStatus')
const monitor = new FrameView(element<HTMLCanvasElement>('monitor'), element('monitorStats'))
const clipPlayer = new LivePlayer({
  container: element<HTMLDivElement>('clipStage'),
  callbacks: {
    onStateChange: () => {},
    onLiveFrame: () => {},
    onLog: (level, message) => console.log(`[clip ${level}] ${message}`)
  }
})

let session: MoqSession | undefined
let selected: Camera | undefined
/// Bumped whenever the monitor switches what it shows, so a loop of the
/// previous mode stops at its next frame.
let monitorRun = 0
let replaying = false
let position: Position | undefined
let clipIn: Position | undefined
let clipOut: Position | undefined

element<HTMLButtonElement>('startBtn').addEventListener('click', () => void start())
element<HTMLButtonElement>('liveBtn').addEventListener('click', () => selected && void watchLive(selected))
element<HTMLButtonElement>('playBtn').addEventListener('click', () => void togglePlayback())
element<HTMLButtonElement>('inBtn').addEventListener('click', () => mark('in'))
element<HTMLButtonElement>('outBtn').addEventListener('click', () => mark('out'))
element<HTMLButtonElement>('exportBtn').addEventListener('click', () => void exportClip())
timeline.addEventListener('change', () => void seek(Number(timeline.value)))

async function start(): Promise<void> {
  status.textContent = '接続中…'
  try {
    session = await MoqSession.connect(urlInput.value.trim())
    status.textContent = '接続しました'
    const paths = namespacesInput.value
      .split(',')
      .map((text) => text.trim())
      .filter(Boolean)
    const cameras = paths.map((path) => ({ path, namespace: path.split('/'), records: [] as TimelineRecord[] }))
    cameras.forEach((camera) => {
      addTile(session!, camera)
      void followTimeline(session!, camera)
    })
    if (cameras[0]) {
      void watchLive(cameras[0])
    }
  } catch (error) {
    status.textContent = getErrorMessage(error)
  }
}

function addTile(session: MoqSession, camera: Camera): void {
  const tile = document.createElement('figure')
  tile.className = 'tile card'
  tile.dataset.path = camera.path
  const canvas = document.createElement('canvas')
  const caption = document.createElement('figcaption')
  caption.textContent = `${camera.path} / ${PROXY_TRACK}`
  const stats = document.createElement('div')
  stats.className = 'stats'
  tile.append(canvas, caption, stats)
  tiles.append(tile)
  const view = new FrameView(canvas, stats)
  void (async () => {
    for await (const object of await session.subscribe(camera.namespace, PROXY_TRACK)) {
      view.show(object.objectPayload)
    }
  })().catch((error) => (stats.textContent = getErrorMessage(error)))
  tile.addEventListener('click', () => void watchLive(camera))
}

/// Every timeline object lists the records of all the groups still cached.
async function followTimeline(session: MoqSession, camera: Camera): Promise<void> {
  const subscription = await session.subscribeCurrentGroup(camera.namespace, TIMELINE_TRACK)
  for await (const object of subscription) {
    camera.records = JSON.parse(new TextDecoder().decode(object.objectPayload)) as TimelineRecord[]
    if (camera === selected) {
      renderTimeline()
    }
  }
}

function select(camera: Camera, mode: string): void {
  selected = camera
  monitorRun += 1
  for (const tile of tiles.children) {
    tile.classList.toggle('selected', (tile as HTMLElement).dataset.path === camera.path)
  }
  monitorLabel.textContent = `${camera.path} / ${mode}`
  renderTimeline()
}

async function watchLive(camera: Camera): Promise<void> {
  if (!session) {
    return
  }
  select(camera, `${FULL_TRACK} (ライブ)`)
  replaying = false
  const run = monitorRun
  const subscription = await session.subscribe(camera.namespace, FULL_TRACK)
  for await (const object of subscription) {
    if (run !== monitorRun) {
      void subscription.close()
      return
    }
    position = { group: object.groupId, object: object.objectId }
    monitor.show(object.objectPayload)
    renderPosition()
  }
}

/// Plays the proxy from the group of record `index` on, a group per FETCH,
/// until the newest group or the next mode switch.
async function seek(index: number): Promise<void> {
  const camera = selected
  const record = camera?.records[index]
  if (!session || !camera || !record) {
    return
  }
  select(camera, `${PROXY_TRACK} (再生)`)
  replaying = true
  const run = monitorRun
  let group = BigInt(record[1][0])
  for (;;) {
    const fetched = await session.fetch(
      camera.namespace,
      PROXY_TRACK,
      { groupId: group, objectId: 0n },
      { groupId: group, objectId: 0n }
    )
    let objects = 0
    for await (const object of fetched) {
      if (run !== monitorRun) {
        return
      }
      position = { group: object.groupId, object: object.objectId }
      monitor.show(object.objectPayload)
      renderPosition()
      objects += 1
      await sleep(FRAME_INTERVAL_MS)
    }
    const next = camera.records.find(([, [recordGroup]]) => BigInt(recordGroup) > group)
    if (objects === 0 || !next) {
      return
    }
    group = BigInt(next[1][0])
  }
}

/// Pausing shows the paused frame from the full track, at full quality.
async function togglePlayback(): Promise<void> {
  const camera = selected
  if (!session || !camera || !position) {
    return
  }
  if (replaying) {
    replaying = false
    select(camera, `${FULL_TRACK} (一時停止)`)
    const paused: MoqLocation = { groupId: position.group, objectId: position.object }
    const fetched = await session.fetch(camera.namespace, FULL_TRACK, paused, {
      groupId: position.group,
      objectId: position.object + 1n
    })
    for await (const object of fetched) {
      monitor.show(object.objectPayload)
    }
    return
  }
  const index = camera.records.findLastIndex(([, [group]]) => BigInt(group) <= position!.group)
  void seek(Math.max(index, 0))
}

function mark(edge: 'in' | 'out'): void {
  if (!position) {
    return
  }
  if (edge === 'in') {
    clipIn = { ...position }
  } else {
    clipOut = { ...position }
  }
  rangeLabel.textContent = `IN ${describe(clipIn)} → OUT ${describe(clipOut)}`
}

async function exportClip(): Promise<void> {
  if (!selected || !clipIn || !clipOut || !session) {
    exportStatus.textContent = 'IN と OUT を指定してください'
    return
  }
  const base = exportUrlInput.value.trim()
  const point = (at: Position) => ({ group: Number(at.group), object: Number(at.object) })
  const response = await fetch(`${base}/clips`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ namespace: selected.path, start: point(clipIn), end: point(clipOut) })
  })
  const clip = (await response.json()) as { id: number; namespace: string }
  element('clipLabel').textContent = clip.namespace
  let playerStarted = false
  for (;;) {
    const state = (await (await fetch(`${base}/clips/${clip.id}`)).json()) as { state: string; error?: string }
    exportStatus.textContent = state.error ? `${state.state}: ${state.error}` : state.state
    if (state.state === 'ready' && !playerStarted) {
      playerStarted = true
      await clipPlayer.start(session, clip.namespace.split('/'))
    }
    if (state.state !== 'exporting' && state.state !== 'ready' && state.state !== 'playing') {
      return
    }
    await sleep(EXPORT_POLL_MS)
  }
}

function renderTimeline(): void {
  const records = selected?.records ?? []
  timeline.max = String(Math.max(records.length - 1, 0))
  if (!replaying) {
    timeline.value = timeline.max
  }
}

function renderPosition(): void {
  const records = selected?.records ?? []
  const index = records.findLastIndex(([, [group]]) => position && BigInt(group) <= position.group)
  if (replaying && index >= 0) {
    timeline.value = String(index)
  }
  const record = records[index]
  const time = record ? new Date(record[2]).toLocaleTimeString() : '-'
  positionLabel.textContent = `${time}  group ${position?.group} object ${position?.object}`
}

function describe(at: Position | undefined): string {
  return at ? `${at.group}:${at.object}` : '-'
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

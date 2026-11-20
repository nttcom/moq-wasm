import { MoqSession, type MoqSubscription } from 'moq-wasm'
import { element, getErrorMessage } from '../../utils/page'

/// The ingest publishes each camera as `<namespace>/cam<N>` with these tracks.
const FULL_TRACK = 'full'
const PROXY_TRACK = 'proxy'
const STATS_INTERVAL_MS = 1000

/// Draws one HTJ2K track on a canvas. A frame that arrives while the previous
/// one is still decoding is dropped, so the picture stays live.
class TrackView {
  private readonly worker = new Worker(new URL('./decodeWorker.ts', import.meta.url), { type: 'module' })
  private decoding = false
  private frames = 0
  private bytes = 0
  private decodeMs = 0
  private dropped = 0
  private subscription: MoqSubscription | undefined
  private statsTimer: number

  constructor(
    private readonly canvas: HTMLCanvasElement,
    private readonly stats: HTMLElement
  ) {
    this.worker.onmessage = (event: MessageEvent<{ bitmap?: ImageBitmap; decodeMs?: number; error?: string }>) => {
      this.decoding = false
      if (!event.data.bitmap) {
        console.warn('HTJ2K decode failed', event.data.error)
        return
      }
      const { bitmap } = event.data
      if (this.canvas.width !== bitmap.width || this.canvas.height !== bitmap.height) {
        this.canvas.width = bitmap.width
        this.canvas.height = bitmap.height
      }
      this.canvas.getContext('2d')?.drawImage(bitmap, 0, 0)
      bitmap.close()
      this.frames += 1
      this.decodeMs += event.data.decodeMs ?? 0
    }
    this.statsTimer = window.setInterval(() => this.renderStats(), STATS_INTERVAL_MS)
  }

  async play(session: MoqSession, namespace: string[], track: string): Promise<void> {
    void this.subscription?.close()
    const subscription = await session.subscribe(namespace, track)
    this.subscription = subscription
    for await (const object of subscription) {
      if (this.subscription !== subscription) {
        return
      }
      this.bytes += object.objectPayloadLength
      if (this.decoding) {
        this.dropped += 1
        continue
      }
      this.decoding = true
      const payload = object.objectPayload.slice().buffer
      this.worker.postMessage({ payload }, [payload])
    }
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

  dispose(): void {
    void this.subscription?.close()
    this.worker.terminate()
    window.clearInterval(this.statsTimer)
  }
}

const urlInput = element<HTMLInputElement>('url')
const namespacesInput = element<HTMLInputElement>('namespaces')
const startButton = element<HTMLButtonElement>('startBtn')
const status = element('status')
const tiles = element('tiles')
const monitorLabel = element('monitorLabel')
const monitor = new TrackView(element<HTMLCanvasElement>('monitor'), element('monitorStats'))

startButton.addEventListener('click', () => void start())

async function start(): Promise<void> {
  startButton.disabled = true
  status.textContent = '接続中…'
  try {
    const session = await MoqSession.connect(urlInput.value.trim())
    status.textContent = '接続しました'
    const cameras = namespacesInput.value
      .split(',')
      .map((text) => text.trim())
      .filter(Boolean)
    cameras.forEach((path, index) => addTile(session, path, index === 0))
  } catch (error) {
    status.textContent = getErrorMessage(error)
    startButton.disabled = false
  }
}

function addTile(session: MoqSession, path: string, selected: boolean): void {
  const namespace = path.split('/')
  const tile = document.createElement('figure')
  tile.className = 'tile card'
  const canvas = document.createElement('canvas')
  const caption = document.createElement('figcaption')
  const stats = document.createElement('div')
  stats.className = 'stats'
  caption.textContent = `${path} / ${PROXY_TRACK}`
  tile.append(canvas, caption, stats)
  tiles.append(tile)
  const view = new TrackView(canvas, stats)
  void view.play(session, namespace, PROXY_TRACK).catch((error) => (stats.textContent = getErrorMessage(error)))
  const select = () => {
    for (const other of tiles.children) {
      other.classList.toggle('selected', other === tile)
    }
    monitorLabel.textContent = `${path} / ${FULL_TRACK}`
    void monitor
      .play(session, namespace, FULL_TRACK)
      .catch((error) => (monitorLabel.textContent = getErrorMessage(error)))
  }
  tile.addEventListener('click', select)
  if (selected) {
    select()
  }
}

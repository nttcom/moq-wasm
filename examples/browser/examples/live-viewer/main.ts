import { MoqSession, reportLog } from 'moq-wasm'
import { connectOptions, temporaryAppToken, withNamespaceRoot } from '../../utils/access'
import { Mp4Publisher } from './mp4Publisher'
import { PlaybackCharts, SAMPLE_INTERVAL_MS } from './playbackCharts'
import { PublishPreview } from './publishPreview'
import {
  DEFAULT_WINDOW_SECONDS,
  StreamMonitor,
  type StreamRecord,
  renderDeliveryGrid,
  renderIdleStreamMonitor,
  renderStreamMonitor,
  streamKbps,
  summarizeStreams
} from './streamMonitor'
import { element, getErrorMessage, parseTrackNamespace, setStatus, initializeMediaExamplePage } from '../../utils/page'
import { startPageTelemetry } from '../../utils/pageTelemetry'
import { showLiveStats, showPlayerStatus } from '../../utils/playerStatus'
import {
  CATALOG_TRACK_NAME,
  type LivePictureKind,
  LivePlayer,
  type LivePlayerState,
  PlayerControls
} from 'moq-wasm/media'
import 'moq-wasm/media/player.css'
import 'moq-wasm/media/controls.css'
import { t } from '../../utils/i18n'

/// Each draw rebuilds every stream monitor's SVG through innerHTML, too costly
/// to run on every frame.
const STREAM_RENDER_INTERVAL_MS = 100
const CLOUD_INGEST_HOST = 'relay-1.moqt.research.skyway.io'

let session: MoqSession | undefined
startPageTelemetry('live-viewer', () => element<HTMLInputElement>('url').value.trim())
const streamMonitor = new StreamMonitor()
const stage = element<HTMLDivElement>('stage')
let streamWindowSeconds = DEFAULT_WINDOW_SECONDS
const player = new LivePlayer({
  container: stage,
  callbacks: { onStateChange: renderPlayer, onLiveFrame: renderVideoStats, onLog: appendLog },
  deliveryObserver: streamMonitor,
  /// `?livePicture=canvas` forces the canvas sink, to see the Safari path in Chrome.
  livePicture: (new URLSearchParams(location.search).get('livePicture') as LivePictureKind | null) ?? undefined
})
const controls = new PlayerControls(stage, player, appendLog)
controls.seekbar.setAttribute('aria-describedby', 'seek-hint')
const playbackCharts = new PlaybackCharts(element<HTMLElement>('playback-charts'))
setInterval(() => {
  if (player.state.started) {
    const stats = player.stats()
    const buffering = stats.bufferMs !== undefined
    playbackCharts.push({
      delayMs: stats.viewerDelayMs,
      bufferMs: stats.bufferMs,
      targetMs: buffering ? stats.targetBufferMs : undefined,
      outputLatencyMs: buffering ? stats.outputLatencyMs : undefined,
      spreadMs: buffering ? stats.arrivalSpreadMs : undefined,
      kbps: stats.receivedKbps.video,
      syncMs: stats.syncOffsetMs
    })
  }
}, SAMPLE_INTERVAL_MS)
const mp4Publisher = new Mp4Publisher(
  { onStatus: (text, state) => setStatus('publish-status', text, state), onLog: appendLog },
  new PublishPreview(element<HTMLCanvasElement>('publish-preview'))
)

initializeMediaExamplePage('namespace')
showTemporaryIngestCommands()
element<HTMLButtonElement>('watchBtn').addEventListener('click', () => void watchStream())
element<HTMLButtonElement>('stopBtn').addEventListener('click', () => void stopStream())
element<HTMLButtonElement>('publishBtn').addEventListener('click', () => void publishMp4())
element<HTMLButtonElement>('stopPublishBtn').addEventListener('click', () => void mp4Publisher.stop())
element<HTMLButtonElement>('deliveryToggleBtn').addEventListener('click', () => {
  const overlay = element<HTMLDivElement>('delivery-overlay')
  overlay.hidden = !overlay.hidden
  element<HTMLButtonElement>('deliveryToggleBtn').setAttribute('aria-pressed', String(!overlay.hidden))
})
element<HTMLInputElement>('stream-gops').addEventListener('input', (event) => {
  const keptGroups = Number((event.target as HTMLInputElement).value) || 1
  streamMonitor.setKeptGroups(keptGroups)
  mp4Publisher.sentStreams.setKeptGroups(keptGroups)
})
element<HTMLInputElement>('stream-window').addEventListener('input', (event) => {
  streamWindowSeconds = Number((event.target as HTMLInputElement).value) || DEFAULT_WINDOW_SECONDS
})
let streamsRenderedAt = Number.NEGATIVE_INFINITY
requestAnimationFrame(function renderStreamsEachFrame(now) {
  if (now - streamsRenderedAt >= STREAM_RENDER_INTERVAL_MS) {
    streamsRenderedAt = now
    renderStreams()
  }
  requestAnimationFrame(renderStreamsEachFrame)
})

async function watchStream(): Promise<void> {
  try {
    await stopStream()
    const url = element<HTMLInputElement>('url').value.trim()
    session = await MoqSession.connect(url, connectOptions())
    setStatus('connection-status', t(`接続しました: ${url}`, `Connected: ${url}`), 'ok')
    appendLog('info', `connected to ${url}`)
    await player.start(session, trackNamespace())
  } catch (error) {
    setStatus(
      'connection-status',
      t(`接続に失敗しました: ${getErrorMessage(error)}`, `Failed: ${getErrorMessage(error)}`),
      'error'
    )
    appendLog('error', getErrorMessage(error))
  }
}

async function stopStream(): Promise<void> {
  playbackCharts.reset()
  streamMonitor.reset()
  await player.stop()
  session?.close()
  session = undefined
  setStatus('connection-status', t('未接続', 'Not connected'), 'idle')
}

async function publishMp4(): Promise<void> {
  const file = element<HTMLInputElement>('mp4-file').files?.[0]
  if (!file) {
    setStatus('publish-status', t('MP4 ファイルを選択してください', 'Choose an MP4 file first'), 'error')
    return
  }
  setStatus('publish-status', t(`${file.name} を開いています`, `Opening ${file.name}`), 'idle')
  try {
    await mp4Publisher.start({
      file,
      url: element<HTMLInputElement>('url').value.trim(),
      namespace: trackNamespace(),
      loop: element<HTMLInputElement>('mp4-loop').checked
    })
  } catch (error) {
    setStatus(
      'publish-status',
      t(`Publish に失敗しました: ${getErrorMessage(error)}`, `Publish failed: ${getErrorMessage(error)}`),
      'error'
    )
    appendLog('error', `publish: ${getErrorMessage(error)}`)
  }
}

function renderPlayer(): void {
  const state = player.state
  showPlayerStatus(element('catalog-status'), state.catalogStatus)
  showPlayerStatus(element('playback-status'), state.playbackStatus)
  showPlayerStatus(element('rewind-status'), state.rewindStatus)
  stage.toggleAttribute('data-started', state.started)
  controls.render()
}

function renderVideoStats(): void {
  const stats = player.stats()
  controls.renderBuffer(stats)
  showLiveStats(
    element('video-stats'),
    stats,
    t(` · Object ${stats.videoObjects} 個`, ` · ${stats.videoObjects} objects`)
  )
}

function renderPublishStreams(state: LivePlayerState): void {
  element<HTMLElement>('publish-live').style.display = mp4Publisher.publishing ? '' : 'none'
  const viewerDelayMs = player.stats().viewerDelayMs
  element<HTMLSpanElement>('publish-latency').textContent =
    state.started && state.packaging === 'loc' && state.mode === 'live' && viewerDelayMs !== undefined
      ? `pub to sub delay ${Math.round(viewerDelayMs)} ms`
      : 'pub to sub delay -'
  if (!mp4Publisher.publishing) {
    return
  }
  const now = Date.now()
  const records = mp4Publisher.sentStreamRecords()
  renderStreamMonitor(
    element<SVGSVGElement>('publish-stream-monitor'),
    records,
    mp4Publisher.sentStreams.slotsPerTrack(),
    streamWindowSeconds,
    [],
    now
  )
  element<HTMLSpanElement>('publish-stream-stats').textContent = records.length
    ? `${summarizeStreams(records, [], now)} · ${Math.round(streamKbps(records, streamWindowSeconds, now))} kbps`
    : t('購読者はまだいません', 'no subscriber yet')
}

function renderStreams(): void {
  const state = player.state
  renderPublishStreams(state)
  const reviewGrid = element<SVGSVGElement>('delivery-grid-review')
  const reviewTimeline = element<SVGSVGElement>('stream-monitor-review')
  if (!state.started) {
    renderIdleStreamMonitor(element<SVGSVGElement>('stream-monitor'))
    renderIdleStreamMonitor(element<SVGSVGElement>('delivery-grid'))
    reviewGrid.style.display = 'none'
    reviewTimeline.style.display = 'none'
    element<HTMLSpanElement>('stream-stats').textContent = '-'
    return
  }
  const reviewing = state.mode === 'review'
  const { liveVideoDeliveryId, liveAudioDeliveryId, mediaTimelineTrackName, reviewFetchWindows } = state.delivery
  const now = Date.now()
  const records = streamMonitor.snapshot()
  const liveRecords = records.filter(
    (record) =>
      record.kind === 'subscribe' &&
      (!reviewing || record.track === CATALOG_TRACK_NAME || record.track === mediaTimelineTrackName)
  )
  const fetchRecords = records.filter((record) => record.kind === 'fetch')
  const playheads = streamMonitor.currentPlayheads()
  const livePlayhead = playheads.find((playhead) => playhead.kind === 'subscribe')
  const reviewPlayhead = playheads.find((playhead) => playhead.kind === 'fetch')
  renderStreamMonitor(
    element<SVGSVGElement>('stream-monitor'),
    liveRecords,
    streamMonitor.slotsPerTrack(),
    streamWindowSeconds,
    livePlayhead ? [livePlayhead] : [],
    now
  )
  element<HTMLSpanElement>('stream-stats').textContent = summarizeStreams(records, playheads, now)
  reviewTimeline.style.display = reviewing && fetchRecords.length > 0 ? '' : 'none'
  if (reviewing && fetchRecords.length > 0) {
    renderStreamMonitor(
      reviewTimeline,
      fetchRecords,
      streamMonitor.slotsPerTrack(),
      streamWindowSeconds,
      reviewPlayhead ? [reviewPlayhead] : [],
      latestFetchActivity(fetchRecords, now)
    )
  }
  const liveGrid = element<SVGSVGElement>('delivery-grid')
  liveGrid.style.display = reviewing ? 'none' : ''
  if (!reviewing) {
    renderDeliveryGrid(
      liveGrid,
      records,
      [
        { label: 'audio', kind: 'subscribe', deliveryId: liveAudioDeliveryId },
        { label: 'video', kind: 'subscribe', deliveryId: liveVideoDeliveryId }
      ],
      streamMonitor.slotsPerTrack(),
      livePlayhead
    )
  }
  reviewGrid.style.display = reviewing ? '' : 'none'
  if (reviewing) {
    const fetchIds =
      reviewFetchWindows.find((window) => window.video === reviewPlayhead?.deliveryId) ?? reviewFetchWindows[0] ?? {}
    renderDeliveryGrid(
      reviewGrid,
      records,
      [
        { label: 'fetch audio', kind: 'fetch', deliveryId: fetchIds.audio, cadenceDeliveryId: liveAudioDeliveryId },
        { label: 'fetch video', kind: 'fetch', deliveryId: fetchIds.video, cadenceDeliveryId: liveVideoDeliveryId }
      ],
      streamMonitor.slotsPerTrack(),
      reviewPlayhead
    )
  }
}

/// A FETCH arrives in a burst well before it is played, so the review
/// timeline ends at the newest FETCH activity rather than at the wall clock.
function latestFetchActivity(records: StreamRecord[], now: number): number {
  return Math.max(...records.map((record) => record.finishedAt ?? now))
}

function trackNamespace(): string[] {
  return parseTrackNamespace(element<HTMLInputElement>('namespace').value)
}

function appendLog(level: 'info' | 'warn' | 'error', message: string): void {
  reportLog(level, 'live-viewer', message)
  const panel = document.getElementById('logPanel')
  if (!panel) {
    return
  }

  const entry = document.createElement('div')
  entry.className = `log-entry log-${level}`
  entry.textContent = `${new Date().toLocaleTimeString()} ${message}`
  panel.prepend(entry)
}

/// In temporary mode the cloud ingest route carries the page's token (the RTMP stream key, the SRT
/// stream ID's `s` key), so the stream lands under the page's app (services/ingest-gateway/README.md).
function showTemporaryIngestCommands(): void {
  const token = temporaryAppToken()
  if (!token) {
    return
  }
  const namespace = withNamespaceRoot(['anon', 'live', 'test']).join('/')
  const streamId = `%23!::r=${namespace},m=publish,s=${token}`
  const commands: Record<string, string> = {
    ffmpeg: `FFMPEG_SRT_STREAMID='${streamId}' make ffmpeg-srt-bbb-remote`,
    srt: `srt://${CLOUD_INGEST_HOST}:9000?mode=caller&streamid=${streamId}`,
    'rtmp-server': `rtmp://${CLOUD_INGEST_HOST}:1935/${namespace}`,
    'rtmp-key': token,
    namespace
  }
  for (const code of document.querySelectorAll<HTMLElement>('[data-cloud-ingest]')) {
    code.textContent = commands[code.dataset.cloudIngest ?? ''] ?? code.textContent
  }
}

import { MoqSession } from 'moq-wasm'
import 'moq-wasm/element'
import { formatLiveStats } from 'moq-wasm/media'
import 'moq-wasm/media/player.css'
import { connectOptions } from '../../../utils/access'
import { element, parseTrackNamespace, setStatusText, initializeMediaExamplePage } from '../../../utils/page'
import { setUpCatalogPicker } from '../catalogPicker'
import { startPageTelemetry } from '../../../utils/pageTelemetry'

let session: MoqSession | undefined
const form = element<HTMLFormElement>('form')
const stage = element<HTMLElementTagNameMap['moq-player']>('stage')
stage.addEventListener('statechange', renderPlayer)
stage.addEventListener('liveframe', renderStats)
startPageTelemetry('media-subscriber', () => form.url.value)
const catalogPicker = setUpCatalogPicker(() => session, form)

function renderPlayer(): void {
  const state = stage.player?.state
  stage.toggleAttribute('data-started', state?.started ?? false)
  if (state?.started) {
    setStatusText('subscriber-playback-status', state.playbackStatus.text)
  }
}

function renderStats(): void {
  const stats = stage.player?.stats()
  setStatusText(
    'subscriber-receive-status',
    `受信した映像 Object: ${stats?.videoObjects ?? 0}、音声 Object: ${stats?.audioObjects ?? 0}`
  )
  element('playout-stats').textContent =
    !stats || (stats.bufferMs === undefined && stats.frameSize === undefined)
      ? 'メディアを待っています'
      : formatLiveStats(stats)
}

function initializeStatuses(): void {
  setStatusText('subscriber-connection-status', '未接続')
  setStatusText('catalog-track-status', 'catalog は未取得です')
  setStatusText('subscriber-track-status', 'Subscribe していません')
  setStatusText('subscriber-receive-status', 'メディアの Object を待っています')
  setStatusText('subscriber-playback-status', '再生前')
}

element('sendSubscribeBtn').addEventListener('click', () => {
  const { video, audio } = catalogPicker.pick
  if (!session) {
    setStatusText('subscriber-track-status', '先に接続してください')
    return
  }
  if (!video.selected) {
    setStatusText('catalog-track-status', '先に catalog から映像トラックを選んでください')
    return
  }
  const description = `video=${video.selected.name}, audio=${audio.selected?.name ?? 'none'}`
  // Without the picked tracks, the player subscribes the catalog itself and picks its own.
  stage.tracks = { video: [video.selected], audio: audio.selected ? [audio.selected] : [] }
  stage.setAttribute('namespace', parseTrackNamespace(form['subscribe-track-namespace'].value).join('/'))
  stage.session = session
  setStatusText('subscriber-track-status', `Subscribe しました: ${description}`)
})

element('closeBtn').addEventListener('click', async () => {
  // Unsubscribes before the session closes; the element then disposes the stopped player.
  await stage.player?.stop()
  stage.session = undefined
  session?.close()
  session = undefined
  catalogPicker.reset()
  initializeStatuses()
  renderStats()
  stage.removeAttribute('data-started')
  setStatusText('subscriber-connection-status', '切断しました')
  setStatusText('catalog-track-status', '切断しました')
})

element('connectBtn').addEventListener('click', async () => {
  const url = form.url.value
  session = await MoqSession.connect(url, connectOptions())
  setStatusText('subscriber-connection-status', `接続しました: ${url}`)
})

initializeMediaExamplePage('subscribe-track-namespace')
initializeStatuses()

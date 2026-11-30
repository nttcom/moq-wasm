import { MoqSession } from 'moq-wasm'
import 'moq-wasm/element'
import 'moq-wasm/media/player.css'
import { connectOptions } from '../../../utils/access'
import { element, parseTrackNamespace, setStatusText, initializeMediaExamplePage } from '../../../utils/page'
import { setUpCatalogPicker } from '../catalogPicker'
import { startPageTelemetry } from '../../../utils/pageTelemetry'
import { t } from '../../../utils/i18n'
import { formatLiveStats, showPlayerStatus } from '../../../utils/playerStatus'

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
    showPlayerStatus(element('subscriber-playback-status'), state.playbackStatus)
  }
}

function renderStats(): void {
  const stats = stage.player?.stats()
  setStatusText(
    'subscriber-receive-status',
    t(
      `受信した映像 Object: ${stats?.videoObjects ?? 0}、音声 Object: ${stats?.audioObjects ?? 0}`,
      `Received video objects: ${stats?.videoObjects ?? 0}, audio objects: ${stats?.audioObjects ?? 0}`
    )
  )
  element('playout-stats').textContent =
    !stats || (stats.bufferMs === undefined && stats.frameSize === undefined)
      ? t('メディアを待っています', 'Waiting for media')
      : formatLiveStats(stats)
}

function initializeStatuses(): void {
  setStatusText('subscriber-connection-status', t('未接続', 'Not connected'))
  setStatusText('catalog-track-status', t('catalog は未取得です', 'Catalog not loaded yet'))
  setStatusText('subscriber-track-status', t('Subscribe していません', 'Subscription idle'))
  setStatusText('subscriber-receive-status', t('メディアの Object を待っています', 'Waiting for media objects'))
  setStatusText('subscriber-playback-status', t('再生前', 'Playback idle'))
}

element('sendSubscribeBtn').addEventListener('click', () => {
  const { video, audio } = catalogPicker.pick
  if (!session) {
    setStatusText('subscriber-track-status', t('先に接続してください', 'Connect first'))
    return
  }
  if (!video.selected) {
    setStatusText(
      'catalog-track-status',
      t('先に catalog から映像トラックを選んでください', 'Select a video track from catalog first')
    )
    return
  }
  const description = `video=${video.selected.name}, audio=${audio.selected?.name ?? 'none'}`
  // Without the picked tracks, the player subscribes the catalog itself and picks its own.
  stage.tracks = { video: [video.selected], audio: audio.selected ? [audio.selected] : [] }
  stage.setAttribute('namespace', parseTrackNamespace(form['subscribe-track-namespace'].value).join('/'))
  stage.session = session
  setStatusText('subscriber-track-status', t(`Subscribe しました: ${description}`, `Subscribed ${description}`))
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
  setStatusText('subscriber-connection-status', t('切断しました', 'Disconnected'))
  setStatusText('catalog-track-status', t('切断しました', 'Disconnected'))
})

element('connectBtn').addEventListener('click', async () => {
  const url = form.url.value
  session = await MoqSession.connect(url, connectOptions())
  setStatusText('subscriber-connection-status', t(`接続しました: ${url}`, `Connected: ${url}`))
})

initializeMediaExamplePage('subscribe-track-namespace')
initializeStatuses()

import { MoqSession } from 'moq-wasm'
import { connectOptions } from '../../../utils/access'
import { type LocalBroadcast, type LocalSource, createBroadcast, rnnoise } from 'moq-wasm/media'
import { buildVideoEncoding } from '../videoEncoding'
import {
  element,
  getErrorMessage,
  initializeMediaExamplePage,
  parseTrackNamespace,
  setStatusText
} from '../../../utils/page'
import { startPageTelemetry } from '../../../utils/pageTelemetry'
import { t } from '../../../utils/i18n'

const form = document.getElementById('form') as HTMLFormElement
const noiseSuppression = element<HTMLInputElement>('noiseSuppression')
const audioDatagram = element<HTMLInputElement>('audioDatagram')
const audioDred = element<HTMLInputElement>('audioDred')
audioDatagram.addEventListener('change', () => {
  audioDred.disabled = !audioDatagram.checked
  audioDred.checked &&= audioDatagram.checked
})
startPageTelemetry('media-publisher', () => form.url.value)
let mediaStream: MediaStream | undefined
let session: MoqSession | undefined
let broadcast: LocalBroadcast | undefined
let camera: LocalSource | undefined
let videoMuted = false
let screenShare: LocalSource | undefined

setInterval(showEncodeStatus, 1000)

function initializeStatuses(): void {
  setStatusText('publisher-connection-status', t('未接続', 'Not connected'))
  setStatusText('publisher-capture-status', t('キャプチャ前', 'Capture idle'))
  setStatusText('publisher-send-status', t('Publish していません', 'Not publishing'))
}

/// What the camera's encoders output over the last second: a track nobody
/// subscribes to is not encoded.
function showEncodeStatus(): void {
  const video = camera?.stats().video
  if (!video) {
    setStatusText('publisher-encode-status', '-')
    return
  }
  const tracks = { camera: video, ...video.renditions }
  setStatusText(
    'publisher-encode-status',
    Object.entries(tracks)
      .map(([name, { encodedKbps }]) => `${name} ${Math.round(encodedKbps)} kbps`)
      .join(' / ')
  )
}

async function connect(): Promise<void> {
  await close()
  const url = form.url.value
  session = await MoqSession.connect(url, connectOptions())
  setStatusText('publisher-connection-status', t(`接続しました: ${url}`, `Connected: ${url}`))
}

async function startCapture(): Promise<void> {
  setStatusText('publisher-capture-status', t('カメラを要求しています', 'Requesting camera'))
  try {
    mediaStream = await navigator.mediaDevices.getUserMedia({
      audio: true,
      video: { width: { ideal: 1920 }, height: { ideal: 1080 } }
    })
  } catch (error) {
    setStatusText(
      'publisher-capture-status',
      t(`getUserMedia に失敗しました: ${getErrorMessage(error)}`, `getUserMedia failed: ${getErrorMessage(error)}`)
    )
    throw error
  }
  const video = document.getElementById('video') as HTMLVideoElement
  video.srcObject = mediaStream
  element<HTMLElement>('preview-stage').dataset.started = ''
  const settings = mediaStream.getVideoTracks()[0]?.getSettings() ?? {}
  const dimensions =
    typeof settings.width === 'number' && typeof settings.height === 'number'
      ? `${settings.width}x${settings.height}`
      : t('解像度不明', 'unknown resolution')
  setStatusText('publisher-capture-status', t(`メディア準備完了: ${dimensions}`, `Media ready: ${dimensions}`))
}

async function startPublishing(): Promise<void> {
  if (!session || !mediaStream) {
    setStatusText(
      'publisher-send-status',
      session ? t('メディアの準備ができていません', 'Media stream is not ready') : t('未接続', 'Not connected')
    )
    return
  }
  if (broadcast) {
    setStatusText('publisher-send-status', t('Publish は開始済みです', 'Publishing already started'))
    return
  }
  const namespace = parseTrackNamespace(form['publish-track-namespace'].value)
  broadcast = await createBroadcast(session, namespace, {
    onError: (error) =>
      setStatusText(
        'publisher-send-status',
        t(`Publish に失敗しました: ${getErrorMessage(error)}`, `Publish failed: ${getErrorMessage(error)}`)
      )
  })
  camera = await broadcast.addSource('camera', {
    label: 'Camera',
    stream: mediaStream,
    ...buildVideoEncoding(mediaStream),
    renditions: [{ name: 'low', label: 'Low', scaleResolutionDownBy: 4, bitrate: 150_000, framerate: 15 }],
    audioProcessor: noiseSuppression.checked ? rnnoise : undefined,
    audioDelivery: audioDatagram.checked ? 'datagram' : 'stream',
    dred: audioDred.checked
  })
  audioDatagram.disabled = true
  audioDred.disabled = true
  setStatusText(
    'publisher-send-status',
    t(`Publish を開始しました: ${namespace.join('/')}`, `Publishing started: ${namespace.join('/')}`)
  )
}

async function toggleVideoMute(): Promise<void> {
  if (!camera) {
    setStatusText('publisher-send-status', t('Publish していません', 'Not publishing'))
    return
  }
  videoMuted = !videoMuted
  await camera.setMuted('video', videoMuted)
  setStatusText(
    'publisher-send-status',
    videoMuted ? t('映像をミュートしました', 'Video muted') : t('映像のミュートを解除しました', 'Video unmuted')
  )
}

async function switchNoiseSuppression(): Promise<void> {
  if (!camera) {
    return
  }
  await camera.setAudioProcessor(noiseSuppression.checked ? rnnoise : undefined)
  setStatusText(
    'publisher-send-status',
    noiseSuppression.checked
      ? t('ノイズ抑制（RNNoise）をオンにしました', 'Noise suppression (RNNoise) on')
      : t('ノイズ抑制をオフにしました', 'Noise suppression off')
  )
}

async function toggleScreenShare(): Promise<void> {
  if (!broadcast) {
    setStatusText('publisher-send-status', t('Publish していません', 'Not publishing'))
    return
  }
  if (screenShare) {
    await stopScreenShare()
    return
  }
  screenShare = await broadcast.addSource('screen', {
    label: 'Screen',
    display: true,
    ...buildVideoEncoding(new MediaStream())
  })
  // The browser's own stop button ends the capture without a click here.
  screenShare.listen({
    onEnded: () => {
      screenShare = undefined
      setStatusText('publisher-send-status', t('画面共有を停止しました', 'Screen share stopped'))
    }
  })
  setStatusText('publisher-send-status', t('画面を共有しています', 'Sharing screen'))
}

async function stopScreenShare(): Promise<void> {
  if (!screenShare) {
    return
  }
  screenShare = undefined
  await broadcast?.removeSource('screen')
  setStatusText('publisher-send-status', t('画面共有を停止しました', 'Screen share stopped'))
}

async function close(): Promise<void> {
  videoMuted = false
  await stopScreenShare()
  await broadcast?.close()
  broadcast = undefined
  camera = undefined
  audioDatagram.disabled = false
  audioDred.disabled = !audioDatagram.checked
  session?.close()
  session = undefined
  initializeStatuses()
}

function onClick(id: string, action: () => Promise<void>, statusId: string): void {
  document.getElementById(id)?.addEventListener('click', () => {
    action().catch((error: unknown) => {
      console.error(error)
      setStatusText(statusId, t(`失敗しました: ${getErrorMessage(error)}`, `Failed: ${getErrorMessage(error)}`))
    })
  })
}

initializeMediaExamplePage('publish-track-namespace')
initializeStatuses()
onClick('connectBtn', connect, 'publisher-connection-status')
onClick('startGetUserMediaBtn', startCapture, 'publisher-capture-status')
onClick('publishBtn', startPublishing, 'publisher-send-status')
onClick('muteVideoBtn', toggleVideoMute, 'publisher-send-status')
onClick('shareScreenBtn', toggleScreenShare, 'publisher-send-status')
noiseSuppression.addEventListener('change', () => {
  switchNoiseSuppression().catch((error: unknown) => {
    console.error(error)
    setStatusText(
      'publisher-send-status',
      t(`失敗しました: ${getErrorMessage(error)}`, `Failed: ${getErrorMessage(error)}`)
    )
  })
})
onClick(
  'closeBtn',
  async () => {
    await close()
    setStatusText('publisher-connection-status', t('切断しました', 'Disconnected'))
  },
  'publisher-connection-status'
)

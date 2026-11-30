import { MoqSession } from 'moq-wasm'
import { connectOptions } from '../../../utils/access'
import { type LocalBroadcast, type LocalSource, createBroadcast } from 'moq-wasm/media'
import { buildVideoEncoding } from '../videoEncoding'
import {
  element,
  getErrorMessage,
  initializeMediaExamplePage,
  parseTrackNamespace,
  setStatusText
} from '../../../utils/page'
import { startPageTelemetry } from '../../../utils/pageTelemetry'

const form = document.getElementById('form') as HTMLFormElement
startPageTelemetry('media-publisher', () => form.url.value)
let mediaStream: MediaStream | undefined
let session: MoqSession | undefined
let broadcast: LocalBroadcast | undefined
let camera: LocalSource | undefined
let videoMuted = false
let screenShare: LocalSource | undefined

setInterval(showEncodeStatus, 1000)

function initializeStatuses(): void {
  setStatusText('publisher-connection-status', '未接続')
  setStatusText('publisher-capture-status', 'キャプチャ前')
  setStatusText('publisher-send-status', 'Publish していません')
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
  setStatusText('publisher-connection-status', `接続しました: ${url}`)
}

async function startCapture(): Promise<void> {
  setStatusText('publisher-capture-status', 'カメラを要求しています')
  try {
    mediaStream = await navigator.mediaDevices.getUserMedia({
      audio: true,
      video: { width: { ideal: 1920 }, height: { ideal: 1080 } }
    })
  } catch (error) {
    setStatusText('publisher-capture-status', `getUserMedia に失敗しました: ${getErrorMessage(error)}`)
    throw error
  }
  const video = document.getElementById('video') as HTMLVideoElement
  video.srcObject = mediaStream
  element<HTMLElement>('preview-stage').dataset.started = ''
  const settings = mediaStream.getVideoTracks()[0]?.getSettings() ?? {}
  const dimensions =
    typeof settings.width === 'number' && typeof settings.height === 'number'
      ? `${settings.width}x${settings.height}`
      : '解像度不明'
  setStatusText('publisher-capture-status', `メディア準備完了: ${dimensions}`)
}

async function startPublishing(): Promise<void> {
  if (!session || !mediaStream) {
    setStatusText('publisher-send-status', session ? 'メディアの準備ができていません' : '未接続')
    return
  }
  if (broadcast) {
    setStatusText('publisher-send-status', 'Publish は開始済みです')
    return
  }
  const namespace = parseTrackNamespace(form['publish-track-namespace'].value)
  broadcast = await createBroadcast(session, namespace, {
    onError: (error) => setStatusText('publisher-send-status', `Publish に失敗しました: ${getErrorMessage(error)}`)
  })
  camera = await broadcast.addSource('camera', {
    label: 'Camera',
    stream: mediaStream,
    ...buildVideoEncoding(mediaStream),
    renditions: [{ name: 'low', label: 'Low', scaleResolutionDownBy: 4, bitrate: 150_000, framerate: 15 }]
  })
  setStatusText('publisher-send-status', `Publish を開始しました: ${namespace.join('/')}`)
}

async function toggleVideoMute(): Promise<void> {
  if (!camera) {
    setStatusText('publisher-send-status', 'Publish していません')
    return
  }
  videoMuted = !videoMuted
  await camera.setMuted('video', videoMuted)
  setStatusText('publisher-send-status', videoMuted ? '映像をミュートしました' : '映像のミュートを解除しました')
}

async function toggleScreenShare(): Promise<void> {
  if (!broadcast) {
    setStatusText('publisher-send-status', 'Publish していません')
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
      setStatusText('publisher-send-status', '画面共有を停止しました')
    }
  })
  setStatusText('publisher-send-status', '画面を共有しています')
}

async function stopScreenShare(): Promise<void> {
  if (!screenShare) {
    return
  }
  screenShare = undefined
  await broadcast?.removeSource('screen')
  setStatusText('publisher-send-status', '画面共有を停止しました')
}

async function close(): Promise<void> {
  videoMuted = false
  await stopScreenShare()
  await broadcast?.close()
  broadcast = undefined
  camera = undefined
  session?.close()
  session = undefined
  initializeStatuses()
}

function onClick(id: string, action: () => Promise<void>, statusId: string): void {
  document.getElementById(id)?.addEventListener('click', () => {
    action().catch((error: unknown) => {
      console.error(error)
      setStatusText(statusId, `失敗しました: ${getErrorMessage(error)}`)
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
onClick(
  'closeBtn',
  async () => {
    await close()
    setStatusText('publisher-connection-status', '切断しました')
  },
  'publisher-connection-status'
)

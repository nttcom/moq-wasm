import { MoqSession } from 'moq-wasm'
import { type LocalBroadcast, createBroadcast } from 'moq-wasm/media'
import { element, getErrorMessage, setStatusText } from '../../../utils/page'
import { startPageTelemetry } from '../../../utils/pageTelemetry'
import { setUpRelayUrlControls } from '../../../utils/relayPicker'
import { connectOptions } from '../../../utils/access'
import { buildVideoEncoding } from '../../media/videoEncoding'
import { randomName } from '../../../utils/randomName'
import { type TranslationRequest, broadcastNamespace, requestTranslation, viewerUrl } from '../liveTranslate'
import { t } from '../../../utils/i18n'

const COPIED_LABEL_MS = 1_500

const broadcastId = randomName()
const urlInput = element<HTMLInputElement>('url')
let mediaStream: MediaStream | undefined
let session: MoqSession | undefined
let broadcast: LocalBroadcast | undefined
let translation: TranslationRequest | undefined

startPageTelemetry('live-translate-streamer', () => urlInput.value)
setUpRelayUrlControls(urlInput, element('urlPresets'))
element<HTMLElement>('broadcast-id').textContent = broadcastId
element<HTMLButtonElement>('copyBroadcastIdBtn').addEventListener(
  'click',
  (event) => void copyText(event.currentTarget as HTMLButtonElement, broadcastId)
)
element<HTMLButtonElement>('copyViewerLinkBtn').addEventListener(
  'click',
  (event) => void copyText(event.currentTarget as HTMLButtonElement, element<HTMLAnchorElement>('viewer-link').href)
)
const startButton = element<HTMLButtonElement>('startBtn')
startButton.addEventListener('click', () => void startBroadcast())
// Disabled in the markup: this module runs only once `access` has a token, and a click before that is lost.
startButton.disabled = false
element<HTMLButtonElement>('stopBtn').addEventListener('click', () => void stopBroadcast())

async function startBroadcast(): Promise<void> {
  try {
    await stopBroadcast()
    const url = urlInput.value.trim()
    setStatusText('streamer-status', t('カメラとマイクを要求しています', 'Requesting camera and microphone'))
    mediaStream = await navigator.mediaDevices.getUserMedia({
      audio: true,
      video: { width: { ideal: 1280 }, height: { ideal: 720 } }
    })
    element<HTMLVideoElement>('preview').srcObject = mediaStream
    element<HTMLElement>('preview-stage').dataset.started = ''
    session = await MoqSession.connect(url, connectOptions())
    const namespace = broadcastNamespace(broadcastId)
    broadcast = await createBroadcast(session, namespace, {
      onError: (error) =>
        setStatusText(
          'streamer-status',
          t(`Publish に失敗しました: ${getErrorMessage(error)}`, `Publish failed: ${getErrorMessage(error)}`)
        )
    })
    await broadcast.addSource('camera', {
      label: 'Camera',
      stream: mediaStream,
      ...buildVideoEncoding(mediaStream)
    })
    translation = await requestTranslation(url)
    setStatusText(
      'streamer-status',
      [t(`${namespace.join('/')} を配信中`, `Broadcasting ${namespace.join('/')}`), translation.notice]
        .filter((text) => text !== undefined)
        .join(' / ')
    )
    showViewerLink(viewerUrl(broadcastId, url))
  } catch (error) {
    translation?.release()
    translation = undefined
    setStatusText('streamer-status', t(`失敗しました: ${getErrorMessage(error)}`, `Failed: ${getErrorMessage(error)}`))
  }
}

async function stopBroadcast(): Promise<void> {
  const stopped = broadcast !== undefined || session !== undefined
  await broadcast?.close()
  broadcast = undefined
  session?.close()
  session = undefined
  translation?.release()
  translation = undefined
  for (const track of mediaStream?.getTracks() ?? []) {
    track.stop()
  }
  mediaStream = undefined
  delete element<HTMLElement>('preview-stage').dataset.started
  if (stopped) {
    setStatusText('streamer-status', t('停止しました', 'Stopped'))
  }
}

function showViewerLink(url: string): void {
  const link = element<HTMLAnchorElement>('viewer-link')
  link.href = url
  link.textContent = url
  element<HTMLElement>('viewer-link-section').hidden = false
}

/// Shows the copied state in the button's `.label` only, so its icon stays.
async function copyText(button: HTMLButtonElement, text: string): Promise<void> {
  const labelElement = button.querySelector('.label') ?? button
  const label = (button.dataset.label ??= labelElement.textContent ?? '')
  try {
    await navigator.clipboard.writeText(text)
    labelElement.textContent = t('コピーしました', 'Copied')
    setTimeout(() => (labelElement.textContent = label), COPIED_LABEL_MS)
  } catch (error) {
    setStatusText(
      'streamer-status',
      t(`コピーに失敗しました: ${getErrorMessage(error)}`, `Copy failed: ${getErrorMessage(error)}`)
    )
  }
}

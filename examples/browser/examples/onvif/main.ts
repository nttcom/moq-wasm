import { MoqSession } from 'moq-wasm'
import { connectOptions, temporaryAppToken, temporaryAppsUrl, withNamespaceRoot } from '../../utils/access'
import type { TrackWriter } from 'moq-wasm'
import { startPageTelemetry } from '../../utils/pageTelemetry'
import { formatPlayerStatus, showLiveStats } from '../../utils/playerStatus'
import 'moq-wasm/element'
import { LOAD_BALANCED_RELAY_PRESET, relayUrlFromQuery } from '../../utils/relayPresets'
import { createRelayPicker } from '../../utils/relayPicker'
import { icon } from '../../utils/icon'
import { element, getErrorMessage, parseTrackNamespace } from '../../utils/page'
import { setUpTabs } from '../../utils/tabs'
import 'moq-wasm/media/player.css'
import 'moq-wasm/media/controls.css'
import { t } from '../../utils/i18n'

type CommandKind = 'absolute' | 'relative' | 'continuous' | 'stop' | 'center'

type FieldKey = 'pan' | 'tilt' | 'zoom' | 'speed'

type CommandPayload =
  | { type: 'stop' }
  | { type: 'center'; speed: number }
  | { type: 'absolute' | 'relative' | 'continuous'; pan: number; tilt: number; zoom: number; speed: number }

const MOVES: Record<string, { pan: number; tilt: number }> = {
  up: { pan: 0, tilt: 1 },
  down: { pan: 0, tilt: -1 },
  left: { pan: -1, tilt: 0 },
  right: { pan: 1, tilt: 0 }
}

const CONTROLLER_SPEED = 0.5

const COMMANDS: Array<{ type: CommandKind; label: string; disabled?: FieldKey[] }> = [
  { type: 'absolute', label: 'AbsoluteMove' },
  { type: 'relative', label: 'RelativeMove' },
  { type: 'continuous', label: 'ContinuousMove' },
  { type: 'stop', label: 'Stop', disabled: ['pan', 'tilt', 'zoom', 'speed'] },
  { type: 'center', label: 'Center', disabled: ['pan', 'tilt', 'zoom'] }
]

const FIELD_LABELS: Record<FieldKey, string> = {
  pan: t('パン', 'Pan'),
  tilt: t('チルト', 'Tilt'),
  zoom: t('ズーム', 'Zoom'),
  speed: t('速度', 'Speed')
}

const DEFAULT_VALUES: Record<FieldKey, number> = {
  pan: 0,
  tilt: 0,
  zoom: 0,
  speed: 1
}

let session: MoqSession | undefined
let relayUrl = relayUrlFromQuery() ?? LOAD_BALANCED_RELAY_PRESET.value
const stage = element<HTMLElementTagNameMap['moq-player']>('stage')
stage.addEventListener('statechange', renderPlayer)
stage.addEventListener('liveframe', renderVideoStats)
stage.addEventListener('error', () => updateStatus('status', t('再生に失敗しました', 'playback failed'), false))
startPageTelemetry('onvif', () => relayUrl)
let commandWriter: TrackWriter | undefined
// Commands go out one at a time so a Stop never overtakes the move it ends.
let commandQueue: Promise<void> = Promise.resolve()
let activeMove: string | null = null

function renderPlayer(): void {
  const state = stage.player?.state
  stage.toggleAttribute('data-started', state?.started ?? false)
  if (state) {
    const { catalogStatus, playbackStatus, rewindStatus } = state
    element('playback-status').textContent = [playbackStatus, rewindStatus, catalogStatus]
      .map(formatPlayerStatus)
      .join(' · ')
  }
}

function renderVideoStats(): void {
  const stats = stage.player?.stats()
  if (stats) {
    showLiveStats(element('video-stats'), stats)
  }
}

function updateStatus(id: 'status' | 'command-state', label: string, ok: boolean): void {
  const pill = element(id)
  pill.innerHTML = `<span></span>${label}`
  const dot = pill.querySelector('span')
  if (dot instanceof HTMLElement) {
    dot.style.background = ok ? 'var(--success)' : 'var(--warning)'
  }
}

function showLiveView(live: boolean): void {
  element<HTMLElement>('connect-view').hidden = live
  element<HTMLElement>('live-view').hidden = !live
}

function showConnectError(message: string | null): void {
  const error = element<HTMLElement>('connect-error')
  error.textContent = message ?? ''
  error.hidden = message === null
}

function inputValue(id: string): string {
  return element<HTMLInputElement>(id).value
}

function readField(row: HTMLElement, field: FieldKey): number {
  const input = row.querySelector<HTMLInputElement>(`input[data-field="${field}"]`)
  if (!input) return DEFAULT_VALUES[field]
  const raw = Number(input.value)
  const value = Number.isFinite(raw) ? raw : DEFAULT_VALUES[field]
  const rounded = Math.round(value * 10) / 10
  input.value = rounded.toFixed(1)
  return rounded
}

function enqueueCommand(payload: CommandPayload): void {
  commandQueue = commandQueue
    .then(() => sendPayload(payload))
    .catch((err) => {
      console.error(err)
      updateStatus('status', t('コマンド送信に失敗しました', 'command send failed'), false)
    })
}

async function sendPayload(payload: CommandPayload): Promise<void> {
  if (!commandWriter) {
    updateStatus('status', t('未接続', 'not connected'), false)
    return
  }
  const bytes = new TextEncoder().encode(JSON.stringify(payload))
  if ((await commandWriter.writeGroup(bytes)) === undefined) {
    updateStatus('command-state', t('カメラを購読していません', 'camera not subscribed'), false)
    return
  }
  updateStatus('status', t(`${payload.type} を送信しました`, `sent ${payload.type}`), true)
}

function sendCommand(command: CommandKind, row: HTMLElement): void {
  const pan = readField(row, 'pan')
  const tilt = readField(row, 'tilt')
  const zoom = readField(row, 'zoom')
  const speed = readField(row, 'speed')

  const payload: CommandPayload =
    command === 'stop'
      ? { type: 'stop' }
      : command === 'center'
        ? { type: 'center', speed }
        : { type: command, pan, tilt, zoom, speed }
  enqueueCommand(payload)
}

function buildCommandUI(): void {
  const grid = element('command-grid')
  grid.innerHTML = ''

  for (const command of COMMANDS) {
    const row = document.createElement('div')
    row.className = 'command'

    const header = document.createElement('div')
    header.className = 'command-header'

    const title = document.createElement('div')
    title.className = 'command-title'
    title.textContent = command.label

    const button = document.createElement('button')
    button.type = 'button'
    button.append(icon('send'), t('送信', 'Send'))
    button.addEventListener('click', () => sendCommand(command.type, row))

    header.append(title, button)

    const inputs = document.createElement('div')
    inputs.className = 'command-inputs'

    const disabledFields = new Set(command.disabled ?? [])
    ;(Object.keys(FIELD_LABELS) as FieldKey[]).forEach((field) => {
      const label = document.createElement('label')
      label.textContent = FIELD_LABELS[field]

      const input = document.createElement('input')
      input.type = 'number'
      input.step = '0.1'
      input.inputMode = 'decimal'
      input.value = DEFAULT_VALUES[field].toFixed(1)
      input.dataset.field = field
      if (disabledFields.has(field)) {
        input.disabled = true
      }
      label.appendChild(input)
      inputs.appendChild(label)
    })

    row.append(header, inputs)
    grid.appendChild(row)
  }
}

function pressMove(move: string): void {
  if (activeMove === move || !commandWriter) return
  activeMove = move
  enqueueCommand({ type: 'continuous', ...MOVES[move], zoom: 0, speed: CONTROLLER_SPEED })
}

function releaseMove(move: string | null = activeMove): void {
  if (activeMove === null || activeMove !== move) return
  activeMove = null
  if (commandWriter) enqueueCommand({ type: 'stop' })
}

function setUpController(): void {
  document.querySelectorAll<HTMLButtonElement>('[data-move]').forEach((button) => {
    const move = button.dataset.move ?? ''
    button.addEventListener('pointerdown', (event) => {
      event.preventDefault()
      button.setPointerCapture(event.pointerId)
      pressMove(move)
    })
    button.addEventListener('lostpointercapture', () => releaseMove(move))
  })

  element('center-btn').addEventListener('click', () => {
    releaseMove()
    enqueueCommand({ type: 'center', speed: CONTROLLER_SPEED })
  })

  window.addEventListener('blur', () => releaseMove())
}

function setUpPtzTabs(): void {
  setUpTabs(element('ptz-tabs'), (tab) => {
    releaseMove()
    element<HTMLElement>('ptz-panel-controller').hidden = tab !== 'controller'
    element<HTMLElement>('ptz-panel-commands').hidden = tab !== 'commands'
  })
}

async function connect(): Promise<void> {
  const url = relayUrl
  const publishNamespace = parseTrackNamespace(inputValue('publish-namespace'))
  const subscribeNamespace = parseTrackNamespace(inputValue('subscribe-namespace'))
  const commandTrack = inputValue('command-track')

  if (!publishNamespace.length || !subscribeNamespace.length) {
    showConnectError(t('詳細設定で namespace を設定してください。', 'Set the namespaces in Advanced settings.'))
    return
  }

  await disconnect()
  const connected = await MoqSession.connect(url, connectOptions())
  session = connected
  void connected.closed.then(() => {
    if (session === connected) {
      void disconnect().then(() =>
        showConnectError(t('Relay が接続を閉じました。', 'The relay closed the connection.'))
      )
    }
  })
  await connected.announce(publishNamespace)
  // Only the newest command matters to a camera that subscribes later.
  const writer = await connected.publishTrack(publishNamespace, commandTrack, { retentionMs: 0 })
  commandWriter = writer
  element<HTMLFieldSetElement>('ptz-controls').disabled = false
  void followCameraSubscriptions(writer)
  element('live-relay').textContent = url
  showLiveView(true)
  updateStatus('status', t('接続中', 'connected'), true)
  stage.setAttribute('namespace', subscribeNamespace.join('/'))
  stage.session = connected
}

async function followCameraSubscriptions(writer: TrackWriter): Promise<void> {
  while (await writer.nextSubscriber()) {
    if (commandWriter === writer) updateStatus('command-state', t('準備完了', 'ready'), true)
  }
}

async function disconnect(): Promise<void> {
  releaseMove()
  await commandQueue
  // Unsubscribes before the session closes; the element then disposes the stopped player.
  await stage.player?.stop()
  stage.session = undefined
  const closing = session
  session = undefined
  commandWriter = undefined
  closing?.close()
  element<HTMLFieldSetElement>('ptz-controls').disabled = true
  updateStatus('command-state', t('カメラを待機中', 'waiting for camera'), false)
  showLiveView(false)
  showConnectError(null)
}

const connectButton = element<HTMLButtonElement>('connect-btn')
const connectLabel = element('connect-label')
connectButton.addEventListener('click', async () => {
  connectButton.disabled = true
  connectLabel.textContent = t('接続中…', 'Connecting…')
  try {
    await connect()
  } catch (err) {
    console.error(err)
    if (element<HTMLElement>('live-view').hidden) {
      await disconnect().catch(console.error)
      showConnectError(t(`接続に失敗しました: ${getErrorMessage(err)}`, `Connection failed: ${getErrorMessage(err)}`))
    } else {
      updateStatus('status', t('再生に失敗しました', 'playback failed'), false)
    }
  } finally {
    connectButton.disabled = false
    connectLabel.textContent = t('接続', 'Connect')
  }
})

element('disconnect-btn').addEventListener('click', () => {
  disconnect().catch((err) => {
    console.error(err)
  })
})

buildCommandUI()
createRelayPicker(element('relay-picker'), relayUrl, (url) => {
  relayUrl = url
})
setUpPtzTabs()
setUpController()
showTemporaryCameraCommand()

/// In temporary mode the camera publishes under the page's app with the page's token, which
/// ingest-gateway renews at the temporary-apps service.
function showTemporaryCameraCommand(): void {
  const token = temporaryAppToken()
  if (!token) {
    return
  }
  const namespace = (path: string) => withNamespaceRoot(['anon', 'onvif', path]).join('/')
  element('cloud-onvif-command').textContent = [
    'RELAY=https://relay-1.moqt.research.skyway.io:443',
    '',
    'ONVIF_MOQT_URL=$RELAY \\',
    `  ONVIF_AUTH_TOKEN='${token}' \\`,
    `  ONVIF_TEMPORARY_APPS_URL=${temporaryAppsUrl()} \\`,
    `  ONVIF_PUBLISH_NAMESPACE=${namespace('client')} \\`,
    `  ONVIF_SUBSCRIBE_NAMESPACE=${namespace('viewer')} \\`,
    '  make onvif',
    'make browser'
  ].join('\n')
}

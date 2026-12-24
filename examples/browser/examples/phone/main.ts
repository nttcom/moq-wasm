import { MoqSession } from 'moq-wasm'
import { PhoneCall, type PhoneCallState } from 'moq-wasm/media'
import { offeredVersions } from '../../utils/moqtVersion'
import { answerError } from '../../utils/json'
import { element, getErrorMessage, setStatusText } from '../../utils/page'
import { pageRoomId } from '../../utils/roomId'
import { setUpRelayUrlControls } from '../../utils/relayPicker'
import { randomName } from '../../utils/randomName'
import { urlFromQuery } from '../../utils/serviceUrl'
import { startPageTelemetry } from '../../utils/pageTelemetry'
import { type Incoming, parseIncoming, parsePhoneToken, parsePlacedCall } from './phoneWire'
import { t } from '../../utils/i18n'

const DEFAULT_APP_SERVER_URL = 'http://127.0.0.1:8097'
const AUDIO_STATS_MS = 1_000

type Joined = { session: MoqSession; namespace: string[] }

const STATE_LABELS: Record<PhoneCallState, string> = {
  dialing: t('発信中', 'Dialing'),
  ringing: t('呼び出し中', 'Ringing'),
  answered: t('通話中', 'In call'),
  ended: t('終了', 'Ended')
}

const urlInput = element<HTMLInputElement>('url')
const joinButton = element<HTMLButtonElement>('joinBtn')
const callButton = element<HTMLButtonElement>('callBtn')
const hangUpButton = element<HTMLButtonElement>('hangUpBtn')
const numberInput = element<HTMLInputElement>('number')
const incomingBox = element<HTMLElement>('incoming')
const stateText = element<HTMLElement>('state')
const audioText = element<HTMLElement>('audio')

startPageTelemetry('phone', () => urlInput.value.trim())
setUpRelayUrlControls(urlInput, element('urlPresets'))
const appServerUrl = (urlFromQuery(window.location.search, ['appServerUrl']) ?? DEFAULT_APP_SERVER_URL).replace(
  /\/+$/,
  ''
)
/// The room under the app: the gateway publishes its calls in `<room>/phone`.
const ROOM = `phone-example/${pageRoomId()}`
element('room').textContent = ROOM
const me = randomName()

let joined: Joined | undefined
let call: PhoneCall | undefined
let incoming: Incoming | undefined
let audioContext: AudioContext | undefined
let audioStats: ReturnType<typeof setInterval> | undefined

joinButton.addEventListener('click', () => void join())
element<HTMLFormElement>('dialForm').addEventListener('submit', (event) => {
  event.preventDefault()
  void dial(numberInput.value.trim())
})
element('answerBtn').addEventListener('click', () => void answer())
element('declineBtn').addEventListener('click', () => void decline())
hangUpButton.addEventListener('click', () => void call?.hangUp())
for (const key of document.querySelectorAll<HTMLButtonElement>('[data-digit]')) {
  key.addEventListener('click', () => void call?.sendDtmf(key.dataset.digit!))
}

async function appServer(path: string, body?: object): Promise<unknown> {
  const response = await fetch(`${appServerUrl}${path}`, {
    method: body ? 'POST' : 'GET',
    headers: body ? { 'content-type': 'application/json' } : undefined,
    body: body && JSON.stringify(body)
  })
  if (response.status === 204) {
    return undefined
  }
  const answer: unknown = await response.json()
  if (!response.ok) {
    throw new Error(`${path}: ${response.status} ${answerError(answer) ?? ''}`)
  }
  return answer
}

function valid<T>(path: string, parsed: T | undefined): T {
  if (parsed === undefined) {
    throw new Error(`${path}: the app server's answer is invalid`)
  }
  return parsed
}

/// Browsers start an AudioContext only on a user gesture, so every click that can lead to a call resumes it.
function resumeAudio(): AudioContext {
  audioContext ??= new AudioContext()
  void audioContext.resume()
  return audioContext
}

async function join(): Promise<void> {
  resumeAudio()
  joinButton.disabled = true
  setStatusText('status', t('接続しています', 'Connecting'))
  try {
    const { token, namespace } = valid('/token', parsePhoneToken(await appServer('/token', { room: ROOM })))
    const session = await MoqSession.connect(urlInput.value.trim(), { token, versions: offeredVersions() })
    joined = { session, namespace }
    setStatusText('status', t('接続中', 'Connected'))
    callButton.disabled = false
    void waitForCalls()
  } catch (error) {
    setStatusText(
      'status',
      t(`接続できません: ${getErrorMessage(error)}`, `Could not connect: ${getErrorMessage(error)}`)
    )
    joinButton.disabled = false
  }
}

/// The page's broadcast for one call, under the room.
function localNamespace(namespace: string[]): string[] {
  return [...namespace, me, 'call', crypto.randomUUID()]
}

async function dial(to: string): Promise<void> {
  if (!joined || call) {
    return
  }
  const { session, namespace } = joined
  const local = localNamespace(namespace)
  callButton.disabled = true
  try {
    const answer = await appServer('/calls', { to, room: ROOM, peer: local.join('/') })
    const placed = valid('/calls', parsePlacedCall(answer))
    await start(session, placed.namespace.split('/'), local)
  } catch (error) {
    showState('ended', getErrorMessage(error))
    callButton.disabled = false
  }
}

/// Long-polls the app server for the calls to the app's number.
async function waitForCalls(): Promise<void> {
  while (joined) {
    try {
      const answer = await appServer(`/incoming?room=${encodeURIComponent(ROOM)}`)
      if (answer !== undefined) {
        incoming = valid('/incoming', parseIncoming(answer))
        element('incomingFrom').textContent = incoming.from
        incomingBox.hidden = false
      }
    } catch (error) {
      setStatusText(
        'status',
        t(`着信を待てません: ${getErrorMessage(error)}`, `Could not wait for calls: ${getErrorMessage(error)}`)
      )
      await new Promise((resolve) => setTimeout(resolve, 2_000))
    }
  }
}

async function answer(): Promise<void> {
  if (!joined || !incoming || call) {
    return
  }
  const taken = incoming
  incoming = undefined
  incomingBox.hidden = true
  resumeAudio()
  const { session, namespace } = joined
  const local = localNamespace(namespace)
  await appServer('/answer', { call_id: taken.call_id, room: ROOM, peer: local.join('/') })
  await start(session, [...namespace, 'phone', taken.call_id], local)
}

async function decline(): Promise<void> {
  if (!incoming) {
    return
  }
  const declined = incoming
  incoming = undefined
  incomingBox.hidden = true
  await appServer('/decline', { call_id: declined.call_id })
}

async function start(session: MoqSession, callNamespace: string[], local: string[]): Promise<void> {
  call = await PhoneCall.join(session, { call: callNamespace, local, audio: true, audioContext: resumeAudio() })
  hangUpButton.disabled = false
  call.listen((state, reason) => {
    showState(state, reason)
    if (state === 'ended') {
      finished()
    }
  })
  audioStats = setInterval(showAudio, AUDIO_STATS_MS)
}

function finished(): void {
  call = undefined
  clearInterval(audioStats)
  hangUpButton.disabled = true
  callButton.disabled = !joined
  audioText.textContent = ''
  audioText.dataset.kbps = '0'
}

function showState(state: PhoneCallState, reason: string | undefined): void {
  stateText.dataset.state = state
  stateText.dataset.reason = reason ?? ''
  stateText.textContent = reason ? `${STATE_LABELS[state]}（${reason}）` : STATE_LABELS[state]
}

/// The phone's audio bitrate; the E2E test reads `data-kbps` to check the call carries sound.
function showAudio(): void {
  const kbps = [...(call?.phone.sources.values() ?? [])].reduce((sum, view) => sum + view.stats().receivedKbps.audio, 0)
  audioText.dataset.kbps = kbps.toFixed(0)
  audioText.textContent = t(`電話の音声 ${kbps.toFixed(0)} kbps`, `Phone audio ${kbps.toFixed(0)} kbps`)
}

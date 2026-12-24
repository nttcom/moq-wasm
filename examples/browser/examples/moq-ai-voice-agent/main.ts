import { MoqSession, type MoqSubscription } from 'moq-wasm'
import {
  type BroadcastWatch,
  type LocalBroadcast,
  type LocalSource,
  type SourceView,
  type StatusState,
  botNamespace,
  botTypeOf,
  createBroadcast,
  watchBroadcasts
} from 'moq-wasm/media'
import { connectOptions, withNamespaceRoot } from '../../utils/access'
import { pageRoomId } from '../../utils/roomId'
import { type BotOptionTable, RoomBotButton, botOptionTable } from '../../utils/roomBots'
import { element, getErrorMessage, setStatus, showBotStatus } from '../../utils/page'
import { startPageTelemetry } from '../../utils/pageTelemetry'
import { warnUnlessSessionClosed } from '../../utils/sessionClosed'
import { randomName } from '../../utils/randomName'
import { setUpRelayUrlControls } from '../../utils/relayPicker'
import {
  type TranscriptState,
  type TranscriptTurn,
  applyTranscriptTurn,
  emptyTranscriptState,
  isTranscriptRetraction,
  retractInterimTurns,
  transcriptTurns
} from './transcript'
import { ResponseLatency, formatLatency } from './responseLatency'
import { AcousticMonitor, type MeterElements } from './acoustic'
import { RewindControls, type RewindSnapshot } from './rewind'
import { type ReplayWindow, isTurnReplayable, replayWindow } from './rewindWindow'
import { lang, t } from '../../utils/i18n'
import { BotSettingsPanel } from './settingsPanel'

const ROOM = pageRoomId()
const ROOM_NAMESPACE = withNamespaceRoot(['anon', 'moq-ai-voice-agent', ROOM])
const BOT_TYPE = 'voice-agent'
const BOT_NAMESPACE = botNamespace(ROOM_NAMESPACE, BOT_TYPE)
const TRANSCRIPT_TRACK = 'transcript'

const urlInput = element<HTMLInputElement>('url')
const joinButton = element<HTMLButtonElement>('joinBtn')
const leaveButton = element<HTMLButtonElement>('leaveBtn')
const muteButton = element<HTMLButtonElement>('muteBtn')
const transcriptList = element<HTMLOListElement>('transcript')
const transcriptEmpty = element<HTMLParagraphElement>('transcript-empty')
const botPlayer = element<HTMLDivElement>('bot-player')
const settingsPanel = new BotSettingsPanel({
  section: element('bot-settings'),
  situationField: element('situation-field'),
  situationOptions: element('situation-options'),
  languageField: element('language-field'),
  languageOptions: element('language-options'),
  advanced: element('advanced-settings'),
  sttField: element('stt-field'),
  sttSelect: element('stt-select'),
  llmField: element('llm-field'),
  llmSelect: element('llm-select'),
  ttsField: element('tts-field'),
  ttsSelect: element('tts-select'),
  summary: element('bot-settings-summary')
})
const botButton = new RoomBotButton(BOT_TYPE, ROOM_NAMESPACE, element('botBtn'), element('bot-room'), {
  options: () => settingsPanel.options(),
  onChange: (presence, startedWith) => {
    settingsPanel.setLocked(presence === 'starting' || presence === 'present')
    settingsPanel.setStartedWith(presence === 'present' ? startedWith : undefined)
  }
})
const latencyOutput = element<HTMLOutputElement>('response-latency')

function meterElements(prefix: string): MeterElements {
  return {
    meter: element(`${prefix}-meter`),
    fill: element(`${prefix}-level-fill`),
    peak: element(`${prefix}-level-peak`),
    rms: element(`${prefix}-rms`),
    peakValue: element(`${prefix}-peak`),
    speaking: element(`${prefix}-speaking`)
  }
}

const acoustic = new AcousticMonitor({
  mic: meterElements('mic'),
  bot: meterElements('bot'),
  micWaveform: element('mic-waveform'),
  botWaveform: element('bot-waveform')
})
const rewindRuler = document.querySelector<HTMLElement>('.voice-agent-wave-ruler')
if (!rewindRuler) {
  throw new Error('missing element: .voice-agent-wave-ruler')
}
const rewindControls = new RewindControls(
  {
    container: element('rewind'),
    state: element('rewind-state'),
    offset: element('rewind-offset'),
    scrubber: element('rewind-scrubber'),
    back: element('rewind-back'),
    play: element('rewind-play'),
    live: element('rewind-live'),
    cursor: element('rewind-cursor'),
    edge: element('rewind-edge'),
    ruler: rewindRuler
  },
  (snapshot) => handleRewindUpdate(snapshot)
)

let session: MoqSession | undefined
let audioContext: AudioContext | undefined
let broadcast: LocalBroadcast | undefined
let microphone: LocalSource | undefined
let room: BroadcastWatch | undefined
let botView: SourceView | undefined
let transcript: Promise<MoqSubscription | undefined> = Promise.resolve(undefined)
let transcriptShown: TranscriptState = emptyTranscriptState()
let replayWindowState: ReplayWindow | undefined
let muted = false
const responseLatency = new ResponseLatency()

startPageTelemetry('moq-ai-voice-agent', () => urlInput.value.trim())
setUpRelayUrlControls(urlInput, element('urlPresets'))
void loadBotSettings()
joinButton.addEventListener('click', () => void join())
leaveButton.addEventListener('click', () => void leave(t('未接続', 'Not connected'), 'idle'))
muteButton.addEventListener('click', () => void toggleMute())

async function loadBotSettings(): Promise<void> {
  let table: BotOptionTable = {}
  try {
    table = await botOptionTable(BOT_TYPE)
  } catch (error) {
    console.warn('[moq-ai-voice-agent] bot option table unavailable', error)
  }
  settingsPanel.applyTable(table, lang)
}

async function join(): Promise<void> {
  joinButton.disabled = true
  transcriptList.replaceChildren()
  transcriptShown = emptyTranscriptState()
  replayWindowState = undefined
  transcriptEmpty.hidden = false
  setStatus('connection-status', t('接続中', 'Connecting'), 'review')
  try {
    // Resumed from the click, as the browser allows only after a user gesture.
    audioContext = new AudioContext()
    await audioContext.resume()
    acoustic.start(audioContext)
    resetResponseLatency()
    const relayUrl = urlInput.value.trim()
    const joined = await MoqSession.connect(relayUrl, connectOptions())
    session = joined
    void joined.closed.then(() => {
      if (session === joined) {
        void leave(t('切断されました', 'Disconnected'), 'error')
      }
    })
    broadcast = await createBroadcast(joined, [...ROOM_NAMESPACE, randomName()], {
      onError: (error) => console.warn('[moq-ai-voice-agent] publish failed', error)
    })
    microphone = await broadcast.addSource('mic', {
      label: 'Mic',
      audio: { echoCancellation: true, noiseSuppression: true, autoGainControl: true }
    })
    acoustic.setMicrophone(microphone.stream)
    room = await watchBroadcasts(joined, ROOM_NAMESPACE, {
      audioContext,
      keepLiveWhileReviewing: true,
      filter: (namespace) => botTypeOf(ROOM_NAMESPACE, namespace) === BOT_TYPE,
      onAdd: (remote) => {
        setBotStatus(true)
        remote.listen({
          onSourceAdd: (view) => {
            botPlayer.append(view.element)
            botView = view
            acoustic.setBotView(view)
            rewindControls.attach(view)
          },
          onSourceRemove: (view) => {
            if (botView === view) {
              botView = undefined
              acoustic.setBotView(undefined)
              rewindControls.detach()
            }
          },
          onAudioLevel: (view, level) => {
            if (view === botView) {
              acoustic.observeAudioLevel(
                level,
                view.player.state.seek.liveEdgeSeconds,
                replayWindow(view.player.state.seek)
              )
            }
          }
        })
        transcript = transcript.then((previous) => resubscribeTranscript(joined, previous))
      },
      onRemove: () => {
        setBotStatus(false)
        resetResponseLatency()
        acoustic.setBotView(undefined)
        retractOpenInterims()
        botView = undefined
        rewindControls.detach()
      }
    })
    setStatus('connection-status', t('接続済み', 'Connected'), 'ok')
    leaveButton.disabled = false
    muteButton.disabled = false
    botButton.setInRoom(true)
  } catch (error) {
    await leave(
      t(`接続に失敗しました: ${getErrorMessage(error)}`, `Failed to connect: ${getErrorMessage(error)}`),
      'error'
    )
  }
}

async function leave(text: string, state: StatusState): Promise<void> {
  const leaving = session
  session = undefined
  acoustic.stop()
  rewindControls.detach()
  botView = undefined
  resetResponseLatency()
  retractOpenInterims()
  botButton.setInRoom(false)
  await room?.close().catch(() => undefined)
  room = undefined
  await broadcast?.close().catch(() => undefined)
  broadcast = undefined
  microphone = undefined
  transcript = Promise.resolve(undefined)
  leaving?.close()
  await audioContext?.close().catch(() => undefined)
  audioContext = undefined
  muted = false
  muteButton.textContent = t('ミュート', 'Mute')
  setBotStatus(false)
  setStatus('connection-status', text, state)
  joinButton.disabled = false
  leaveButton.disabled = true
  muteButton.disabled = true
}

async function toggleMute(): Promise<void> {
  if (!microphone) {
    return
  }
  muted = !muted
  await microphone.setMuted('audio', muted)
  acoustic.setMicrophoneMuted(muted)
  muteButton.textContent = muted ? t('ミュート解除', 'Unmute') : t('ミュート', 'Mute')
}

async function resubscribeTranscript(
  joined: MoqSession,
  previous: MoqSubscription | undefined
): Promise<MoqSubscription | undefined> {
  try {
    await previous?.close()
    const subscription = await joined.subscribe(BOT_NAMESPACE, TRANSCRIPT_TRACK)
    void readTranscript(joined, subscription)
    return subscription
  } catch (error) {
    warnUnlessSessionClosed('[moq-ai-voice-agent] transcript read ended', error)
    return undefined
  }
}

async function readTranscript(joined: MoqSession, subscription: MoqSubscription): Promise<void> {
  try {
    for await (const object of subscription) {
      for (const turn of transcriptTurns(object.objectPayload)) {
        // `leave` retracts the open interims while the subscription still reads.
        if (turn.interim && session !== joined) {
          continue
        }
        showTurn(turn)
      }
    }
  } catch (error) {
    warnUnlessSessionClosed('[moq-ai-voice-agent] transcript read ended', error)
  }
}

function retractOpenInterims(): void {
  for (const item of transcriptList.querySelectorAll<HTMLLIElement>('.voice-agent-turn[data-interim="true"]')) {
    item.remove()
  }
  transcriptShown = retractInterimTurns(transcriptShown)
  transcriptEmpty.hidden = transcriptList.childElementCount > 0
}

function showTurn(turn: TranscriptTurn): void {
  const next = applyTranscriptTurn(transcriptShown, turn)
  if (next === transcriptShown) {
    return
  }
  transcriptShown = next
  if (isTranscriptRetraction(turn)) {
    const retracted =
      turn.turn === undefined
        ? null
        : transcriptList.querySelector<HTMLLIElement>(`[data-role="${turn.role}"][data-turn="${turn.turn}"]`)
    retracted?.remove()
    transcriptEmpty.hidden = transcriptList.childElementCount > 0
    return
  }
  const shown =
    turn.turn === undefined
      ? transcriptShown.items[transcriptShown.items.length - 1]
      : transcriptShown.items.find((item) => item.role === turn.role && item.turn === turn.turn)
  if (!shown) {
    return
  }
  let item =
    shown.turn === undefined
      ? null
      : transcriptList.querySelector<HTMLLIElement>(`[data-role="${shown.role}"][data-turn="${shown.turn}"]`)
  const created = !item
  if (!item) {
    item = document.createElement('li')
    item.className = 'voice-agent-turn'
    item.dataset.role = shown.role
    item.dataset.testid = 'voice-agent-turn'
    if (shown.turn !== undefined) {
      item.dataset.turn = String(shown.turn)
    }
    const text = document.createElement('span')
    text.className = 'voice-agent-text'
    item.append(text)
    if (shown.role === 'assistant' && shown.turn !== undefined) {
      const answerTurn = shown.turn
      text.id = `voice-agent-text-${answerTurn}`
      const seek = document.createElement('button')
      seek.type = 'button'
      seek.className = 'voice-agent-seek'
      seek.dataset.testid = 'voice-agent-seek'
      seek.dataset.turn = String(answerTurn)
      seek.setAttribute('aria-describedby', text.id)
      seek.addEventListener('click', () => rewindControls.seekToMs(answerTurn))
      item.append(seek)
    }
    transcriptList.append(item)
  }
  const text = item.querySelector<HTMLSpanElement>('.voice-agent-text') ?? item
  const textChanged = text.textContent !== shown.text
  text.textContent = shown.text
  if (shown.interim) {
    item.dataset.interim = 'true'
    item.setAttribute('aria-busy', 'true')
    if (!item.querySelector('.voice-agent-typing')) {
      const typing = document.createElement('span')
      typing.className = 'voice-agent-typing'
      typing.ariaHidden = 'true'
      typing.append(document.createElement('i'), document.createElement('i'), document.createElement('i'))
      item.append(typing)
    }
  } else {
    delete item.dataset.interim
    item.removeAttribute('aria-busy')
    item.querySelector('.voice-agent-typing')?.remove()
  }
  if (shown.role === 'assistant' && (created || textChanged)) {
    refreshTranscriptActions(replayWindowState)
  }
  transcriptEmpty.hidden = true
  item.scrollIntoView({ block: 'nearest' })
  observeResponseLatency(shown)
}

function handleRewindUpdate(snapshot: RewindSnapshot | undefined): void {
  replayWindowState = snapshot?.window
  acoustic.setWaveform(snapshot)
  refreshTranscriptActions(replayWindowState)
}

function refreshTranscriptActions(window: ReplayWindow | undefined): void {
  for (const item of transcriptList.querySelectorAll<HTMLLIElement>(
    '.voice-agent-turn[data-role="assistant"][data-turn]'
  )) {
    const button = item.querySelector<HTMLButtonElement>('.voice-agent-seek')
    if (!button) {
      continue
    }
    const replayable = isTurnReplayable(Number(item.dataset.turn), window)
    if (button.disabled !== !replayable) {
      button.disabled = !replayable
    }
    const label = replayable ? t('再生', 'Replay') : t('再生不可', 'Not replayable')
    if (button.textContent !== label) {
      button.textContent = label
    }
    const flag = String(replayable)
    if (button.dataset.replayable !== flag) {
      button.dataset.replayable = flag
    }
    if (item.dataset.replayable !== flag) {
      item.dataset.replayable = flag
    }
  }
}

function observeResponseLatency(turn: TranscriptTurn): void {
  const elapsed = responseLatency.observe(turn, performance.now())
  if (elapsed === undefined) {
    return
  }
  latencyOutput.textContent = formatLatency(elapsed)
  latencyOutput.dataset.ms = String(Math.round(elapsed))
}

function resetResponseLatency(): void {
  responseLatency.reset()
  latencyOutput.textContent = '—'
  delete latencyOutput.dataset.ms
}

function setBotStatus(joined: boolean): void {
  botButton.setBotPresent(joined)
  showBotStatus('bot-status', joined)
}

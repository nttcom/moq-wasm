import { type TrackWriter, reportLog } from 'moq-wasm'
import { withNamespaceRoot } from '../../utils/access'
import { LivePlayer } from 'moq-wasm/media'
import { latestRecordForPrompt, onEachSubscriber, setUpSystemOneBotPage } from '../../utils/systemOneBot'
import { type BoxEdges, boxColor, drawBoxes } from '../../utils/boxOverlay'
import { icon } from '../../utils/icon'
import { element, setStatus } from '../../utils/page'
import { startPageTelemetry } from '../../utils/pageTelemetry'
import 'moq-wasm/media/player.css'
import { t } from '../../utils/i18n'

// One room per app: ingest-gateway pull publishes the camera at `<room>/onvif/client` and follows the
// tracker's commands at `<room>/bots/ptz-tracking/command` (examples/python/moq-ptz-tracking).
const ROOM_NAMESPACE = withNamespaceRoot(['anon', 'moq-ptz-tracking'])
const CAMERA_NAMESPACE = [...ROOM_NAMESPACE, 'onvif', 'client']
const VIEWER_NAMESPACE = [...ROOM_NAMESPACE, 'page', 'viewer']
// There is one ONVIF camera, so the bot service runs this one room only.
const PROMPT_TRACK = 'prompt'
const MAX_TARGETS = 16

type Prompt = { targets: string[]; video?: string }
/// [index into the prompt's targets, edges]
type TargetBox = [number, BoxEdges]

startPageTelemetry('moq-ptz-tracking', () => element<HTMLInputElement>('url').value.trim())
const stage = element<HTMLDivElement>('stage')
const player = new LivePlayer({
  container: stage,
  callbacks: {
    onStateChange: followSelectedVideoTrack,
    onLiveFrame: () => {
      stage.dataset.started = ''
      renderViewerDelay()
    },
    onLog: (level, message) => {
      reportLog(level, 'moq-ptz-tracking', message)
      console[level](`[moq-ptz-tracking] ${message}`)
    }
  }
})
let promptWriter: TrackWriter | undefined
let promptGroupId: bigint | undefined
let trackingTargets: string[] = []
let sentPrompt: Prompt = { targets: [] }

const targetForm = element<HTMLFormElement>('targetForm')
const targetList = element<HTMLDivElement>('targets')
const addTargetButton = element<HTMLButtonElement>('addTargetBtn')
const stopButton = element<HTMLButtonElement>('stopBtn')
const boxOverlay = element<HTMLDivElement>('boxes')
const positionLabel = element<HTMLSpanElement>('position')
const moveLabel = element<HTMLSpanElement>('move')
const viewerDelayLabel = element<HTMLSpanElement>('viewer-delay')

setUpSystemOneBotPage({
  logTag: 'moq-ptz-tracking',
  room: ROOM_NAMESPACE,
  botType: 'ptz-tracking',
  onConnect: async (session) => {
    await session.announce(VIEWER_NAMESPACE)
    promptWriter = await session.publishTrack(VIEWER_NAMESPACE, PROMPT_TRACK)
    onEachSubscriber(promptWriter, async () => {
      setTrackerStatus(true)
      await sendPrompt(currentPrompt())
    })
  },
  afterConnect: (session) => player.start(session, CAMERA_NAMESPACE),
  onBotLeft: () => setTrackerStatus(false),
  onTimelineObject: (payload) => {
    const data = latestRecordForPrompt<{
      boxes: TrackerRecord['boxes']
      pan_seconds: number
      tilt_seconds: number
    }>(payload, promptGroupId)
    if (data) {
      showRecord({ boxes: data.boxes, panSeconds: data.pan_seconds, tiltSeconds: data.tilt_seconds })
    }
  },
  onReset: async () => {
    await player.stop()
    delete stage.dataset.started
    viewerDelayLabel.textContent = ''
    promptWriter = undefined
    promptGroupId = undefined
    setTrackerStatus(false)
    sentPrompt = { targets: [] }
  }
})
addTargetRow(t('人', 'person'))
targetForm.addEventListener('submit', (event) => {
  event.preventDefault()
  const inputs = [...targetList.querySelectorAll('input')]
  const targets = [...new Set(inputs.map((input) => input.value.trim()).filter((text) => text))]
  inputs[0].setCustomValidity(targets.length > 0 ? '' : t('追従する対象を入力してください', 'Enter a target to track'))
  if (targetForm.reportValidity()) {
    setTrackingTargets(targets)
  }
})
addTargetButton.addEventListener('click', () => addTargetRow('').focus())
stopButton.addEventListener('click', () => setTrackingTargets([]))

function addTargetRow(value: string): HTMLInputElement {
  const row = document.createElement('div')
  row.className = 'target-row'
  const input = document.createElement('input')
  input.type = 'text'
  input.value = value
  input.maxLength = 100
  input.autocomplete = 'off'
  input.setAttribute('aria-label', t('追従する対象', 'Target to track'))
  input.dataset.testid = 'ptz-tracking-target-input'
  const remove = document.createElement('button')
  remove.type = 'button'
  remove.className = 'remove'
  remove.setAttribute('aria-label', t('削除', 'Remove'))
  remove.title = t('削除', 'Remove')
  remove.append(icon('trash'))
  remove.dataset.testid = 'ptz-tracking-remove-target-button'
  remove.addEventListener('click', () => {
    row.remove()
    updateTargetRows()
  })
  row.append(input, remove)
  targetList.append(row)
  updateTargetRows()
  return input
}

function updateTargetRows(): void {
  const rows = [...targetList.children] as HTMLElement[]
  rows.forEach((row, index) => {
    row.style.setProperty('--box-color', boxColor(index))
    row.querySelector('button')!.disabled = rows.length === 1
  })
  addTargetButton.disabled = rows.length >= MAX_TARGETS
}

function setTrackerStatus(joined: boolean): void {
  setStatus(
    'tracker-status',
    joined ? t('bot 接続済み', 'Bot connected') : t('bot 未接続', 'Bot not connected'),
    joined ? 'ok' : 'idle'
  )
  showRecord(undefined)
}

function setTrackingTargets(targets: string[]): void {
  trackingTargets = targets
  stopButton.disabled = targets.length === 0
  void sendPrompt(currentPrompt())
}

function currentPrompt(): Prompt {
  const video = player.state.selectedVideoTrack
  return trackingTargets.length > 0 && video ? { targets: trackingTargets, video } : { targets: [] }
}

/// The bot watches the video track named in the prompt, so a prompt follows the
/// player to the track it plays.
function followSelectedVideoTrack(): void {
  const prompt = currentPrompt()
  if (JSON.stringify(prompt) !== JSON.stringify(sentPrompt)) {
    void sendPrompt(prompt)
  }
}

async function sendPrompt(prompt: Prompt): Promise<void> {
  sentPrompt = prompt
  showRecord(undefined)
  if (!promptWriter) {
    return
  }
  try {
    promptGroupId = await promptWriter.writeGroup(new TextEncoder().encode(JSON.stringify(prompt)))
  } catch (error) {
    console.error('[moq-ptz-tracking] prompt send failed', error)
  }
}

type TrackerRecord = {
  boxes: TargetBox[] | 'not visible'
  panSeconds: number
  tiltSeconds: number
}

function showRecord(record: TrackerRecord | undefined): void {
  const boxes = record && record.boxes !== 'not visible' ? record.boxes : []
  positionLabel.dataset.position = !record ? 'pending' : boxes.length === 0 ? 'unknown' : 'answer'
  positionLabel.textContent = !record
    ? pendingText()
    : boxes.length === 0
      ? t('見つかりません', 'Not found')
      : countText(boxes)
  drawTargetBoxes(boxes)
  moveLabel.textContent =
    record && (record.panSeconds !== 0 || record.tiltSeconds !== 0)
      ? t(
          `パン ${formatSeconds(record.panSeconds)}・チルト ${formatSeconds(record.tiltSeconds)}`,
          `Pan ${formatSeconds(record.panSeconds)}, tilt ${formatSeconds(record.tiltSeconds)}`
        )
      : ''
}

function countText(boxes: TargetBox[]): string {
  return sentPrompt.targets
    .map((target, index) => `${target} ${boxes.filter(([found]) => found === index).length}`)
    .join(t('・', ', '))
}

function drawTargetBoxes(boxes: TargetBox[]): void {
  drawBoxes(
    boxOverlay,
    boxes.map(([target, edges]) => ({ edges, label: sentPrompt.targets[target] ?? '', color: boxColor(target) })),
    'ptz-tracking-box'
  )
}

function pendingText(): string {
  if (trackingTargets.length === 0) {
    return t('停止中', 'Stopped')
  }
  return sentPrompt.targets.length === 0
    ? t('映像を待っています', 'Waiting for video')
    : t('判定待ち', 'Waiting for a verdict')
}

function renderViewerDelay(): void {
  const { viewerDelayMs, fastestArrivalDelayMs, bufferMs } = player.stats()
  if (viewerDelayMs === undefined) {
    viewerDelayLabel.textContent = ''
    return
  }
  const parts =
    fastestArrivalDelayMs === undefined || bufferMs === undefined
      ? ''
      : ` (arrival ${Math.round(fastestArrivalDelayMs)} ms + buffer ${Math.round(bufferMs)} ms)`
  viewerDelayLabel.textContent = `pub to sub delay ${Math.round(viewerDelayMs)} ms${parts}`
}

function formatSeconds(seconds: number): string {
  return `${seconds > 0 ? '+' : ''}${seconds.toFixed(2)} ${t('秒', 's')}`
}

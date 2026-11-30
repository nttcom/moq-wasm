import type { TrackWriter } from 'moq-wasm'
import { withNamespaceRoot } from '../../utils/access'
import { createBroadcast } from 'moq-wasm/media'
import { pageRoomId } from '../../utils/roomId'
import { icon } from '../../utils/icon'
import { type BoxEdges, boxColor, drawBoxes } from '../../utils/boxOverlay'
import { latestRecordForPrompt, onEachSubscriber, setUpSystemOneBotPage } from '../../utils/systemOneBot'
import { element, setStatus } from '../../utils/page'
import { startPageTelemetry } from '../../utils/pageTelemetry'
import { t } from '../../utils/i18n'

startPageTelemetry('moq-camera-detection', () => element<HTMLInputElement>('url').value.trim())
const ROOM = pageRoomId()
const ROOM_NAMESPACE = withNamespaceRoot(['anon', 'moq-camera-detection', ROOM])
const CAMERA_NAMESPACE = [...ROOM_NAMESPACE, 'camera']
const PROMPT_TRACK = 'prompt'
const MAX_QUESTIONS = 8
const MAX_QUESTION_LENGTH = 200
const MAX_TARGET_LENGTH = 100
const MAX_CHOICES = 9
const MAX_CHOICE_LENGTH = 40
const VIDEO_ENCODING = {
  codec: 'avc1.42e01f',
  hardwareAcceleration: 'prefer-software'
} as const
const MAIN_VIDEO = { width: 640, height: 480, bitrate: 500_000, framerate: 30 }

type Question = { type: 'choice'; question: string; choices: string[] } | { type: 'boxes'; target: string }
type Prompt = { questions: Question[] }
/// The choice picked (null when outside the choices), or every box found.
type Answer = string | null | BoxEdges[]

let promptWriter: TrackWriter | undefined
let promptGroupId: bigint | undefined
let mediaStream: MediaStream | undefined

const preview = element<HTMLVideoElement>('preview')
const verdictList = element<HTMLUListElement>('verdicts')
const boxOverlay = element<HTMLDivElement>('boxes')
const promptForm = element<HTMLFormElement>('promptForm')
const questionList = element<HTMLDivElement>('questions')
const addQuestionButton = element<HTMLButtonElement>('addQuestionBtn')
addQuestionRow({
  type: 'choice',
  question: t('人が映っていますか？', 'Is a person in view?'),
  choices: [t('はい', 'Yes'), t('いいえ', 'No')]
})
let appliedPrompt = readPrompt()

setUpSystemOneBotPage({
  logTag: 'moq-camera-detection',
  room: ROOM_NAMESPACE,
  botType: 'camera-detection',
  beforeConnect: async () => {
    mediaStream = await navigator.mediaDevices.getUserMedia({
      video: { width: MAIN_VIDEO.width, height: MAIN_VIDEO.height },
      audio: false
    })
    preview.srcObject = mediaStream
    preview.parentElement!.dataset.started = ''
  },
  onConnect: async (session) => {
    const broadcast = await createBroadcast(session, CAMERA_NAMESPACE)
    await broadcast.addSource('camera', {
      label: 'Camera',
      stream: mediaStream!,
      encoding: VIDEO_ENCODING,
      main: MAIN_VIDEO
    })
    promptWriter = await session.publishTrack(CAMERA_NAMESPACE, PROMPT_TRACK)
    onEachSubscriber(promptWriter, async () => {
      setDetectorStatus(true)
      await sendPrompt()
    })
  },
  onBotLeft: () => {
    setDetectorStatus(false)
    showVerdicts(undefined)
  },
  onTimelineObject: (payload) => {
    const data = latestRecordForPrompt<{ answers?: unknown }>(payload, promptGroupId)
    if (Array.isArray(data?.answers) && data.answers.length === appliedPrompt.questions.length) {
      showVerdicts(data.answers as Answer[])
    }
  },
  onReset: () => {
    setDetectorStatus(false)
    promptWriter = undefined
    promptGroupId = undefined
    for (const track of mediaStream?.getTracks() ?? []) {
      track.stop()
    }
    mediaStream = undefined
    preview.srcObject = null
    delete preview.parentElement!.dataset.started
    showVerdicts(undefined)
  }
})

promptForm.addEventListener('submit', (event) => {
  event.preventDefault()
  applyPrompt()
})
addQuestionButton.addEventListener('click', () => addQuestionRow({ type: 'boxes', target: '' }))

function addQuestionRow(question: Question): void {
  const row = document.createElement('div')
  row.className = 'question-row'
  const type = document.createElement('select')
  type.setAttribute('aria-label', t('質問の種類', 'Question type'))
  type.dataset.testid = 'camera-detection-question-type'
  type.append(new Option(t('選択式', 'Choice'), 'choice'), new Option(t('枠', 'Boxes'), 'boxes'))
  type.value = question.type
  const text = document.createElement('input')
  text.type = 'text'
  text.autocomplete = 'off'
  text.className = 'question-text'
  text.dataset.testid = 'camera-detection-question-input'
  text.value = question.type === 'choice' ? question.question : question.target
  const choices = document.createElement('input')
  choices.type = 'text'
  choices.autocomplete = 'off'
  choices.setAttribute('aria-label', t('選択肢（カンマ区切り）', 'Choices (comma-separated)'))
  choices.placeholder = t('選択肢（カンマ区切り）', 'Choices (comma-separated)')
  choices.className = 'question-choices'
  choices.dataset.testid = 'camera-detection-choices-input'
  choices.value = question.type === 'choice' ? question.choices.join(', ') : ''
  const remove = document.createElement('button')
  remove.type = 'button'
  remove.className = 'remove'
  remove.setAttribute('aria-label', t('削除', 'Remove'))
  remove.title = t('削除', 'Remove')
  remove.append(icon('trash'))
  remove.dataset.testid = 'camera-detection-remove-question-button'
  remove.addEventListener('click', () => {
    row.remove()
    updateQuestionRows()
  })
  type.addEventListener('change', () => updateQuestionRows())
  row.append(type, text, choices, remove)
  questionList.append(row)
  updateQuestionRows()
}

function updateQuestionRows(): void {
  const rows = [...questionList.children] as HTMLElement[]
  rows.forEach((row, index) => {
    const { type, text, choices, remove } = rowFields(row)
    const boxes = type.value === 'boxes'
    row.style.setProperty('--box-color', boxColor(index))
    text.placeholder = boxes ? t('探すもの', 'What to find') : t('質問', 'Question')
    text.setAttribute('aria-label', text.placeholder)
    text.maxLength = boxes ? MAX_TARGET_LENGTH : MAX_QUESTION_LENGTH
    choices.hidden = boxes
    remove.disabled = rows.length === 1
  })
  addQuestionButton.disabled = rows.length >= MAX_QUESTIONS
}

function rowFields(row: Element) {
  return {
    type: row.querySelector('select')!,
    text: row.querySelector<HTMLInputElement>('.question-text')!,
    choices: row.querySelector<HTMLInputElement>('.question-choices')!,
    remove: row.querySelector('button')!
  }
}

function readPrompt(): Prompt {
  return { questions: [...questionList.children].map(readQuestion) }
}

function readQuestion(row: Element): Question {
  const { type, text, choices } = rowFields(row)
  if (type.value === 'boxes') {
    return { type: 'boxes', target: text.value.trim() }
  }
  return {
    type: 'choice',
    question: text.value.trim(),
    choices: choices.value
      .split(/[,、]/)
      .map((choice) => choice.trim())
      .filter((choice) => choice.length > 0)
  }
}

function validateQuestions(): boolean {
  for (const row of questionList.children) {
    const { text, choices } = rowFields(row)
    const question = readQuestion(row)
    if (question.type === 'boxes') {
      text.setCustomValidity(question.target ? '' : t('探すものを入力してください', 'Enter what to find'))
      choices.setCustomValidity('')
      continue
    }
    const validChoices =
      question.choices.length >= 2 &&
      question.choices.length <= MAX_CHOICES &&
      question.choices.every((choice) => choice.length <= MAX_CHOICE_LENGTH)
    text.setCustomValidity(question.question ? '' : t('質問を入力してください', 'Enter a question'))
    choices.setCustomValidity(
      validChoices
        ? ''
        : t(
            `選択肢は 2〜${MAX_CHOICES} 個、各 ${MAX_CHOICE_LENGTH} 文字以内`,
            `2 to ${MAX_CHOICES} choices, each up to ${MAX_CHOICE_LENGTH} characters`
          )
    )
  }
  return promptForm.reportValidity()
}

function applyPrompt(): void {
  if (!validateQuestions()) {
    return
  }
  appliedPrompt = readPrompt()
  void sendPrompt()
}

async function sendPrompt(): Promise<void> {
  if (!promptWriter) {
    return
  }
  showVerdicts(undefined)
  try {
    promptGroupId = await promptWriter.writeGroup(new TextEncoder().encode(JSON.stringify(appliedPrompt)))
  } catch (error) {
    console.error('[moq-camera-detection] prompt send failed', error)
  }
}

function setDetectorStatus(joined: boolean): void {
  setStatus(
    'detector-status',
    joined ? t('bot 接続済み', 'Bot connected') : t('bot 未接続', 'Bot not connected'),
    joined ? 'ok' : 'idle'
  )
}

/// One badge per applied question, and the boxes of every boxes question over the preview.
function showVerdicts(answers: Answer[] | undefined): void {
  const { questions } = appliedPrompt
  verdictList.replaceChildren(
    ...questions.map((question, index) => {
      const answer = answers?.[index]
      const badge = document.createElement('li')
      badge.className = 'verdict-badge'
      badge.dataset.testid = 'camera-detection-verdict'
      badge.style.setProperty('--box-color', boxColor(index))
      badge.dataset.verdict = answer === undefined ? 'pending' : answer === null ? 'unknown' : 'answer'
      badge.textContent =
        answer === undefined
          ? t('判定待ち', 'Waiting for a verdict')
          : answer === null
            ? t('判定できません', 'Cannot tell')
            : Array.isArray(answer)
              ? `${question.type === 'boxes' ? question.target : ''} ${answer.length}`
              : answer
      return badge
    })
  )
  drawBoxes(
    boxOverlay,
    questions.flatMap((question, index) => {
      const answer = answers?.[index]
      return question.type === 'boxes' && Array.isArray(answer)
        ? answer.map((edges) => ({ edges, label: question.target, color: boxColor(index) }))
        : []
    }),
    'camera-detection-box'
  )
}

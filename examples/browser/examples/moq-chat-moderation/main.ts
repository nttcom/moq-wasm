import type { TrackWriter } from 'moq-wasm'
import { withNamespaceRoot } from '../../utils/access'
import { pageRoomId } from '../../utils/roomId'
import { icon } from '../../utils/icon'
import { onEachSubscriber, setUpSystemOneBotPage } from '../../utils/systemOneBot'
import { element, setStatus } from '../../utils/page'
import { startPageTelemetry } from '../../utils/pageTelemetry'
import {
  type Label,
  type LabelProbability,
  type Location,
  MAX_LABELS,
  MAX_LABEL_DESCRIPTION_CHARS,
  MAX_LABEL_NAME_CHARS,
  type ModerationVerdict,
  encodeChatMessage,
  parseModerationVerdicts
} from './chatWire'
import { t } from '../../utils/i18n'

startPageTelemetry('moq-chat-moderation', () => element<HTMLInputElement>('url').value.trim())
const ROOM = pageRoomId()
const ROOM_NAMESPACE = withNamespaceRoot(['anon', 'moq-chat-moderation', ROOM])
const CHAT_NAMESPACE = [...ROOM_NAMESPACE, 'chat']
const CHAT_TRACK = 'chat'
const REMOVED_MESSAGE_TEXT = t('モデレーターによって削除されました', 'Removed by the moderator')
const LABEL_THRESHOLD = 0.7
const ABUSIVE_LABEL = t('暴言', 'Abusive')
const DEFAULT_LABELS: Label[] = [
  { name: t('喜', 'Joy'), description: t('喜んでいる、うれしい', 'Glad, happy') },
  { name: t('怒', 'Anger'), description: t('怒っている、腹を立てている', 'Angry, irritated') },
  { name: t('哀', 'Sorrow'), description: t('悲しんでいる、落ち込んでいる', 'Sad, down') },
  { name: t('楽', 'Fun'), description: t('楽しんでいる、愉快', 'Enjoying, amused') },
  { name: ABUSIVE_LABEL, description: t('相手を侮辱・攻撃・脅す', 'Insults, attacks, or threatens someone') },
  {
    name: t('スパム', 'Spam'),
    description: t('宣伝・勧誘・無関係な繰り返し', 'Ads, solicitation, or off-topic repetition')
  }
]

/// `labels` is undefined until the message is judged.
type ChatEntry = { item: HTMLLIElement; labels?: LabelProbability[] }

const messages = new Map<string, ChatEntry>()
let chatPublisher: TrackWriter | undefined
let sidebarEntry: ChatEntry | undefined

const messageList = element<HTMLOListElement>('messages')
const chatForm = element<HTMLFormElement>('chatForm')
const chatInput = element<HTMLInputElement>('chatInput')
const sendButton = element<HTMLButtonElement>('sendBtn')
const labelList = element<HTMLDivElement>('labels')
const addLabelButton = element<HTMLButtonElement>('addLabelBtn')
const sidebar = element<HTMLElement>('sidebar')
const sidebarText = element<HTMLParagraphElement>('sidebarText')
const sidebarState = element<HTMLParagraphElement>('sidebarState')
const sidebarLabels = element<HTMLOListElement>('sidebarLabels')

setUpSystemOneBotPage({
  logTag: 'moq-chat-moderation',
  room: ROOM_NAMESPACE,
  botType: 'chat-moderation',
  onConnect: async (session) => {
    await session.announce(CHAT_NAMESPACE)
    const writer = await session.publishTrack(CHAT_NAMESPACE, CHAT_TRACK)
    // The moderator subscribes from the largest object, so sending waits for it.
    onEachSubscriber(writer, () => setChatPublisher(writer))
  },
  onBotLeft: () => setChatPublisher(undefined),
  onTimelineObject: (payload) => parseModerationVerdicts(payload).forEach(moderateMessage),
  onReset: () => setChatPublisher(undefined)
})

DEFAULT_LABELS.forEach(addLabelRow)
chatForm.addEventListener('submit', (event) => {
  event.preventDefault()
  void sendChat()
})
addLabelButton.addEventListener('click', () => addLabelRow({ name: '', description: '' }).focus())
labelList.addEventListener('input', updateLabelRows)
element<HTMLButtonElement>('closeSidebarBtn').addEventListener('click', () => showSidebar(undefined))

function addLabelRow({ name, description }: Label): HTMLInputElement {
  const row = document.createElement('div')
  row.className = 'label-row'
  const nameInput = labelInput(name, MAX_LABEL_NAME_CHARS, t('ラベル名', 'Label name'))
  nameInput.required = true
  nameInput.pattern = '.*\\S.*'
  nameInput.classList.add('label-name')
  nameInput.dataset.testid = 'chat-moderation-label-name-input'
  const descriptionInput = labelInput(description, MAX_LABEL_DESCRIPTION_CHARS, t('ラベルの説明', 'Label description'))
  const remove = document.createElement('button')
  remove.type = 'button'
  remove.className = 'remove'
  remove.setAttribute('aria-label', t('削除', 'Remove'))
  remove.title = t('削除', 'Remove')
  remove.append(icon('trash'))
  remove.dataset.testid = 'chat-moderation-remove-label-button'
  remove.addEventListener('click', () => {
    row.remove()
    updateLabelRows()
  })
  row.append(nameInput, descriptionInput, remove)
  labelList.append(row)
  updateLabelRows()
  return nameInput
}

function labelInput(value: string, maxLength: number, ariaLabel: string): HTMLInputElement {
  const input = document.createElement('input')
  input.type = 'text'
  input.value = value
  input.maxLength = maxLength
  input.autocomplete = 'off'
  // The form attribute makes sending validate the label inputs like the message.
  input.setAttribute('form', chatForm.id)
  input.setAttribute('aria-label', ariaLabel)
  return input
}

/// Verdicts name a label by its name, so two labels may not share one.
function updateLabelRows(): void {
  const names = new Set<string>()
  labelList.querySelectorAll<HTMLInputElement>('.label-name').forEach((input) => {
    const name = input.value.trim()
    input.setCustomValidity(
      names.has(name) ? t('同じ名前のラベルがあります', 'A label with this name already exists') : ''
    )
    names.add(name)
  })
  addLabelButton.disabled = labelList.children.length >= MAX_LABELS
}

function currentLabels(): Label[] {
  return [...labelList.children].map((row) => {
    const [name, description] = [...row.querySelectorAll('input')].map((input) => input.value.trim())
    return { name, description }
  })
}

function setChatPublisher(publisher: TrackWriter | undefined): void {
  chatPublisher = publisher
  chatInput.disabled = publisher === undefined
  sendButton.disabled = publisher === undefined
  if (publisher) {
    setStatus('moderator-status', t('モデレーター接続済み', 'Moderator connected'), 'ok')
  } else {
    setStatus('moderator-status', t('モデレーター未接続', 'Moderator not connected'), 'idle')
  }
}

async function sendChat(): Promise<void> {
  const text = chatInput.value.trim()
  if (!text || !chatPublisher) {
    return
  }
  chatInput.value = ''
  const labels = currentLabels()
  let groupId: bigint | undefined
  try {
    groupId = await chatPublisher.writeGroup(encodeChatMessage(text, labels))
  } catch (error) {
    console.error('[moq-chat-moderation] chat send failed', error)
  }
  if (groupId === undefined) {
    setVerdict(appendMessage(text, undefined).item, 'failed', t('送信失敗', 'Failed to send'))
    return
  }
  const location = { groupId, objectId: 0n }
  appendMessage(text, location)
  // The moderator does not judge a message without labels.
  if (labels.length === 0) {
    moderateMessage({ location, labels: [] })
  }
}

function appendMessage(text: string, location: Location | undefined): ChatEntry {
  const item = document.createElement('li')
  item.className = 'chat-message'
  item.dataset.verdict = 'pending'
  const body = document.createElement('span')
  body.className = 'chat-text'
  body.textContent = text
  const chips = document.createElement('span')
  chips.className = 'chat-chips'
  const label = document.createElement('span')
  label.className = 'chat-label'
  label.textContent = t('判定中', 'Judging')
  item.append(body, chips, label)
  messageList.append(item)
  messageList.scrollTop = messageList.scrollHeight
  const entry: ChatEntry = { item }
  item.addEventListener('click', () => showSidebar(entry))
  if (location) {
    messages.set(locationKey(location), entry)
  }
  return entry
}

function moderateMessage({ location, labels }: ModerationVerdict): void {
  const entry = messages.get(locationKey(location))
  if (!entry) {
    return
  }
  entry.labels = labels
  const given = labels.filter(({ probability }) => probability >= LABEL_THRESHOLD)
  const chips = entry.item.querySelector('.chat-chips')
  chips?.replaceChildren(
    ...given.map(({ name }) => {
      const chip = document.createElement('span')
      chip.className = 'chat-chip'
      chip.textContent = name
      return chip
    })
  )
  const abusive = given.some(({ name }) => name === ABUSIVE_LABEL)
  if (abusive) {
    const body = entry.item.querySelector('.chat-text')
    if (body) {
      body.textContent = REMOVED_MESSAGE_TEXT
    }
  }
  setVerdict(entry.item, abusive ? 'removed' : 'ok', '')
  if (sidebarEntry === entry) {
    showSidebar(entry)
  }
}

function showSidebar(entry: ChatEntry | undefined): void {
  sidebarEntry = entry
  sidebar.hidden = entry === undefined
  if (!entry) {
    return
  }
  sidebarText.textContent = entry.item.querySelector('.chat-text')?.textContent ?? ''
  const labels = [...(entry.labels ?? [])].sort((a, b) => b.probability - a.probability)
  sidebarState.textContent =
    entry.labels === undefined ? t('判定中', 'Judging') : labels.length === 0 ? t('ラベルなし', 'No labels') : ''
  sidebarLabels.replaceChildren(
    ...labels.map(({ name, probability }) => {
      const row = document.createElement('li')
      row.className = 'label-score'
      row.dataset.testid = 'chat-moderation-label-score'
      const nameText = document.createElement('span')
      nameText.textContent = name
      const percent = document.createElement('span')
      percent.textContent = `${Math.round(probability * 100)}%`
      const bar = document.createElement('meter')
      bar.value = probability
      bar.setAttribute('aria-label', name)
      row.append(nameText, percent, bar)
      return row
    })
  )
}

function setVerdict(item: HTMLLIElement, verdict: string, labelText: string): void {
  item.dataset.verdict = verdict
  const label = item.querySelector('.chat-label')
  if (label) {
    label.textContent = labelText
  }
}

function locationKey({ groupId, objectId }: Location): string {
  return `${groupId}:${objectId}`
}

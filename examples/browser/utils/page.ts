import type { StatusState } from 'moq-wasm/media'
import { access } from './access'
import { icon } from './icon'
import { t } from './i18n'
import { setUpRelayUrlControls } from './relayPicker'
import { firstSearchParam } from './relayPresets'

export function getErrorMessage(error: unknown): string {
  if (error instanceof Error) {
    return error.message
  }
  if (typeof error === 'string') {
    return error
  }
  try {
    return JSON.stringify(error)
  } catch (_error) {
    return String(error)
  }
}

export function setStatus(id: string, text: string, state: StatusState): void {
  const element = document.getElementById(id)
  if (element) {
    element.textContent = text
    element.dataset.state = state
  }
}

export function showBotStatus(id: string, joined: boolean): void {
  setStatus(
    id,
    joined ? t('bot 接続済み', 'Bot connected') : t('bot 未接続', 'Bot not connected'),
    joined ? 'ok' : 'idle'
  )
}

export function removeButton(testId: string, onRemove: () => void): HTMLButtonElement {
  const button = document.createElement('button')
  button.type = 'button'
  button.className = 'remove'
  button.setAttribute('aria-label', t('削除', 'Remove'))
  button.title = t('削除', 'Remove')
  button.append(icon('trash'))
  button.dataset.testid = testId
  button.addEventListener('click', onRemove)
  return button
}

export function setStatusText(id: string, text: string): void {
  const element = document.getElementById(id)
  if (!(element instanceof HTMLElement)) {
    return
  }

  const normalized = text.trim()
  element.textContent = normalized
  element.style.display = normalized.length > 0 ? '' : 'none'
}

export function element<T extends Element>(id: string): T {
  const found = document.getElementById(id)
  if (!found) {
    throw new Error(`missing element: ${id}`)
  }
  return found as Element as T
}

export function parseTrackNamespace(value: string): string[] {
  return value
    .split('/')
    .map((part) => part.trim())
    .filter((part) => part.length > 0)
}

export function initializeMediaExamplePage(namespaceInputId: string): void {
  setUpRelayUrlControls(element('url'), element('urlPresets'))
  applyNamespaceOverride(namespaceInputId)
}

function applyNamespaceOverride(namespaceInputId: string): void {
  const input = document.getElementById(namespaceInputId)
  if (!(input instanceof HTMLInputElement)) {
    return
  }

  input.value =
    firstSearchParam(['trackNamespace', 'namespace']) ?? (input.value.trim() || buildDefaultTrackNamespace())
}

export function buildDefaultTrackNamespace(): string {
  const date = new Date()
  const pad = (value: number) => String(value).padStart(2, '0')
  const day = `${date.getFullYear()}${pad(date.getMonth() + 1)}${pad(date.getDate())}`
  return `${access.namespaceRoot}/nttcom/${day}/${pad(date.getHours())}${pad(date.getMinutes())}`
}

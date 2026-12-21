import { type Lang, t } from '../../utils/i18n'
import type { BotOptionTable } from '../../utils/roomBots'
import {
  type SelectionStorage,
  VOICE_AGENT_OPTION_KEYS,
  type VoiceAgentOptionKey,
  type VoiceAgentOptions,
  type VoiceAgentSelections,
  buildBotOptions,
  optionValues,
  rememberSelection,
  resolveSelections,
  storedSelections,
  visibleOptionKeys
} from './settings'

type ModelKey = 'stt' | 'llm' | 'tts'

export interface BotSettingsElements {
  section: HTMLElement
  situationField: HTMLFieldSetElement
  situationOptions: HTMLElement
  languageField: HTMLFieldSetElement
  languageOptions: HTMLElement
  advanced: HTMLDetailsElement
  sttField: HTMLElement
  sttSelect: HTMLSelectElement
  llmField: HTMLElement
  llmSelect: HTMLSelectElement
  ttsField: HTMLElement
  ttsSelect: HTMLSelectElement
  summary: HTMLElement
}

interface SituationCopy {
  labelJa: string
  labelEn: string
  descriptionJa: string
  descriptionEn: string
  hintJa?: string
  hintEn?: string
}

const SITUATION_COPY: Record<string, SituationCopy> = {
  assistant: {
    labelJa: 'アシスタント',
    labelEn: 'Assistant',
    descriptionJa: '雑談や質問に答える汎用アシスタント',
    descriptionEn: 'A general assistant for chat and questions'
  },
  'english-teacher': {
    labelJa: '英会話講師',
    labelEn: 'English tutor',
    descriptionJa: '英語で会話を練習する講師',
    descriptionEn: 'An English tutor for conversation practice',
    hintJa: '会話は英語。言語は解説の言語',
    hintEn: 'Conversation in English; language sets explanations'
  },
  'mental-health': {
    labelJa: 'メンタルヘルスケア',
    labelEn: 'Mental health care',
    descriptionJa: '気持ちを整理するための傾聴相手',
    descriptionEn: 'A listening ear for talking through how you feel'
  },
  'online-friend': {
    labelJa: 'ネッ友',
    labelEn: 'Online friend',
    descriptionJa: '気軽に話せるオンラインの友だち',
    descriptionEn: 'A casual online friend to chat with'
  },
  'moq-wasm-support': {
    labelJa: 'moq-wasm テクニカルサポート',
    labelEn: 'moq-wasm tech support',
    descriptionJa: 'moq-wasm の使い方を案内',
    descriptionEn: 'Guides you through using moq-wasm'
  },
  'clinic-reception': {
    labelJa: 'クリニック予約受付',
    labelEn: 'Clinic reception',
    descriptionJa: 'クリニックの予約受付を担当',
    descriptionEn: 'Handles clinic appointment reception'
  }
}

const MODEL_LABELS: Record<ModelKey, Record<string, string>> = {
  stt: {
    'gemini-transcribe-live-1': 'Gemini Transcribe Live 1',
    chirp_3: 'Chirp 3'
  },
  llm: {
    'gemini-4-hydrogen': 'Gemini 4 Hydrogen',
    'gemini-3.8-flash': 'Gemini 3.8 Flash',
    'gemini-3.1-pro-preview': 'Gemini 3.1 Pro (Preview)'
  },
  tts: {
    'gemini-3.8-flash-lite-tts': 'Gemini 3.8 Flash Lite TTS',
    'gemini-3.8-flash-tts': 'Gemini 3.8 Flash TTS',
    'chirp3-hd': 'Chirp 3 HD'
  }
}

const LANGUAGE_LABELS: Record<string, string> = {
  ja: '日本語',
  en: 'English'
}

const MODEL_KEYS: ModelKey[] = ['stt', 'llm', 'tts']

function situationLabel(value: string): string {
  const copy = SITUATION_COPY[value]
  return copy ? t(copy.labelJa, copy.labelEn) : value
}

function situationDescription(value: string): string {
  const copy = SITUATION_COPY[value]
  return copy ? t(copy.descriptionJa, copy.descriptionEn) : ''
}

function situationHint(value: string): string {
  const copy = SITUATION_COPY[value]
  return copy ? t(copy.hintJa ?? '', copy.hintEn ?? '') : ''
}

function languageLabel(value: string): string {
  return LANGUAGE_LABELS[value] ?? value
}

function modelLabel(key: ModelKey, value: string): string {
  return MODEL_LABELS[key][value] ?? value
}

function labelFor(key: VoiceAgentOptionKey, value: string): string {
  switch (key) {
    case 'situation':
      return situationLabel(value)
    case 'language':
      return languageLabel(value)
    case 'stt':
    case 'llm':
    case 'tts':
      return modelLabel(key, value)
  }
}

/// The bot settings controls of the Connection card. They are built from the option table the
/// dispatcher publishes, remember the last choices, and lock while a bot is starting or running.
export class BotSettingsPanel {
  private table: BotOptionTable = {}
  private selections: VoiceAgentSelections = {}
  private locked = false

  constructor(
    private readonly elements: BotSettingsElements,
    private readonly storage: SelectionStorage = localStorage
  ) {}

  applyTable(table: BotOptionTable, uiLanguage: Lang): void {
    this.table = table
    this.selections = resolveSelections(table, storedSelections(this.storage), uiLanguage)
    this.render()
  }

  options(): VoiceAgentOptions {
    return buildBotOptions(this.table, this.selections)
  }

  setLocked(locked: boolean): void {
    this.locked = locked
    this.syncDisabled()
  }

  setStartedWith(startedWith: object | undefined): void {
    if (startedWith === undefined) {
      this.elements.summary.hidden = true
      this.elements.summary.textContent = ''
      return
    }
    const record = startedWith as Record<string, unknown>
    const parts: string[] = []
    for (const key of VOICE_AGENT_OPTION_KEYS) {
      if (!(key in record) || record[key] === undefined) {
        continue
      }
      parts.push(labelFor(key, String(record[key])))
    }
    this.elements.summary.textContent =
      parts.length === 0
        ? t('既定の設定で起動', 'Started with defaults')
        : `${t('起動時の設定', 'Started with')}: ${parts.join(' · ')}`
    this.elements.summary.hidden = false
  }

  private render(): void {
    const visible = new Set(visibleOptionKeys(this.table))
    this.elements.section.hidden = visible.size === 0

    this.elements.situationField.hidden = !visible.has('situation')
    if (visible.has('situation')) {
      this.renderSituationOptions()
    }

    this.elements.languageField.hidden = !visible.has('language')
    if (visible.has('language')) {
      this.renderLanguageOptions()
    }

    for (const [key, field, select] of this.modelControls()) {
      field.hidden = !visible.has(key)
      if (visible.has(key)) {
        this.renderModelSelect(key, select)
      }
    }
    this.elements.advanced.hidden = !MODEL_KEYS.some((key) => visible.has(key))

    this.syncControls()
    this.syncDisabled()
  }

  private renderSituationOptions(): void {
    this.elements.situationOptions.replaceChildren()
    for (const raw of optionValues(this.table, 'situation')) {
      const value = String(raw)
      const label = document.createElement('label')
      label.className = 'voice-agent-situation-option'

      const input = document.createElement('input')
      input.type = 'radio'
      input.name = 'voice-agent-situation'
      input.value = value
      input.dataset.testid = `voice-agent-situation-${value}`
      input.addEventListener('change', () => {
        if (input.checked) {
          this.choose('situation', value)
        }
      })

      const text = document.createElement('span')
      text.className = 'voice-agent-situation-text'
      const name = document.createElement('span')
      name.className = 'voice-agent-situation-label'
      name.textContent = situationLabel(value)
      text.append(name)
      const description = situationDescription(value)
      if (description) {
        const desc = document.createElement('span')
        desc.className = 'voice-agent-situation-desc'
        desc.textContent = description
        text.append(desc)
      }
      const hint = situationHint(value)
      if (hint) {
        const note = document.createElement('span')
        note.className = 'voice-agent-situation-desc'
        note.textContent = hint
        text.append(note)
      }

      label.append(input, text)
      this.elements.situationOptions.append(label)
    }
  }

  private renderLanguageOptions(): void {
    this.elements.languageOptions.replaceChildren()
    for (const raw of optionValues(this.table, 'language')) {
      const value = String(raw)
      const label = document.createElement('label')
      label.className = 'voice-agent-segmented-option'

      const input = document.createElement('input')
      input.type = 'radio'
      input.name = 'voice-agent-language'
      input.value = value
      input.dataset.testid = `voice-agent-language-${value}`
      input.addEventListener('change', () => {
        if (input.checked) {
          this.choose('language', value)
        }
      })

      const text = document.createElement('span')
      text.textContent = languageLabel(value)
      label.append(input, text)
      this.elements.languageOptions.append(label)
    }
  }

  private renderModelSelect(key: ModelKey, select: HTMLSelectElement): void {
    select.replaceChildren()
    for (const raw of optionValues(this.table, key)) {
      const value = String(raw)
      const option = document.createElement('option')
      option.value = value
      option.textContent = modelLabel(key, value)
      select.append(option)
    }
    select.onchange = () => {
      this.choose(key, select.value)
    }
  }

  private modelControls(): [ModelKey, HTMLElement, HTMLSelectElement][] {
    return [
      ['stt', this.elements.sttField, this.elements.sttSelect],
      ['llm', this.elements.llmField, this.elements.llmSelect],
      ['tts', this.elements.ttsField, this.elements.ttsSelect]
    ]
  }

  private choose(key: VoiceAgentOptionKey, value: string): void {
    this.selections = { ...this.selections, [key]: value }
    rememberSelection(this.storage, key, value)
  }

  private syncControls(): void {
    for (const input of this.elements.situationOptions.querySelectorAll<HTMLInputElement>('input[type="radio"]')) {
      input.checked = input.value === this.selections.situation
    }
    for (const input of this.elements.languageOptions.querySelectorAll<HTMLInputElement>('input[type="radio"]')) {
      input.checked = input.value === this.selections.language
    }
    for (const [key, , select] of this.modelControls()) {
      select.value = this.selections[key] ?? ''
    }
  }

  private syncDisabled(): void {
    for (const control of this.elements.section.querySelectorAll<HTMLInputElement | HTMLSelectElement>(
      'input, select'
    )) {
      control.disabled = this.locked
    }
  }
}

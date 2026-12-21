import type { Lang } from '../../utils/i18n'
import type { BotOptionTable, BotOptionValue } from '../../utils/roomBots'

export const VOICE_AGENT_OPTION_KEYS = ['situation', 'language', 'stt', 'llm', 'tts'] as const

export type VoiceAgentOptionKey = (typeof VOICE_AGENT_OPTION_KEYS)[number]

export type VoiceAgentSelections = Partial<Record<VoiceAgentOptionKey, string>>

export type VoiceAgentOptions = Partial<Record<VoiceAgentOptionKey, BotOptionValue>>

export interface SelectionStorage {
  getItem(key: string): string | null
  setItem(key: string, value: string): void
}

const STORAGE_PREFIX = 'moqt.voiceAgent.'

const DEFAULT_VALUES: Record<VoiceAgentOptionKey, string> = {
  situation: 'assistant',
  language: 'ja',
  stt: 'gemini-transcribe-live-1',
  llm: 'gemini-4-hydrogen',
  tts: 'gemini-3.8-flash-lite-tts'
}

/// The values the table allows for `key`; empty when the table lacks the key or lists none.
export function optionValues(table: BotOptionTable, key: VoiceAgentOptionKey): BotOptionValue[] {
  const values = table[key]
  return Array.isArray(values) && values.length > 0 ? values : []
}

/// The controls to show: keys the table allows at least one value for.
export function visibleOptionKeys(table: BotOptionTable): VoiceAgentOptionKey[] {
  return VOICE_AGENT_OPTION_KEYS.filter((key) => optionValues(table, key).length > 0)
}

/// Validates stored choices against `table` and fills missing or stale ones with the default, or the
/// first allowed value when the default is not allowed. Keys the table lacks stay unselected.
export function resolveSelections(
  table: BotOptionTable,
  stored: Partial<Record<string, string>>,
  uiLanguage: Lang
): VoiceAgentSelections {
  const selections: VoiceAgentSelections = {}
  for (const key of VOICE_AGENT_OPTION_KEYS) {
    const allowed = optionValues(table, key).map(String)
    if (allowed.length === 0) {
      continue
    }
    const remembered = stored[key]
    if (remembered !== undefined && allowed.includes(remembered)) {
      selections[key] = remembered
      continue
    }
    const preferred = key === 'language' ? uiLanguage : DEFAULT_VALUES[key]
    selections[key] = allowed.includes(preferred) ? preferred : allowed[0]
  }
  return selections
}

/// The options object sent with the bot start: only selected keys the table allows.
export function buildBotOptions(table: BotOptionTable, selections: VoiceAgentSelections): VoiceAgentOptions {
  const options: VoiceAgentOptions = {}
  for (const key of VOICE_AGENT_OPTION_KEYS) {
    const chosen = selections[key]
    if (chosen === undefined) {
      continue
    }
    const match = optionValues(table, key).find((value) => String(value) === chosen)
    if (match !== undefined) {
      options[key] = match
    }
  }
  return options
}

export function storedSelections(storage: SelectionStorage): Record<string, string> {
  const stored: Record<string, string> = {}
  for (const key of VOICE_AGENT_OPTION_KEYS) {
    const value = storage.getItem(STORAGE_PREFIX + key)
    if (value !== null) {
      stored[key] = value
    }
  }
  return stored
}

export function rememberSelection(storage: SelectionStorage, key: VoiceAgentOptionKey, value: string): void {
  storage.setItem(STORAGE_PREFIX + key, value)
}

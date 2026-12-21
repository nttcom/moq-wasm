import { expect, test } from '@playwright/test'
import type { BotOptionTable } from '../../utils/roomBots'
import {
  type SelectionStorage,
  type VoiceAgentSelections,
  buildBotOptions,
  rememberSelection,
  resolveSelections,
  storedSelections,
  visibleOptionKeys
} from './settings'

const TABLE: BotOptionTable = {
  stt: ['gemini-transcribe-live-1', 'chirp_3'],
  llm: ['gemini-4-hydrogen', 'gemini-3.8-flash', 'gemini-3.1-pro-preview'],
  tts: ['gemini-3.8-flash-lite-tts', 'gemini-3.8-flash-tts', 'chirp3-hd'],
  situation: ['assistant', 'english-teacher', 'mental-health', 'online-friend', 'moq-wasm-support', 'clinic-reception'],
  language: ['ja', 'en']
}

test('buildBotOptions sends only the chosen keys the table allows', () => {
  // Arrange
  const selections: VoiceAgentSelections = { situation: 'online-friend', language: 'en', stt: 'chirp_3' }

  // Act
  const options = buildBotOptions(TABLE, selections)

  // Assert
  expect(options).toEqual({ situation: 'online-friend', language: 'en', stt: 'chirp_3' })
})

test('buildBotOptions drops a selection the table does not allow', () => {
  // Arrange
  const table: BotOptionTable = { stt: ['chirp_3'] }
  const selections: VoiceAgentSelections = { stt: 'gemini-transcribe-live-1', llm: 'gemini-4-hydrogen' }

  // Act
  const options = buildBotOptions(table, selections)

  // Assert
  expect(options).toEqual({})
})

test('visibleOptionKeys hides keys the table lacks or leaves empty', () => {
  // Arrange
  const table: BotOptionTable = { situation: ['assistant'], language: [], stt: ['chirp_3'], llm: [] }

  // Act
  const keys = visibleOptionKeys(table)

  // Assert
  expect(keys).toEqual(['situation', 'stt'])
})

test('resolveSelections keeps valid stored choices and drops unknown or stale ones', () => {
  // Arrange
  const stored = {
    situation: 'online-friend',
    language: 'en',
    stt: 'retired-model',
    llm: 'gemini-3.1-pro-preview',
    unknown: 'ignored'
  }

  // Act
  const selections = resolveSelections(TABLE, stored, 'ja')

  // Assert
  expect(selections).toEqual({
    situation: 'online-friend',
    language: 'en',
    stt: 'gemini-transcribe-live-1',
    llm: 'gemini-3.1-pro-preview',
    tts: 'gemini-3.8-flash-lite-tts'
  })
  expect('unknown' in selections).toBe(false)
})

test('resolveSelections defaults the language to the page UI language', () => {
  // Arrange / Act / Assert
  expect(resolveSelections(TABLE, {}, 'en').language).toBe('en')
  expect(resolveSelections(TABLE, {}, 'ja').language).toBe('ja')
})

test('resolveSelections falls back to the first allowed value when the default is not in the table', () => {
  // Arrange
  const table: BotOptionTable = {
    situation: ['clinic-reception'],
    language: ['en'],
    stt: ['chirp_3'],
    llm: ['gemini-3.8-flash'],
    tts: ['chirp3-hd']
  }

  // Act
  const selections = resolveSelections(table, { stt: 'gemini-transcribe-live-1' }, 'ja')

  // Assert
  expect(selections).toEqual({
    situation: 'clinic-reception',
    language: 'en',
    stt: 'chirp_3',
    llm: 'gemini-3.8-flash',
    tts: 'chirp3-hd'
  })
})

test('resolveSelections leaves keys the table lacks unselected and buildBotOptions omits them', () => {
  // Arrange
  const table: BotOptionTable = { situation: ['assistant'], language: ['ja', 'en'] }
  const stored = { stt: 'chirp_3' }

  // Act
  const selections = resolveSelections(table, stored, 'ja')
  const options = buildBotOptions(table, { ...selections, stt: 'chirp_3' })

  // Assert
  expect(selections).toEqual({ situation: 'assistant', language: 'ja' })
  expect(options).toEqual({ situation: 'assistant', language: 'ja' })
})

test('storedSelections reads each remembered key and rememberSelection stores one', () => {
  // Arrange
  const data = new Map<string, string>([
    ['moqt.voiceAgent.situation', 'online-friend'],
    ['moqt.other', 'ignored']
  ])
  const storage: SelectionStorage = {
    getItem: (key) => data.get(key) ?? null,
    setItem: (key, value) => {
      data.set(key, value)
    }
  }

  // Act
  rememberSelection(storage, 'stt', 'chirp_3')
  const stored = storedSelections(storage)

  // Assert
  expect(stored).toEqual({ situation: 'online-friend', stt: 'chirp_3' })
})

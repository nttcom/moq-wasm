import { expect, test } from '@playwright/test'
import {
  type LiveCaptions,
  freshCaptions,
  parseLiveCaption,
  parseTranscriberStatus,
  transcriptRecordKey
} from './transcript'

test('the transcriber status names its recognizer and state, and anything else reads as none', () => {
  // Arrange
  const encodeJson = (value: unknown) => new TextEncoder().encode(JSON.stringify(value))

  // Act / Assert
  expect(parseTranscriberStatus(encodeJson({ asr: 'qwen3-asr', state: 'starting' }))).toEqual({
    asr: 'qwen3-asr',
    state: 'starting'
  })
  expect(parseTranscriberStatus(encodeJson({ asr: 'qwen3-asr', state: 'loading' }))).toBeUndefined()
})

test("a speaker's records that arrive within a second of each other all stay in the caption", () => {
  // Arrange
  const fragments = ['音声を', '聞いてみたいと', '思います'].map((text, i) => ({
    startedAtMs: 54_000 + i * 600,
    speaker: 'alice',
    text,
    live: true
  }))
  const arrivals = new Map(fragments.map((record, i) => [transcriptRecordKey(record), 60_000 + i * 600]))

  // Act
  const captions = freshCaptions(fragments, arrivals, 61_500)

  // Assert
  expect(captions.get('alice')).toBe('音声を 聞いてみたいと 思います')
})

test('a caption keeps the end of a long run of records', () => {
  // Arrange
  const records = Array.from({ length: 10 }, (_, i) => ({
    startedAtMs: i * 1_000,
    speaker: 'bob',
    text: `${i}`.repeat(9),
    live: true
  }))
  const arrivals = new Map(records.map((record) => [transcriptRecordKey(record), 10_000]))

  // Act
  const caption = freshCaptions(records, arrivals, 10_000).get('bob')

  // Assert
  expect(caption).toHaveLength(60)
  expect(caption?.endsWith(' 999999999')).toBe(true)
})

test("a live caption follows the speaker's fresh records until its own record replaces it", () => {
  // Arrange
  const earlier = { startedAtMs: 50_000, speaker: 'alice', text: 'こんにちは。', live: true }
  const speaking = { startedAtMs: 52_000, speaker: 'alice', text: '今日は良い' }
  const live: LiveCaptions = new Map([['alice', { caption: speaking, receivedAt: 53_000 }]])
  const arrivals = new Map([
    [transcriptRecordKey(earlier), 52_500],
    [transcriptRecordKey(speaking), 54_000]
  ])

  // Act
  const whileSpeaking = freshCaptions([earlier], arrivals, 54_000, live)
  const replaced = freshCaptions(
    [earlier, { ...speaking, text: '今日は良い天気です。', live: true }],
    arrivals,
    54_000,
    live
  )

  // Assert
  expect(whileSpeaking.get('alice')).toBe('こんにちは。 今日は良い')
  expect(replaced.get('alice')).toBe('こんにちは。 今日は良い天気です。')
})

test('a live caption that stopped growing leaves the tile like a record', () => {
  // Arrange
  const live: LiveCaptions = new Map([
    ['bob', { caption: { startedAtMs: 1_000, speaker: 'bob', text: 'えっと' }, receivedAt: 2_000 }]
  ])

  // Act / Assert
  expect(freshCaptions([], new Map(), 6_999, live).get('bob')).toBe('えっと')
  expect(freshCaptions([], new Map(), 7_000, live).has('bob')).toBe(false)
})

test('a live caption names its utterance start, speaker and text, and anything else reads as none', () => {
  // Arrange
  const encodeJson = (value: unknown) => new TextEncoder().encode(JSON.stringify(value))

  // Act / Assert
  expect(parseLiveCaption(encodeJson({ T: 1_000, speaker: 'alice', text: '今日' }))).toEqual({
    startedAtMs: 1_000,
    speaker: 'alice',
    text: '今日'
  })
  expect(parseLiveCaption(encodeJson({ T: '1000', speaker: 'alice', text: '今日' }))).toBeUndefined()
})

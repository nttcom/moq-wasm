import type { TranscriptRecord } from 'moq-wasm/media'

/// How long a live record stays in its speaker's caption after it arrives.
const CAPTION_MS = 5_000
/// The longest caption a tile shows; a longer one loses its start.
const CAPTION_MAX_CHARS = 60

export function transcriptRecordKey(record: Pick<TranscriptRecord, 'startedAtMs' | 'speaker'>): string {
  return `${record.startedAtMs}:${record.speaker}`
}

/// The text so far of an utterance the transcriber is still hearing, from its `captions` track. `startedAtMs`
/// and `speaker` are those of the transcript record that replaces it once the utterance ends.
export type LiveCaption = { startedAtMs: number; speaker: string; text: string }

/// The latest live caption of each speaker, with when it arrived.
export type LiveCaptions = Map<string, { caption: LiveCaption; receivedAt: number }>

/// The tile caption of each speaker: their records that arrived within `CAPTION_MS` of `now`, joined, then the
/// text so far of the utterance they are speaking, if it arrived within `CAPTION_MS` and no record replaced it.
/// `arrivals` holds when each live record arrived, by `transcriptRecordKey`; a record missing from it is left out.
export function freshCaptions(
  records: TranscriptRecord[],
  arrivals: Map<string, number>,
  now: number,
  live: LiveCaptions = new Map()
): Map<string, string> {
  const fresh = new Map<string, string>()
  const append = (speaker: string, text: string) => {
    const earlier = fresh.get(speaker)
    fresh.set(speaker, (earlier === undefined ? text : `${earlier} ${text}`).slice(-CAPTION_MAX_CHARS))
  }
  const recorded = new Set<string>()
  for (const record of records) {
    const key = transcriptRecordKey(record)
    recorded.add(key)
    const receivedAt = arrivals.get(key)
    if (receivedAt !== undefined && now - receivedAt < CAPTION_MS) {
      append(record.speaker, record.text)
    }
  }
  for (const { caption, receivedAt } of live.values()) {
    if (now - receivedAt < CAPTION_MS && !recorded.has(transcriptRecordKey(caption))) {
      append(caption.speaker, caption.text)
    }
  }
  return fresh
}

export function parseLiveCaption(payload: Uint8Array): LiveCaption | undefined {
  const { T, speaker, text } = JSON.parse(new TextDecoder().decode(payload)) ?? {}
  return typeof T === 'number' && typeof speaker === 'string' && typeof text === 'string'
    ? { startedAtMs: T, speaker, text }
    : undefined
}

/// The transcriber's `status` track: its recognizer, and `starting` until that answers.
export type TranscriberStatus = { asr: string; state: 'starting' | 'ready' }

export function parseTranscriberStatus(payload: Uint8Array): TranscriberStatus | undefined {
  const { asr, state } = JSON.parse(new TextDecoder().decode(payload)) ?? {}
  return typeof asr === 'string' && (state === 'starting' || state === 'ready') ? { asr, state } : undefined
}

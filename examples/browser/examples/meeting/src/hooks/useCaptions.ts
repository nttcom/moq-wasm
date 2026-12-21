import { useEffect, useMemo, useRef, useState } from 'react'
import { getErrorMessage } from '../../../../utils/page'
import { latestBot, startBot, stopBot } from '../../../../utils/roomBots'
import type { TranscriptRecord } from 'moq-wasm/media'
import { type LiveCaptions, type TranscriberStatus, freshCaptions, transcriptRecordKey } from '../media/transcript'
import type { LocalSession } from '../session/localSession'
import { TRANSCRIBER_AVAILABLE, TRANSCRIBER_BOT_TYPE } from '../session/trackNamespace'
import { t } from '../../../../utils/i18n'

/// How often a page that started the transcriber asks `bot-dispatcher` whether it failed before joining the room.
const STARTING_POLL_INTERVAL_MS = 5_000

/// The transcriber's start options (docs/architecture/ai-bots/meeting-transcriber.md); `style: 'intended'`
/// (Haas-ja only) drops fillers and restarts.
export type TranscriberOptions = { asr: string; style?: 'verbatim' | 'intended' }

/// The recognizers the deployed transcriber offers.
export const ASR_CHOICES: { id: string; options: TranscriberOptions; label: string }[] = [
  { id: 'haas-ja', options: { asr: 'haas-ja' }, label: 'Haas-ja (GPU)' },
  { id: 'haas-ja-intended', options: { asr: 'haas-ja', style: 'intended' }, label: 'Haas-ja intended (GPU)' },
  { id: 'cohere-transcribe-2', options: { asr: 'cohere-transcribe-2' }, label: 'Cohere Transcribe 2 (GPU)' },
  {
    id: 'cohere-transcribe-2.0-nano',
    options: { asr: 'cohere-transcribe-2.0-nano' },
    label: 'Cohere Transcribe 2.0 Nano (CPU)'
  },
  { id: 'kanaria-v1.0', options: { asr: 'kanaria-v1.0' }, label: 'Kanaria v1.0 (CPU)' }
]

export type CaptionsControls = {
  /// Whether the transcriber is in the room or this page has started it.
  active: boolean
  /// Whether this page shows captions on the tiles: while `active`, unless hidden with `show(false)`.
  on: boolean
  /// Starts the transcriber with `options`; a transcriber already in the room keeps its own.
  start: (options: TranscriberOptions) => void
  /// Stops the transcriber for everyone in the room.
  stop: () => void
  /// Affects this page's tile captions only.
  show: (shown: boolean) => void
  /// `undefined` until the transcriber's status arrives and after it leaves.
  status: TranscriberStatus | undefined
  /// Why this page failed to start or stop the transcriber.
  error: string | undefined
  /// The room's transcript while the transcriber is in the room, whether or not `on`.
  records: TranscriptRecord[]
  /// `freshCaptions` of `records` while `on`; empty otherwise.
  captions: Map<string, string>
}

/// `null` in a room the transcriber does not serve. The transcriber is a bot of the room
/// (utils/roomBots.ts), which any page starts and stops; whether it is in the room comes from its
/// namespace, `transcriberPresent`.
export function useCaptions(session: LocalSession, transcriberPresent: boolean): CaptionsControls | null {
  // The bot this page started, until it joins the room or ends.
  const [startingId, setStartingId] = useState<string>()
  const [hidden, setHidden] = useState(false)
  const active = transcriberPresent || startingId !== undefined
  const on = active && !hidden
  const [status, setStatus] = useState<TranscriberStatus>()
  const [error, setError] = useState<string>()
  const [records, setRecords] = useState<TranscriptRecord[]>([])
  const arrivals = useRef(new Map<string, number>())
  const [liveCaptions, setLiveCaptions] = useState<LiveCaptions>(new Map())
  const [now, setNow] = useState(() => Date.now())
  const namespacePrefix = session.trackNamespacePrefix.join('/')

  useEffect(() => {
    if (transcriberPresent) {
      setStartingId(undefined)
    }
  }, [transcriberPresent])

  useEffect(() => {
    if (startingId === undefined) {
      return
    }
    const timer = window.setInterval(() => {
      latestBot(TRANSCRIBER_BOT_TYPE, namespacePrefix)
        .then((bot) => {
          if (bot?.id !== startingId || bot.state === 'failed' || bot.state === 'finished') {
            setStartingId(undefined)
            setError(
              bot?.state === 'failed' ? t('transcriber の起動に失敗しました', 'transcriber failed to start') : undefined
            )
          }
        })
        .catch((caught) => console.warn('[meeting][captions] cannot read the transcriber', caught))
    }, STARTING_POLL_INTERVAL_MS)
    return () => window.clearInterval(timer)
  }, [namespacePrefix, startingId])

  useEffect(() => {
    if (!transcriberPresent) {
      setStatus(undefined)
      return
    }
    return holdSubscription(session, session.subscribeTranscriberStatus(setStatus), 'transcriber status')
  }, [session, transcriberPresent])

  useEffect(() => {
    if (!transcriberPresent) {
      setRecords([])
      arrivals.current.clear()
      return
    }
    const subscribed = session.subscribeTranscript(
      (next) => {
        const receivedAt = Date.now()
        for (const record of next) {
          const key = transcriptRecordKey(record)
          if (record.live && !arrivals.current.has(key)) {
            arrivals.current.set(key, receivedAt)
          }
        }
        setRecords(next)
      },
      () => setRecords([])
    )
    return holdSubscription(session, subscribed, 'transcript')
  }, [session, transcriberPresent])

  useEffect(() => {
    if (!transcriberPresent) {
      setLiveCaptions(new Map())
      return
    }
    const subscribed = session.subscribeTranscriberCaptions((caption) => {
      const receivedAt = Date.now()
      setLiveCaptions((previous) => new Map(previous).set(caption.speaker, { caption, receivedAt }))
      setNow(receivedAt)
    })
    return holdSubscription(session, subscribed, 'transcriber captions')
  }, [session, transcriberPresent])

  useEffect(() => {
    if (!transcriberPresent) {
      return
    }
    const timer = window.setInterval(() => setNow(Date.now()), 1_000)
    return () => window.clearInterval(timer)
  }, [transcriberPresent])

  const captions = useMemo(
    () => (on ? freshCaptions(records, arrivals.current, now, liveCaptions) : new Map<string, string>()),
    [liveCaptions, now, on, records]
  )

  if (!TRANSCRIBER_AVAILABLE) {
    return null
  }
  return {
    active,
    on,
    start: (options) => {
      setError(undefined)
      setHidden(false)
      startBot(TRANSCRIBER_BOT_TYPE, namespacePrefix, options)
        .then((bot) => setStartingId(bot.id))
        .catch((caught) => setError(getErrorMessage(caught)))
    },
    stop: () => {
      setStartingId(undefined)
      latestBot(TRANSCRIBER_BOT_TYPE, namespacePrefix)
        .then((bot) => (bot ? stopBot(TRANSCRIBER_BOT_TYPE, bot.id) : undefined))
        .catch((caught) => setError(getErrorMessage(caught)))
    },
    show: (shown) => setHidden(!shown),
    status,
    error,
    records,
    captions
  }
}

/// The effect's cleanup: unsubscribes whether or not the SUBSCRIBE has been answered yet.
function holdSubscription(session: LocalSession, subscribed: Promise<bigint>, track: string): () => void {
  subscribed.catch((reason) => console.warn(`[meeting][captions] ${track} subscribe failed`, reason))
  return () => {
    void subscribed
      .then((id) => (session.isSubscribed(id) ? session.unsubscribe(id) : undefined))
      .catch(() => undefined)
  }
}

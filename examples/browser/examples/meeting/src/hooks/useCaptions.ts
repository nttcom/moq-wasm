import { useEffect, useMemo, useRef, useState } from 'react'
import { getErrorMessage } from '../../../../utils/page'
import { type BotChoice, botChoices, latestBot, startBot, stopBot } from '../../../../utils/roomBots'
import type { TranscriptRecord } from 'moq-wasm/media'
import { type LiveCaptions, type TranscriberStatus, freshCaptions, transcriptRecordKey } from '../media/transcript'
import type { LocalSession } from '../session/localSession'
import { TRANSCRIBER_AVAILABLE, TRANSCRIBER_BOT_TYPE } from '../session/trackNamespace'
import { t } from '../../../../utils/i18n'

/// How often a page that started the transcriber asks `bot-dispatcher` whether it failed before joining the room.
const STARTING_POLL_INTERVAL_MS = 5_000

export type TranscriberChoices =
  { state: 'loading' } | { state: 'ready'; choices: BotChoice[] } | { state: 'error'; message: string }

export type CaptionsControls = {
  /// Whether the transcriber is in the room or this page has started it.
  active: boolean
  /// Whether this page shows captions on the tiles: while `active`, unless hidden with `show(false)`.
  on: boolean
  /// The recognizers the deployed transcriber offers (GET /bot-types/transcriber).
  choices: TranscriberChoices
  retryChoices: () => void
  /// Starts the transcriber with `options`; a transcriber already in the room keeps its own.
  start: (options: BotChoice['options']) => void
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
  // The transcriber holds no room key, so nothing it publishes is shown in a passphrase room.
  const readable = transcriberPresent && !session.e2ee
  const on = active && !hidden
  const [choices, setChoices] = useState<TranscriberChoices>({ state: 'loading' })
  const [choicesAttempt, setChoicesAttempt] = useState(0)
  const [status, setStatus] = useState<TranscriberStatus>()
  const [error, setError] = useState<string>()
  const [records, setRecords] = useState<TranscriptRecord[]>([])
  const arrivals = useRef(new Map<string, number>())
  const [liveCaptions, setLiveCaptions] = useState<LiveCaptions>(new Map())
  const [now, setNow] = useState(() => Date.now())
  const namespacePrefix = session.trackNamespacePrefix.join('/')

  useEffect(() => {
    if (!TRANSCRIBER_AVAILABLE) {
      return
    }
    let cancelled = false
    setChoices({ state: 'loading' })
    botChoices(TRANSCRIBER_BOT_TYPE)
      .then((choices) => {
        if (!cancelled) {
          setChoices({ state: 'ready', choices })
        }
      })
      .catch((caught) => {
        if (!cancelled) {
          console.warn('[meeting][captions] cannot read the transcriber choices', caught)
          setChoices({ state: 'error', message: getErrorMessage(caught) })
        }
      })
    return () => {
      cancelled = true
    }
  }, [choicesAttempt])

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
    if (!readable) {
      setStatus(undefined)
      return
    }
    return holdSubscription(session, session.subscribeTranscriberStatus(setStatus), 'transcriber status')
  }, [session, readable])

  useEffect(() => {
    if (!readable) {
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
  }, [session, readable])

  useEffect(() => {
    if (!readable) {
      setLiveCaptions(new Map())
      return
    }
    const subscribed = session.subscribeTranscriberCaptions((caption) => {
      const receivedAt = Date.now()
      setLiveCaptions((previous) => new Map(previous).set(caption.speaker, { caption, receivedAt }))
      setNow(receivedAt)
    })
    return holdSubscription(session, subscribed, 'transcriber captions')
  }, [session, readable])

  useEffect(() => {
    if (!readable) {
      return
    }
    const timer = window.setInterval(() => setNow(Date.now()), 1_000)
    return () => window.clearInterval(timer)
  }, [readable])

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
    choices,
    retryChoices: () => setChoicesAttempt((attempt) => attempt + 1),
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

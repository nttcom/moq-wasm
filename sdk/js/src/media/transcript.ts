import {
  type MoqSession,
  type MoqSubscription,
  type PublishDone,
  type PublishDoneCode,
  SessionClosedError
} from '../core/session'
import { RequestError, RequestErrorCode } from '../core/requestError'
import { sdkLog } from '../core/log'
import { botNamespace } from './bots'
import { callPage } from './internal/callPage'
import { isAtOrBefore } from './internal/location'
import { getErrorMessage } from './internal/status'
import { TranscriptTimeline, type TranscriptRecord } from './internal/transcriptTimeline'

export type { TranscriptRecord } from './internal/transcriptTimeline'

const TARGET = 'moq-wasm::media::transcript'
const TRANSCRIBER_BOT_TYPE = 'transcriber'
const TRANSCRIPT_TRACK_NAME = 'transcript'
const RESUBSCRIBE_DELAY_MS = 1_000
const READ_FAILED = 'read failed'
/// `DuplicateSubscription` passes once the session's other subscription to the
/// transcript has ended.
const TRANSIENT_ERROR_CODES: readonly bigint[] = [
  RequestErrorCode.InternalError,
  RequestErrorCode.Timeout,
  RequestErrorCode.DuplicateSubscription
]
/// Subscribing again would end the same way. The others can happen while the transcriber stays.
const FINAL_DONE_CODES: readonly PublishDoneCode[] = [
  'TRACK_ENDED',
  'SUBSCRIPTION_ENDED',
  'UNAUTHORIZED',
  'MALFORMED_TRACK'
]

export type TranscriptSubscription = {
  /// Resolves with the PUBLISH_DONE that ends the transcript: one that is
  /// final, or the last one before a SUBSCRIBE sent again was rejected.
  /// Resolves to `undefined` once the session ends, `close` is called, or a
  /// SUBSCRIBE sent again after a failed read is rejected.
  readonly done: Promise<PublishDone | undefined>
  /// UNSUBSCRIBE. `onRecords` is not called after it.
  close(): Promise<void>
}

/// Follows the room's transcript, the event timeline the `transcriber` bot
/// publishes on the track `transcript` of `botNamespace(room, 'transcriber')`,
/// from the current group on (`MoqSession.subscribeCurrentGroup`). Calls
/// `onRecords` with every record of the timeline, in the order the transcriber
/// published them, each time they change; a record that came with history from
/// the joining FETCH is not `live`.
/// Subscribes again after 1 s when the relay rejects the SUBSCRIBE with
/// `InternalError`, `Timeout` or `DuplicateSubscription`, when reading fails, and when a PUBLISH_DONE
/// other than `TRACK_ENDED`, `SUBSCRIPTION_ENDED`, `UNAUTHORIZED` or
/// `MALFORMED_TRACK` ends the subscription. A record published in between is
/// not `live`.
/// A malformed object or record is skipped. What `onRecords` throws is
/// reported with `reportError`, as an exception of an event listener is, and
/// the later records are still delivered. Rejects with the session's
/// `RequestError` when the relay rejects the first SUBSCRIBE otherwise, as it
/// does while the transcriber is not in the room, so call it once
/// `watchBroadcasts`'s `onBotChange` or `botTypeOf` tells the transcriber
/// arrived.
export async function subscribeTranscript(
  session: MoqSession,
  room: string[],
  onRecords: (records: TranscriptRecord[]) => void
): Promise<TranscriptSubscription> {
  const timeline = new TranscriptTimeline()
  const closing = new AbortController()
  const { signal } = closing
  const warn = (message: string, error: unknown) =>
    sdkLog(session, 'warn', TARGET, message, { error: getErrorMessage(error) })

  const subscribe = async (): Promise<MoqSubscription> => {
    for (;;) {
      try {
        return await session.subscribeCurrentGroup(botNamespace(room, TRANSCRIBER_BOT_TYPE), TRANSCRIPT_TRACK_NAME)
      } catch (error) {
        if (!isTransient(error) || !session.isOpen || signal.aborted) {
          throw error
        }
        warn('subscribing to the transcript failed', error)
        await resubscribeDelay(signal)
      }
    }
  }

  /// Resolves only when reading fails; the end of the subscription comes through its `done`.
  const readFailure = async (subscription: MoqSubscription): Promise<typeof READ_FAILED> => {
    try {
      for await (const object of subscription) {
        if (signal.aborted) {
          break
        }
        const live = !isAtOrBefore(object, subscription.largest)
        if (timeline.add(object.groupId, object.objectId, object.objectPayload, live)) {
          const records = timeline.records()
          callPage(() => onRecords(records))
        }
      }
    } catch (error) {
      if (!(error instanceof SessionClosedError)) {
        warn('reading the transcript failed', error)
        return READ_FAILED
      }
    }
    return new Promise(() => {})
  }

  let current = await subscribe()

  const follow = async (): Promise<PublishDone | undefined> => {
    for (;;) {
      const end = await Promise.race([current.done, readFailure(current)])
      const done = end === READ_FAILED ? undefined : end
      if (signal.aborted || !end || (done && FINAL_DONE_CODES.includes(done.code))) {
        return done
      }
      if (end === READ_FAILED) {
        await current.close().catch((error: unknown) => warn('unsubscribing the transcript failed', error))
      }
      try {
        await resubscribeDelay(signal)
        const next = await subscribe()
        if (signal.aborted) {
          await next.close()
          return undefined
        }
        const ended = current
        current = next
        // Its reader waits on after a PUBLISH_DONE until it is closed.
        void ended.close().catch((error: unknown) => warn('unsubscribing the transcript failed', error))
      } catch (error) {
        if (signal.aborted || !session.isOpen) {
          return undefined
        }
        warn('subscribing to the transcript again failed', error)
        return done
      }
    }
  }

  const done = follow()
  return {
    done,
    close: async () => {
      closing.abort()
      await current.close()
      await done
    }
  }
}

function isTransient(error: unknown): boolean {
  return error instanceof RequestError && TRANSIENT_ERROR_CODES.includes(error.errorCode)
}

/// Rejects once `signal` is aborted.
function resubscribeDelay(signal: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    const aborted = () => {
      clearTimeout(timer)
      reject(signal.reason)
    }
    const timer = setTimeout(() => {
      signal.removeEventListener('abort', aborted)
      resolve()
    }, RESUBSCRIBE_DELAY_MS)
    signal.addEventListener('abort', aborted, { once: true })
    if (signal.aborted) {
      aborted()
    }
  })
}

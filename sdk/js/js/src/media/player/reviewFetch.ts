import { RequestError, RequestErrorCode } from '../../core/requestError'
import { StreamResetError, type StreamResetCode } from '../../core/session'
import { type ReviewFrame, toReviewFrame } from './rewind'
import { type TrackContext, sessionOf, streamId } from './trackContext'
import { getErrorMessage } from '../internal/status'

const FETCH_DEADLINE_MS = 8_000

const EVICTED_RANGE_CODES: bigint[] = [
  RequestErrorCode.InternalError,
  RequestErrorCode.Timeout,
  RequestErrorCode.InvalidRange,
  RequestErrorCode.NoObjects,
  RequestErrorCode.UnknownStatusInRange
]

// The relay resets a FETCH stream with INTERNAL_ERROR when objects of the
// range expired or were evicted from its cache while it served them.
const EVICTED_RANGE_RESET: StreamResetCode = 'INTERNAL_ERROR'

export type FetchFailure = {
  evicted: boolean
  description: string
}

type FetchStreamEnd = { kind: 'fin' } | { kind: 'failed'; error: unknown } | { kind: 'deadline' }

export function isFetchFailure(result: ReviewFrame[] | FetchFailure): result is FetchFailure {
  return !Array.isArray(result)
}

export async function fetchFrames(
  context: TrackContext,
  trackName: string,
  start: bigint,
  end: bigint,
  isCurrent: () => boolean
): Promise<ReviewFrame[] | FetchFailure | undefined> {
  const frames: ReviewFrame[] = []
  const requestId = streamId()
  let response
  try {
    response = await sessionOf(context).fetch(
      context.namespace,
      trackName,
      { groupId: start, objectId: 0n },
      { groupId: end, objectId: 0n }
    )
  } catch (error) {
    if (!isCurrent()) {
      return undefined
    }
    return {
      evicted: error instanceof RequestError && EVICTED_RANGE_CODES.includes(error.errorCode),
      description: getErrorMessage(error)
    }
  }

  const streamEnd = (async (): Promise<FetchStreamEnd> => {
    try {
      for await (const object of response) {
        const frame = toReviewFrame(object)
        context.observer.fetchObject(
          requestId,
          trackName,
          object.groupId,
          object.objectId,
          object.objectPayloadLength,
          frame?.captureMicros
        )
        if (frame && isCurrent()) {
          frame.requestId = requestId
          frames.push(frame)
        }
      }
      return { kind: 'fin' }
    } catch (error) {
      return { kind: 'failed', error }
    }
  })()
  const outcome = await waitForFetchStreamEnd(streamEnd)
  context.observer.fetchFinished(requestId)
  if (!isCurrent()) {
    return undefined
  }
  if (outcome.kind === 'failed') {
    const { error } = outcome
    return {
      evicted: error instanceof StreamResetError && error.code === EVICTED_RANGE_RESET,
      description: getErrorMessage(error)
    }
  }
  if (outcome.kind === 'deadline') {
    context.log(
      'warn',
      `fetch ${trackName}: no stream end within ${FETCH_DEADLINE_MS} ms, playing ${frames.length} objects`
    )
  }
  return frames
}

async function waitForFetchStreamEnd(streamEnd: Promise<FetchStreamEnd>): Promise<FetchStreamEnd> {
  let timer: ReturnType<typeof setTimeout> | undefined
  const deadline = new Promise<FetchStreamEnd>((resolve) => {
    timer = setTimeout(() => resolve({ kind: 'deadline' }), FETCH_DEADLINE_MS)
  })
  try {
    return await Promise.race([streamEnd, deadline])
  } finally {
    clearTimeout(timer)
  }
}

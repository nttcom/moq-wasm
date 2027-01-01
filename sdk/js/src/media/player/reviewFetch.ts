import { RequestError, RequestErrorCode } from '../../core/requestError'
import { StreamResetError, type StreamResetCode } from '../../core/session'
import { type ReviewFrame, toReviewFrame } from './rewind'
import { type PlayedTrack, type TrackContext, nextDeliveryId, sessionOf } from './trackContext'
import { catalogTrackNamespace } from '../catalog'
import { getErrorMessage } from '../internal/status'

const FETCH_DEADLINE_MS = 8_000

const EVICTED_RANGE_CODES: bigint[] = [
  RequestErrorCode.InternalError,
  RequestErrorCode.Timeout,
  RequestErrorCode.NotSupported,
  RequestErrorCode.InvalidRange,
  RequestErrorCode.NoObjects,
  RequestErrorCode.UnknownStatusInRange
]

const EVICTED_RANGE_RESETS: StreamResetCode[] = ['INTERNAL_ERROR', 'UNKNOWN_OBJECT_STATUS']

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
  { name: trackName, track }: PlayedTrack,
  start: bigint,
  end: bigint,
  isCurrent: () => boolean,
  /// Whether the track is known to exist, so that `TRACK_DOES_NOT_EXIST` means
  /// nobody can serve it any more.
  trackExists: boolean
): Promise<ReviewFrame[] | FetchFailure | undefined> {
  const frames: ReviewFrame[] = []
  const deliveryId = nextDeliveryId()
  let response
  try {
    response = await sessionOf(context).fetch(
      catalogTrackNamespace(track, context.namespace),
      trackName,
      { groupId: start, objectId: 0n },
      { groupId: end, objectId: 0n },
      { keys: context.keys }
    )
  } catch (error) {
    if (!isCurrent()) {
      return undefined
    }
    return {
      evicted:
        error instanceof RequestError &&
        (EVICTED_RANGE_CODES.includes(error.errorCode) ||
          (trackExists && error.errorCode === RequestErrorCode.TrackDoesNotExist)),
      description: getErrorMessage(error)
    }
  }

  const streamEnd = (async (): Promise<FetchStreamEnd> => {
    try {
      for await (const object of response) {
        const frame = toReviewFrame(object)
        context.observer.fetchObject(
          deliveryId,
          trackName,
          object.groupId,
          object.objectId,
          object.objectPayloadLength,
          frame?.captureMicros
        )
        if (frame && isCurrent()) {
          frame.deliveryId = deliveryId
          frames.push(frame)
        }
      }
      return { kind: 'fin' }
    } catch (error) {
      return { kind: 'failed', error }
    }
  })()
  const outcome = await waitForFetchStreamEnd(streamEnd)
  context.observer.fetchFinished(deliveryId)
  if (!isCurrent()) {
    return undefined
  }
  if (outcome.kind === 'failed') {
    const { error } = outcome
    return {
      evicted: error instanceof StreamResetError && EVICTED_RANGE_RESETS.includes(error.code),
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

import { RequestError, RequestErrorCode } from '../../core/requestError'

export const PUBLISHER_RENDEZVOUS_MS = 10_000

export type PublisherAbsence = 'timedOut' | 'absent'

export function publisherAbsence(error: unknown): PublisherAbsence | undefined {
  if (!(error instanceof RequestError)) {
    return undefined
  }
  switch (error.errorCode) {
    case RequestErrorCode.Timeout:
      return 'timedOut'
    case RequestErrorCode.TrackDoesNotExist:
      return 'absent'
    default:
      return undefined
  }
}

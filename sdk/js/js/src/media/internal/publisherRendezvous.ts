import { RequestError, RequestErrorCode } from '../../core/requestError'

/// How long a SUBSCRIBE asks the relay to wait for the track's publisher
/// (RENDEZVOUS_TIMEOUT, draft-18 §10.2.6); this repo's relay caps it at 10 s
/// by default.
export const PUBLISHER_RENDEZVOUS_MS = 10_000

/// Why a SUBSCRIBE found no publisher: `timedOut` when the relay held it for
/// the publisher until the rendezvous timeout, so it can be sent again at once;
/// `absent` when the relay answered TRACK_DOES_NOT_EXIST at once (a draft-14
/// session, or no rendezvous asked), so wait before sending it again.
export type PublisherAbsence = 'timedOut' | 'absent'

/// `undefined` for a failure other than a missing publisher.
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

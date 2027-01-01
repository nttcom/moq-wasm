export const RequestErrorCode = {
  InternalError: 0x0n,
  Timeout: 0x2n,
  NotSupported: 0x3n,
  TrackDoesNotExist: 0x4n,
  InvalidRange: 0x5n,
  NoObjects: 0x6n,
  UnknownStatusInRange: 0x8n,
  /// draft-18's number (§10.6) on every draft: draft-14 has none.
  DuplicateSubscription: 0x19n
} as const

/// A request the relay rejected, with the draft-14 error code, or draft-18's
/// `DuplicateSubscription`.
export class RequestError extends Error {
  readonly errorCode: bigint
  readonly reasonPhrase: string

  constructor(messageType: string, response: { errorCode: bigint; reasonPhrase: string }) {
    super(`${messageType} ${response.errorCode}: ${response.reasonPhrase}`)
    this.errorCode = response.errorCode
    this.reasonPhrase = response.reasonPhrase
  }
}

/// @internal
export async function request<T>(messageType: string, send: () => Promise<T>): Promise<T> {
  try {
    return await send()
  } catch (error) {
    if (error instanceof Error && typeof (error as { code?: unknown }).code === 'bigint') {
      throw new RequestError(messageType, {
        errorCode: (error as Error & { code: bigint }).code,
        reasonPhrase: error.message
      })
    }
    throw error
  }
}

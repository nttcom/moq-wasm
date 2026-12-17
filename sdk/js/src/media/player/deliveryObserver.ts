export type DeliveryKind = 'subscribe' | 'fetch'

/// Live playback follows a subscription, review playback a FETCH; each keeps
/// its own playhead so a rewind does not move the live one.
export type Playhead = {
  kind: DeliveryKind
  deliveryId: bigint
  groupId: bigint
  objectId: bigint
  captureMicros: number
}

export interface DeliveryObserver {
  label(deliveryId: bigint, track: string): void
  /// A subgroup stream of the subscription started.
  opened(deliveryId: bigint, groupId: bigint): void
  object(
    deliveryId: bigint,
    groupId: bigint,
    objectId: bigint,
    payloadLength: number,
    endsGroup: boolean,
    now?: number,
    captureMicros?: number
  ): void
  /// One FETCH response is one stream however many groups it spans; the
  /// delivery id stands in for the group id in the row key.
  fetchObject(
    deliveryId: bigint,
    track: string,
    groupId: bigint,
    objectId: bigint,
    payloadLength: number,
    captureMicros?: number
  ): void
  fetchFinished(deliveryId: bigint): void
  forget(deliveryId: bigint): void
  setPlayhead(playhead: Playhead): void
  clearPlayhead(kind: DeliveryKind): void
}

export const UNOBSERVED_DELIVERIES: DeliveryObserver = {
  label: () => {},
  opened: () => {},
  object: () => {},
  fetchObject: () => {},
  fetchFinished: () => {},
  forget: () => {},
  setPlayhead: () => {},
  clearPlayhead: () => {}
}

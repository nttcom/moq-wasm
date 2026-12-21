import {
  type MoqSession,
  type MoqSubscription,
  type ReceivedObject,
  type StreamResetCode,
  StreamResetError,
  SessionClosedError
} from '../../core/session'
import { readLocHeader } from '../internal/loc'
import { isAtOrBefore } from '../internal/location'
import type { DeliveryObserver } from './deliveryObserver'
import type { MediaCatalogTrack } from '../catalog'
import type { KeyRing } from '../keyRing'

export type Packaging = 'loc' | 'cmaf'

export type { MediaKind } from '../internal/encoders/sourceEncoding'

export type PlayerLogLevel = 'info' | 'warn' | 'error'

export type PlayedTrack = { name: string; track: MediaCatalogTrack }

export type ObjectHandler = (groupId: bigint, object: ReceivedObject, cached: boolean) => void

export type ResetHandler = (groupId: bigint, code: StreamResetCode) => void

export type TrackContext = {
  session: MoqSession | undefined
  namespace: string[]
  keys?: KeyRing
  observer: DeliveryObserver
  log: (level: PlayerLogLevel, message: string) => void
}

export function sessionOf(context: TrackContext): MoqSession {
  if (!context.session) {
    throw new Error('the player has not started')
  }
  return context.session
}

let lastDeliveryId = 0n

export function nextDeliveryId(): bigint {
  return ++lastDeliveryId
}

export function observedObjectHandler(
  context: TrackContext,
  deliveryId: bigint,
  track: string,
  handler: ObjectHandler
): ObjectHandler {
  context.observer.label(deliveryId, track)
  return (groupId, object, cached) => {
    context.observer.object(
      deliveryId,
      groupId,
      object.objectId,
      object.objectPayloadLength,
      object.objectStatus != null,
      Date.now(),
      readLocHeader(object.locHeader).timestampMicros
    )
    handler(groupId, object, cached)
  }
}

export async function readGroups(
  context: TrackContext,
  deliveryId: bigint,
  subscription: MoqSubscription,
  handler: ObjectHandler,
  onReset: ResetHandler
): Promise<void> {
  const streams: Promise<void>[] = []
  try {
    for await (const group of subscription.groups()) {
      context.observer.opened(deliveryId, group.groupId)
      streams.push(
        (async () => {
          for await (const object of group) {
            handler(group.groupId, object, false)
          }
        })().catch((error: unknown) => {
          context.log('info', `group ${group.groupId} ended early: ${error}`)
          if (error instanceof StreamResetError) {
            onReset(group.groupId, error.code)
          }
        })
      )
    }
  } catch (error) {
    if (!(error instanceof SessionClosedError)) {
      context.log('warn', `subscription read failed: ${error}`)
    }
  }
  await Promise.all(streams)
}

export async function readObjects(
  context: TrackContext,
  deliveryId: bigint,
  subscription: MoqSubscription,
  handler: ObjectHandler,
  onReset: ResetHandler = () => {}
): Promise<void> {
  let openedGroupId: bigint | undefined
  try {
    for await (const event of subscription.events()) {
      if (event.kind === 'reset') {
        context.log('info', `group ${event.groupId} ended early: reset with ${event.code}`)
        onReset(event.groupId, event.code)
        continue
      }
      const object = event.object
      if (object.groupId !== openedGroupId) {
        openedGroupId = object.groupId
        context.observer.opened(deliveryId, object.groupId)
      }
      handler(object.groupId, object, isAtOrBefore(object, subscription.largest))
    }
  } catch (error) {
    if (!(error instanceof SessionClosedError)) {
      context.log('warn', `subscription read failed: ${error}`)
    }
  }
}

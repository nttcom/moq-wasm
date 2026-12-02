import type { MoqSubscribeGroupStartOptions, PublishDone } from '../../core/session'
import { getErrorMessage } from '../internal/status'
import { type ObjectHandler, type TrackContext, nextDeliveryId, readJoinedObjects, sessionOf } from './trackContext'

export async function subscribeAddedTrack(
  context: TrackContext,
  namespace: string[],
  name: string,
  options: MoqSubscribeGroupStartOptions,
  onObject: ObjectHandler,
  onEnded: ((done: PublishDone) => void) | undefined
): Promise<() => Promise<void>> {
  const subscription = await sessionOf(context).subscribeCurrentGroup(namespace, name, options)
  let closed = false
  void readJoinedObjects(context, nextDeliveryId(), subscription, (groupId, object, cached) => {
    if (!closed) {
      onObject(groupId, object, cached)
    }
  })
  void subscription.done.then((done) => {
    if (done && !closed) {
      onEnded?.(done)
    }
  })
  return async () => {
    if (closed) {
      return
    }
    closed = true
    if (context.session?.isOpen) {
      await subscription.close().catch((error: unknown) => {
        context.log('warn', `unsubscribe ${name}: ${getErrorMessage(error)}`)
      })
    }
  }
}

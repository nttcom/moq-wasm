import {
  type MoqLocation,
  type MoqSubscribeOptions,
  type MoqSubscription,
  type PublishDone,
  type ReceivedObject,
  SessionClosedError
} from '../../core/session'
import { type TrackContext, nextDeliveryId, observedObjectHandler, sessionOf } from './trackContext'
import { getErrorMessage } from '../internal/status'
import { endAfter } from '../internal/location'
import { TEXT_PRIORITY } from './trackPriority'
import type { CatalogDecryptionError } from './broadcastCatalog'

export type TextTrackHandler = (text: string, groupId: bigint, objectId: bigint) => void

type TextTrackOptions = {
  /// Where the track is published, when not in the catalog's namespace.
  namespace?: string[]
  currentGroup?: boolean
  /// Called when the track has no object yet, or the FETCH of the `currentGroup`
  /// fails or returns no payload; live objects are still delivered, and may
  /// arrive before the older ones of the FETCH.
  /// Setting it reads the group with a FETCH of its own, because
  /// `subscribeCurrentGroup` does not report that its joining FETCH failed.
  /// `onEnded` is called after that FETCH finishes.
  onCurrentGroupMissing?: (error: unknown) => void
  onEnded?: (done: PublishDone) => void
  priority?: number
  delivery?: Pick<MoqSubscribeOptions, 'deliveryTimeoutMs' | 'groupOrder'>
  rendezvousTimeoutMs?: number
  onDecryptionOutcome?: (reason: CatalogDecryptionError | undefined) => void
}

type TextSubscription = { deliveryId: bigint; name: string; handle: MoqSubscription }

export class TextTracks {
  private readonly subscribed: TextSubscription[] = []

  constructor(private readonly context: TrackContext) {}

  async subscribe(
    name: string,
    onText: TextTrackHandler,
    options: TextTrackOptions = {}
  ): Promise<() => Promise<void>> {
    const namespace = options.namespace ?? this.context.namespace
    const session = sessionOf(this.context)
    const subscribe = {
      priority: options.priority ?? TEXT_PRIORITY,
      rendezvousTimeoutMs: options.rendezvousTimeoutMs,
      ...options.delivery,
      keys: this.context.keys
    }
    const handle =
      options.currentGroup && !options.onCurrentGroupMissing
        ? await session.subscribeCurrentGroup(namespace, name, subscribe)
        : await session.subscribe(namespace, name, subscribe)
    const subscription = { deliveryId: nextDeliveryId(), name, handle }
    this.subscribed.push(subscription)
    const { onDecryptionOutcome } = options
    if (onDecryptionOutcome) {
      handle.setDecryptionOutcomeListener((reason) => {
        if (this.subscribed.includes(subscription)) {
          onDecryptionOutcome(reason)
        }
      })
    }
    const observed = observedObjectHandler(
      this.context,
      subscription.deliveryId,
      name,
      (groupId, { objectId, objectPayload }) => {
        if (objectPayload.byteLength > 0) {
          onText(new TextDecoder().decode(objectPayload), groupId, objectId)
        }
      }
    )
    const receive = (object: ReceivedObject) => {
      if (this.subscribed.includes(subscription)) {
        observed(object.groupId, object, false)
      }
    }
    const onMissing = options.currentGroup ? options.onCurrentGroupMissing : undefined
    const fetched =
      onMissing &&
      this.fetchCurrentGroup(namespace, name, handle.largest, receive).catch((error: unknown) => {
        if (this.subscribed.includes(subscription)) {
          onMissing(error)
        }
      })
    void handle.done.then(async (done) => {
      if (done) {
        // PUBLISH_DONE ends the subscription only; the FETCH still delivers.
        await fetched
        this.end(subscription, done, options.onEnded)
      }
    })
    void (async () => {
      for await (const object of handle) {
        receive(object)
      }
    })().catch((error: unknown) => {
      if (!(error instanceof SessionClosedError)) {
        this.context.log('info', `${name} read ended: ${error}`)
      }
    })
    this.context.log('info', `subscribed ${namespace.join('/')}/${name}`)
    return () => {
      const index = this.subscribed.indexOf(subscription)
      return this.close(index < 0 ? [] : this.subscribed.splice(index, 1))
    }
  }

  private async fetchCurrentGroup(
    namespace: string[],
    name: string,
    largest: MoqLocation | undefined,
    receive: (object: ReceivedObject) => void
  ): Promise<void> {
    if (!largest) {
      throw new Error('the track has no object')
    }
    const objects = await sessionOf(this.context).fetch(
      namespace,
      name,
      { groupId: largest.groupId, objectId: 0n },
      { groupId: largest.groupId, objectId: endAfter(largest) },
      { keys: this.context.keys }
    )
    let received = false
    for await (const object of objects) {
      received ||= object.objectPayload.byteLength > 0
      receive(object)
    }
    if (!received) {
      throw new Error('the FETCH returned no object')
    }
  }

  private end(subscription: TextSubscription, done: PublishDone, onEnded: TextTrackOptions['onEnded']): void {
    const index = this.subscribed.indexOf(subscription)
    if (index < 0) {
      return
    }
    this.subscribed.splice(index, 1)
    this.context.log('info', `${subscription.name} ended by the publisher`)
    onEnded?.(done)
  }

  async unsubscribeAll(): Promise<void> {
    await this.close(this.subscribed.splice(0))
  }

  private async close(removed: TextSubscription[]): Promise<void> {
    for (const { deliveryId, name, handle } of removed) {
      this.context.observer.forget(deliveryId)
      if (this.context.session?.isOpen) {
        await handle.close().catch((error: unknown) => {
          this.context.log('warn', `unsubscribe ${name}: ${getErrorMessage(error)}`)
        })
      }
    }
  }
}

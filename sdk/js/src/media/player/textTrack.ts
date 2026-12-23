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

export type TextTrackHandler = (text: string, groupId: bigint) => void

type TextTrackOptions = {
  currentGroup?: boolean
  /// Called when a `currentGroup` track is read with `SUBSCRIBE` and a standalone
  /// FETCH, and the FETCH fails or returns no object with a payload.
  /// `subscribeCurrentGroup` reads the group through a joining FETCH whose
  /// failure moqt only logs at debug level, so a one-object track such as a VOD
  /// media timeline would wait forever.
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
    const { namespace } = this.context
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
    if (options.onDecryptionOutcome) {
      handle.setDecryptionOutcomeListener(options.onDecryptionOutcome)
    }
    const subscription = { deliveryId: nextDeliveryId(), name, handle }
    this.subscribed.push(subscription)
    const observed = observedObjectHandler(
      this.context,
      subscription.deliveryId,
      name,
      (groupId, { objectPayload }) => {
        if (objectPayload.byteLength > 0) {
          onText(new TextDecoder().decode(objectPayload), groupId)
        }
      }
    )
    void handle.done.then((done) => done && this.end(subscription, done, options.onEnded))
    void (async () => {
      for await (const object of handle) {
        if (this.subscribed.includes(subscription)) {
          observed(object.groupId, object, false)
        }
      }
    })().catch((error: unknown) => {
      if (!(error instanceof SessionClosedError)) {
        this.context.log('info', `${name} read ended: ${error}`)
      }
    })
    if (options.currentGroup && options.onCurrentGroupMissing) {
      const largest = handle.largest
      if (largest) {
        void this.fetchCurrentGroup(subscription, largest, observed, options.onCurrentGroupMissing)
      }
    }
    this.context.log('info', `subscribed ${namespace.join('/')}/${name}`)
    return () => {
      const index = this.subscribed.indexOf(subscription)
      return this.close(index < 0 ? [] : this.subscribed.splice(index, 1))
    }
  }

  private async fetchCurrentGroup(
    subscription: TextSubscription,
    largest: MoqLocation,
    observed: (groupId: bigint, object: ReceivedObject, cached: boolean) => void,
    onMissing: (error: unknown) => void
  ): Promise<void> {
    const { namespace } = this.context
    const session = sessionOf(this.context)
    let received = false
    try {
      const objects = await session.fetch(
        namespace,
        subscription.name,
        { groupId: largest.groupId, objectId: 0n },
        { groupId: largest.groupId, objectId: endAfter(largest) },
        { keys: this.context.keys }
      )
      for await (const object of objects) {
        if (!this.subscribed.includes(subscription)) {
          return
        }
        if (object.objectPayload.byteLength > 0) {
          received = true
        }
        observed(object.groupId, object, false)
      }
      if (!received && this.subscribed.includes(subscription)) {
        onMissing(new Error('the FETCH returned no object'))
      }
    } catch (error) {
      if (this.subscribed.includes(subscription)) {
        onMissing(error)
      }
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

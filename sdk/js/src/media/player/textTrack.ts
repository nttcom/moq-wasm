import {
  type MoqSubscribeOptions,
  type MoqSubscription,
  type PublishDone,
  SessionClosedError
} from '../../core/session'
import { type TrackContext, nextDeliveryId, observedObjectHandler, sessionOf } from './trackContext'
import { getErrorMessage } from '../internal/status'
import { TEXT_PRIORITY } from './trackPriority'
import type { CatalogDecryptionError } from './broadcastCatalog'

export type TextTrackHandler = (text: string, groupId: bigint) => void

type TextTrackOptions = {
  currentGroup?: boolean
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
      ...(this.context.keys ? { keys: this.context.keys } : {})
    }
    const handle = options.currentGroup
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
    this.context.log('info', `subscribed ${namespace.join('/')}/${name}`)
    return () => {
      const index = this.subscribed.indexOf(subscription)
      return this.close(index < 0 ? [] : this.subscribed.splice(index, 1))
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

import type { MoqSubscribeOptions, MoqSubscription, PublishDone } from '../../core/session'
import { type TrackContext, observedObjectHandler, sessionOf, streamId } from './trackContext'
import { getErrorMessage } from '../internal/status'
import { TEXT_PRIORITY } from './trackPriority'

export type TextTrackHandler = (text: string, groupId: bigint) => void

type TextTrackOptions = {
  /// Reads the group the largest object is in from its first object too
  /// (SUBSCRIBE with a joining FETCH, draft-ietf-moq-msf-02 §5).
  currentGroup?: boolean
  /// Called when the publisher ends the track with PUBLISH_DONE.
  onEnded?: (done: PublishDone) => void
  /// The Subscriber Priority, `TEXT_PRIORITY` by default.
  priority?: number
  /// For a track whose every object replaces the one before, so that a late
  /// object need not be delivered.
  delivery?: Pick<MoqSubscribeOptions, 'deliveryTimeoutMs' | 'groupOrder'>
  /// Asks the relay to wait this long for the track's publisher.
  rendezvousTimeoutMs?: number
}

type TextSubscription = { id: bigint; name: string; handle: MoqSubscription }

export class TextTracks {
  private readonly subscribed: TextSubscription[] = []

  constructor(private readonly context: TrackContext) {}

  /// Resolves to a function that unsubscribes this subscription only; like
  /// `unsubscribeAll`, it never rejects.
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
      ...options.delivery
    }
    const handle = options.currentGroup
      ? await session.subscribeCurrentGroup(namespace, name, subscribe)
      : await session.subscribe(namespace, name, subscribe)
    const subscription = { id: streamId(), name, handle }
    this.subscribed.push(subscription)
    const observed = observedObjectHandler(this.context, subscription.id, name, (groupId, object) =>
      deliverText(object.objectPayload, groupId, onText)
    )
    void handle.done.then((done) => done && this.end(name, subscription, done, options.onEnded))
    void (async () => {
      for await (const object of handle) {
        if (this.subscribed.includes(subscription)) {
          observed(object.groupId, object, false)
        }
      }
    })().catch((error: unknown) => this.context.log('info', `${name} read ended: ${error}`))
    this.context.log('info', `subscribed ${namespace.join('/')}/${name}`)
    return () => {
      const index = this.subscribed.indexOf(subscription)
      return this.close(index < 0 ? [] : this.subscribed.splice(index, 1))
    }
  }

  private end(
    name: string,
    subscription: TextSubscription,
    done: PublishDone,
    onEnded: ((done: PublishDone) => void) | undefined
  ): void {
    const index = this.subscribed.indexOf(subscription)
    if (index < 0) {
      return
    }
    this.subscribed.splice(index, 1)
    this.context.log('info', `${name} ended by the publisher`)
    onEnded?.(done)
  }

  /// Never rejects: a failed UNSUBSCRIBE is logged and the other tracks are
  /// still unsubscribed.
  async unsubscribeAll(): Promise<void> {
    await this.close(this.subscribed.splice(0))
  }

  private async close(removed: TextSubscription[]): Promise<void> {
    for (const { id, name, handle } of removed) {
      this.context.observer.forget(id)
      if (this.context.session?.isOpen) {
        await handle.close().catch((error: unknown) => {
          this.context.log('warn', `unsubscribe ${name}: ${getErrorMessage(error)}`)
        })
      }
    }
  }
}

function deliverText(payload: Uint8Array, groupId: bigint, onText: TextTrackHandler): void {
  if (payload.byteLength > 0) {
    onText(new TextDecoder().decode(payload), groupId)
  }
}

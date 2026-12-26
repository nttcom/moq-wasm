import {
  type MoqSubscribeOptions,
  type MoqSubscription,
  type PublishDone,
  checkDeliveryTimeout
} from '../../core/session'
import {
  type MediaKind,
  type ObjectHandler,
  type PlayedTrack,
  type TrackContext,
  observedObjectHandler,
  readGroups,
  readObjects,
  nextDeliveryId,
  sessionOf
} from './trackContext'
import { getErrorMessage } from '../internal/status'
import { type MediaCatalogTrack, catalogTrackNamespace } from '../catalog'
import { AUDIO_PRIORITY, DEFAULT_VIDEO_PRIORITY } from './trackPriority'

const FETCHED_GROUP_OBJECTS = 60
/// Object 0 of each group, its keyframe (draft-23 §3.3.2).
const KEYFRAME_FILTERS: MoqSubscribeOptions['rangeFilters'] = [{ on: 'objectId', ranges: [[0, 0]] }]

type Delivery = Pick<MoqSubscribeOptions, 'deliveryTimeoutMs' | 'groupOrder'>

export type TrackSubscription = PlayedTrack & {
  deliveryId: bigint
  handle: MoqSubscription
  priority: number
  forward: boolean
  forgotten: boolean
}

export class TrackSubscriptions {
  /// Video SUBSCRIBEs ask for keyframes only and never for a new group. Read
  /// by each SUBSCRIBE, so the video is subscribed again after a change.
  keyframesOnly = false
  private readonly subscriptions = new Map<MediaKind, TrackSubscription>()
  private readonly retiring = new Set<TrackSubscription>()
  private forwardPaused = false
  private videoPriority = DEFAULT_VIDEO_PRIORITY
  private updates = Promise.resolve()
  private sent: Delivery

  constructor(
    private readonly context: TrackContext,
    private readonly onPublishDone: (kind: MediaKind, done: PublishDone, leading: boolean) => void,
    delivery: Delivery = {},
    private readonly onGroupReset: (subscription: TrackSubscription, groupId: bigint) => void = () => {}
  ) {
    checkDeliveryTimeout(delivery.deliveryTimeoutMs)
    this.sent = { ...delivery }
  }

  get delivery(): Readonly<Delivery> {
    return this.sent
  }

  setDeliveryTimeout(deliveryTimeoutMs: number | undefined): void {
    checkDeliveryTimeout(deliveryTimeoutMs)
    this.sent = { ...this.sent, deliveryTimeoutMs }
  }

  get(kind: MediaKind): TrackSubscription | undefined {
    return this.subscriptions.get(kind)
  }

  entries(): [MediaKind, TrackSubscription][] {
    return [...this.subscriptions]
  }

  get paused(): boolean {
    return this.forwardPaused
  }

  async subscribe(
    kind: MediaKind,
    wireName: string,
    track: MediaCatalogTrack,
    handler: ObjectHandler,
    groupStart = false
  ): Promise<void> {
    this.subscriptions.set(kind, await this.open(kind, wireName, track, handler, groupStart))
    this.update(kind)
  }

  async open(
    kind: MediaKind,
    wireName: string,
    track: MediaCatalogTrack,
    handler: ObjectHandler,
    groupStart = false
  ): Promise<TrackSubscription> {
    const namespace = catalogTrackNamespace(track, this.context.namespace)
    const session = sessionOf(this.context)
    const forward = !this.forwardPaused
    const joining = groupStart && forward
    const priority = this.priorityOf(kind)
    const keyframes = kind === 'video' && this.keyframesOnly
    const options = {
      priority,
      ...this.sent,
      keys: this.context.keys,
      ...(keyframes && { rangeFilters: KEYFRAME_FILTERS })
    }
    // `subscribeGroupStart` may send NEW_GROUP_REQUEST; keyframes alone take the current group's.
    const handle = !joining
      ? await session.subscribe(namespace, wireName, { forward, ...options })
      : keyframes
        ? await session.subscribeCurrentGroup(namespace, wireName, options)
        : await session.subscribeGroupStart(namespace, wireName, FETCHED_GROUP_OBJECTS, options)
    const subscription: TrackSubscription = {
      deliveryId: nextDeliveryId(),
      handle,
      priority,
      forward,
      name: wireName,
      track,
      forgotten: false
    }
    const observed = observedObjectHandler(this.context, subscription.deliveryId, wireName, handler)
    const read = joining || track.datagram ? readObjects : readGroups
    void read(
      this.context,
      subscription.deliveryId,
      handle,
      (groupId, object, cached) => {
        if (!subscription.forgotten) {
          observed(groupId, object, cached)
        }
      },
      (groupId, code) => {
        if (!subscription.forgotten && code !== 'CANCELLED') {
          this.onGroupReset(subscription, groupId)
        }
      }
    )
    void handle.done.then((done) => done && this.end(kind, subscription, done))
    this.context.log('info', `subscribed ${namespace.join('/')}/${wireName}`)
    return subscription
  }

  async requestNewGroup(subscription: TrackSubscription, largestGroup?: bigint): Promise<void> {
    try {
      await subscription.handle.requestNewGroup(largestGroup)
    } catch (error) {
      this.context.log('warn', `new group of ${subscription.name}: ${getErrorMessage(error)}`)
    }
  }

  handOver(kind: MediaKind, next: TrackSubscription): TrackSubscription | undefined {
    const previous = this.subscriptions.get(kind)
    this.subscriptions.set(kind, next)
    this.update(kind)
    if (previous) {
      this.retiring.add(previous)
    }
    return previous
  }

  async retire(subscription: TrackSubscription): Promise<void> {
    if (this.retiring.delete(subscription)) {
      await this.close(subscription)
    }
  }

  async unsubscribeAll(): Promise<void> {
    const subscriptions = [...this.subscriptions.values(), ...this.retiring]
    this.subscriptions.clear()
    this.retiring.clear()
    this.forwardPaused = false
    for (const subscription of subscriptions) {
      await this.close(subscription)
    }
  }

  async unsubscribe(kind: MediaKind): Promise<void> {
    const subscription = this.subscriptions.get(kind)
    if (!subscription) {
      return
    }
    this.subscriptions.delete(kind)
    await this.close(subscription)
  }

  async close(subscription: TrackSubscription): Promise<void> {
    this.forget(subscription)
    if (sessionOf(this.context).isOpen) {
      try {
        await subscription.handle.close()
      } catch (error) {
        this.context.log('warn', `unsubscribe ${subscription.name}: ${getErrorMessage(error)}`)
        return
      }
    }
    this.context.log('info', `unsubscribed ${subscription.name}`)
  }

  async endBeforeGroup(subscription: TrackSubscription, groupId: bigint): Promise<void> {
    if (sessionOf(this.context).isOpen) {
      await subscription.handle.endBeforeGroup(groupId)
    }
  }

  private end(kind: MediaKind, subscription: TrackSubscription, done: PublishDone): void {
    if (this.retiring.delete(subscription)) {
      this.forget(subscription)
      this.context.log('info', `${subscription.name} ended by the publisher (status ${done.code})`)
      return
    }
    if (this.subscriptions.get(kind) !== subscription) {
      return
    }
    this.subscriptions.delete(kind)
    this.context.observer.forget(subscription.deliveryId)
    this.context.log('info', `${subscription.name} ended by the publisher (status ${done.code})`)
    this.onPublishDone(kind, done, !this.subscriptions.has('video'))
  }

  private forget(subscription: TrackSubscription): void {
    subscription.forgotten = true
    this.context.observer.forget(subscription.deliveryId)
  }

  setVideoPriority(priority: number): void {
    this.videoPriority = priority
    this.update('video')
  }

  private priorityOf(kind: MediaKind): number {
    return kind === 'video' ? this.videoPriority : AUDIO_PRIORITY
  }

  private update(kind: MediaKind): void {
    this.updates = this.updates.then(async () => {
      await this.sendPriority(kind)
      await this.sendForward(kind)
    })
  }

  private async sendPriority(kind: MediaKind): Promise<void> {
    const subscription = this.subscriptions.get(kind)
    const priority = this.priorityOf(kind)
    if (!subscription || subscription.priority === priority || !this.context.session?.isOpen) {
      return
    }
    try {
      await subscription.handle.setPriority(priority)
    } catch (error) {
      this.context.log('error', `priority ${subscription.name}: ${getErrorMessage(error)}`)
      return
    }
    subscription.priority = priority
    this.context.log('info', `${subscription.name} priority ${priority}`)
  }

  pauseForward(): void {
    if (this.forwardPaused) {
      return
    }
    this.forwardPaused = true
    this.updateForward(false)
  }

  resumeForward(): boolean {
    if (!this.forwardPaused) {
      return false
    }
    this.forwardPaused = false
    this.updateForward(true)
    return true
  }

  private updateForward(forward: boolean): void {
    this.updates = this.updates.then(async () => {
      for (const kind of this.subscriptions.keys()) {
        await this.sendForward(kind)
      }
      this.context.log('info', `live subscriptions ${forward ? 'resumed' : 'paused'}`)
    })
  }

  private async sendForward(kind: MediaKind): Promise<void> {
    const subscription = this.subscriptions.get(kind)
    const forward = !this.forwardPaused
    if (!subscription || subscription.forward === forward || !this.context.session?.isOpen) {
      return
    }
    try {
      await subscription.handle.setForward(forward)
    } catch (error) {
      this.context.log('error', `forward ${subscription.name}: ${getErrorMessage(error)}`)
      return
    }
    subscription.forward = forward
    if (forward && kind === 'video' && !this.keyframesOnly) {
      void this.requestNewGroup(subscription)
    }
  }
}

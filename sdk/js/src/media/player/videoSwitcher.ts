import type { ReceivedObject } from '../../core/session'
import type { MediaCatalogTrack } from '../catalog'
import { getErrorMessage } from '../internal/status'
import { RenditionSplice, type SpliceStart } from './renditionSplice'
import type { PlayerLogLevel } from './trackContext'
import type { TrackSubscription, TrackSubscriptions } from './trackSubscriptions'

export type VideoSwitchSubscriptions = Pick<
  TrackSubscriptions,
  'get' | 'open' | 'close' | 'handOver' | 'requestNewGroup' | 'endBeforeGroup' | 'retire'
>

type VideoSwitchHost = {
  subscriptions: VideoSwitchSubscriptions
  play(trackName: string, groupId: bigint, object: ReceivedObject): void
  handedOver(next: TrackSubscription, start: SpliceStart): void
  incomingEnded(): void
  log(level: PlayerLogLevel, message: string): void
}

type VideoSwitch = {
  splice: RenditionSplice
  outgoing: TrackSubscription
  next?: TrackSubscription
  previousName: string
  requestedAfter?: bigint
  askedAgain: boolean
}

export class VideoSwitcher {
  private current: VideoSwitch | undefined

  constructor(private readonly host: VideoSwitchHost) {}

  get waiting(): boolean {
    return this.current !== undefined && !this.current.splice.incomingPlaying
  }

  async begin(
    outgoing: TrackSubscription,
    name: string,
    track: MediaCatalogTrack,
    outgoingNewestGroup: bigint | undefined,
    previousName: string
  ): Promise<void> {
    const pending: VideoSwitch = {
      splice: new RenditionSplice(outgoingNewestGroup),
      outgoing,
      previousName,
      askedAgain: false
    }
    this.current = pending
    const subscriptions = this.host.subscriptions
    const next = await subscriptions.open('video', name, track, (groupId, object) =>
      this.handleIncoming(pending, name, groupId, object)
    )
    if (this.current !== pending) {
      await subscriptions.close(next)
      return
    }
    pending.next = next
    // One its publisher ended delivers nothing to take over with.
    void next.handle.done.then((done) => {
      if (done && this.current === pending && pending.splice.start === undefined) {
        this.host.log('warn', `${name} ended by the publisher (status ${done.code}) before it took over`)
        this.host.incomingEnded()
      }
    })
    pending.requestedAfter = next.handle.largest?.groupId
    void subscriptions.requestNewGroup(next, pending.requestedAfter)
  }

  groupReset(subscription: TrackSubscription, groupId: bigint): void {
    const pending = this.current
    if (
      !pending ||
      pending.next !== subscription ||
      pending.splice.start !== undefined ||
      pending.askedAgain ||
      (pending.requestedAfter !== undefined && groupId <= pending.requestedAfter)
    ) {
      return
    }
    pending.askedAgain = true
    this.host.log('info', `group ${groupId} of ${subscription.name} reset before the switch, asking for a new group`)
    void this.host.subscriptions.requestNewGroup(subscription, groupId)
  }

  acceptOutgoing(trackName: string, groupId: bigint): boolean {
    const pending = this.current
    if (pending?.outgoing.name !== trackName) {
      return true
    }
    const verdict = pending.splice.acceptOutgoing(groupId)
    if (verdict === 'overrun') {
      this.retireOutgoing(pending)
    }
    return verdict === 'play'
  }

  abandon(): string | undefined {
    const pending = this.current
    if (!pending) {
      return undefined
    }
    if (pending.splice.start !== undefined) {
      this.retireOutgoing(pending)
      return undefined
    }
    this.current = undefined
    if (pending.next) {
      void this.host.subscriptions.close(pending.next)
    }
    return pending.previousName
  }

  private handleIncoming(pending: VideoSwitch, trackName: string, groupId: bigint, object: ReceivedObject): void {
    const next = pending.next
    if (!next) {
      return
    }
    if (this.current !== pending) {
      if (
        this.host.subscriptions.get('video') === next &&
        pending.splice.acceptIncoming(groupId, object.objectId).play
      ) {
        this.host.play(trackName, groupId, object)
      }
      return
    }
    const verdict = pending.splice.acceptIncoming(groupId, object.objectId)
    if (verdict.start) {
      this.startIncoming(pending, next, verdict.start)
      if (!verdict.play) {
        void this.host.subscriptions.requestNewGroup(next, groupId)
      }
    }
    if (verdict.play) {
      this.host.play(trackName, groupId, object)
    }
  }

  private startIncoming(pending: VideoSwitch, next: TrackSubscription, start: SpliceStart): void {
    this.host.subscriptions.handOver('video', next)
    this.host.handedOver(next, start)
    if (!start.aligned) {
      this.retireOutgoing(pending)
      return
    }
    void pending.outgoing.handle.done.then(() => {
      if (this.current === pending) {
        this.current = undefined
      }
    })
    this.host.subscriptions.endBeforeGroup(pending.outgoing, start.groupId).catch((error) => {
      this.host.log('warn', `end ${pending.outgoing.name} before group ${start.groupId}: ${getErrorMessage(error)}`)
      this.retireOutgoing(pending)
    })
  }

  private retireOutgoing(pending: VideoSwitch): void {
    if (this.current !== pending) {
      return
    }
    this.current = undefined
    void this.host.subscriptions.retire(pending.outgoing)
  }
}

import type { MoqSession, PublishDone } from '../../core/session'
import { forwardSdkLog, sdkLog } from '../../core/log'
import { CATALOG_TRACK_NAME } from '../catalog'
import { getErrorMessage } from '../internal/status'
import { callPage } from '../internal/callPage'
import { PUBLISHER_RENDEZVOUS_MS, type PublisherAbsence, publisherAbsence } from '../internal/publisherRendezvous'
import { type DeliveryObserver, UNOBSERVED_DELIVERIES } from './deliveryObserver'
import { TextTracks } from './textTrack'
import { CATALOG_PRIORITY } from './trackPriority'
import type { LogLevel, TrackContext } from './trackContext'

/// Pause before the catalog SUBSCRIBE is sent again after an immediate
/// TRACK_DOES_NOT_EXIST.
const PUBLISHER_RETRY_MS = 2_000
const LOG_TARGET = 'moq-wasm::media::broadcast_catalog'

export type BroadcastCatalogOptions = {
  deliveryObserver?: DeliveryObserver
  /// Receives the catalog's logs instead of the console. What it throws is
  /// reported with `reportError`.
  onLog?: (level: LogLevel, message: string) => void
}

/// What a listener throws is reported with `reportError`, as an exception of an
/// event listener is, and the other listeners, the broadcast's players among
/// them, are still told.
export type BroadcastCatalogListener = {
  /// The text of the newest catalog; a listener added after one arrived gets it at once.
  onCatalog(text: string): void
  /// Nobody publishes the namespace: the relay answered the catalog SUBSCRIBE
  /// with TRACK_DOES_NOT_EXIST, or the publisher ended the catalog with
  /// PUBLISH_DONE (`done`). The catalog SUBSCRIBE is sent again, asking the
  /// relay to wait for the publisher, until the publisher returns. A listener
  /// added meanwhile is told at once.
  onPublisherAbsent(done: PublishDone | undefined): void
}

type Latest = { kind: 'catalog'; text: string } | { kind: 'absent'; done: PublishDone | undefined }

/// The catalog of one broadcast, subscribed once for every reader on the
/// session: draft-ietf-moq-transport-14 §9.7 forbids a second subscription to
/// the same track on one session, so `LivePlayer`s that play sources of one
/// broadcast, and the page itself, share one.
///
/// A SUBSCRIBE delivers objects published after the largest one and the bridge
/// publishes the catalog once per upstream subscription, so a viewer joining a
/// subscription the relay already holds would never see it; the group the
/// largest object is in is read through a joining FETCH as well. The relay
/// keeps the catalog of a publisher that has since been replaced, so the
/// catalog of the newest group wins.
export class BroadcastCatalog {
  private readonly context: TrackContext
  private readonly textTracks: TextTracks
  private readonly listeners = new Set<BroadcastCatalogListener>()
  private latest: Latest | undefined
  private newestGroupId: bigint | undefined
  private starting: Promise<void> | undefined
  /// Incremented by every start and close; a `waitForPublisher` loop from an
  /// earlier start sees the change and returns.
  private generation = 0

  constructor(
    readonly session: MoqSession,
    readonly namespace: string[],
    options: BroadcastCatalogOptions = {}
  ) {
    const onLog = options.onLog
    this.context = {
      session,
      namespace,
      observer: options.deliveryObserver ?? UNOBSERVED_DELIVERIES,
      log: (level, message) => {
        if (onLog) {
          forwardSdkLog(session, level, LOG_TARGET, message)
          callPage(() => onLog(level, message))
        } else {
          sdkLog(session, level, LOG_TARGET, message)
        }
      }
    }
    this.textTracks = new TextTracks(this.context)
  }

  /// Resolves once the catalog is subscribed or, when nobody publishes the
  /// namespace yet, once it has started waiting for the publisher; rejects
  /// when the relay refuses the SUBSCRIBE otherwise. A later call returns the
  /// first call's promise until `close`.
  start(): Promise<void> {
    this.starting ??= this.run().catch((error: unknown) => {
      this.starting = undefined
      throw error
    })
    return this.starting
  }

  /// Returns the function that removes the listener.
  listen(listener: BroadcastCatalogListener): () => void {
    this.listeners.add(listener)
    if (this.latest) {
      tell(listener, this.latest)
    }
    return () => this.listeners.delete(listener)
  }

  /// Unsubscribes the catalog; `start` subscribes it again.
  async close(): Promise<void> {
    this.starting = undefined
    this.generation += 1
    this.newestGroupId = undefined
    this.latest = undefined
    await this.textTracks.unsubscribeAll()
  }

  /// The first SUBSCRIBE asks for an immediate answer, so `start` reports a
  /// missing publisher at once.
  private async run(): Promise<void> {
    this.generation += 1
    const generation = this.generation
    if ((await this.subscribe(generation)) !== 'subscribed') {
      void this.waitForPublisher(generation)
    }
  }

  private async subscribe(generation: number, rendezvousTimeoutMs?: number): Promise<'subscribed' | PublisherAbsence> {
    const onText = (text: string, groupId: bigint) => {
      if (this.newestGroupId !== undefined && groupId < this.newestGroupId) {
        return
      }
      this.newestGroupId = groupId
      this.update({ kind: 'catalog', text })
    }
    let unsubscribe: () => Promise<void>
    try {
      unsubscribe = await this.textTracks.subscribe(CATALOG_TRACK_NAME, onText, {
        currentGroup: true,
        priority: CATALOG_PRIORITY,
        rendezvousTimeoutMs,
        onEnded: (done) => this.publisherLeft(generation, done)
      })
    } catch (error) {
      const absence = publisherAbsence(error)
      if (!absence) {
        throw error
      }
      // A publisher that ended the catalog stays reported with its PUBLISH_DONE.
      if (generation === this.generation && this.latest?.kind !== 'absent') {
        this.update({ kind: 'absent', done: undefined })
      }
      return absence
    }
    // A close while the SUBSCRIBE was in flight found nothing to unsubscribe;
    // a later start may have subscribed again since.
    if (generation !== this.generation) {
      await unsubscribe()
    }
    return 'subscribed'
  }

  private publisherLeft(generation: number, done: PublishDone): void {
    if (generation !== this.generation) {
      return
    }
    this.newestGroupId = undefined
    this.update({ kind: 'absent', done })
    void this.waitForPublisher(generation)
  }

  /// Asks the relay to wait for the publisher, and waits itself between
  /// SUBSCRIBEs only when the relay answered at once.
  private async waitForPublisher(generation: number): Promise<void> {
    let absence: PublisherAbsence = 'timedOut'
    for (;;) {
      if (absence === 'absent') {
        await new Promise((resolve) => setTimeout(resolve, PUBLISHER_RETRY_MS))
      }
      if (generation !== this.generation) {
        return
      }
      try {
        const subscribed = await this.subscribe(generation, PUBLISHER_RENDEZVOUS_MS)
        if (subscribed === 'subscribed') {
          return
        }
        absence = subscribed
      } catch (error) {
        this.context.log('error', `waiting for the publisher: ${getErrorMessage(error)}`)
        return
      }
    }
  }

  private update(latest: Latest): void {
    this.latest = latest
    for (const listener of this.listeners) {
      tell(listener, latest)
    }
  }
}

function tell(listener: BroadcastCatalogListener, latest: Latest): void {
  callPage(() =>
    latest.kind === 'catalog' ? listener.onCatalog(latest.text) : listener.onPublisherAbsent(latest.done)
  )
}

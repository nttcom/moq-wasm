import type { MoqSession, PublishDone } from '../../core/session'
import { forwardSdkLog, sdkLog } from '../../core/log'
import { CATALOG_TRACK_NAME } from '../catalog'
import { getErrorMessage } from '../internal/status'
import { callPage } from '../internal/callPage'
import { PUBLISHER_RENDEZVOUS_MS, type PublisherAbsence, publisherAbsence } from '../internal/publisherRendezvous'
import { type DeliveryObserver, UNOBSERVED_DELIVERIES } from './deliveryObserver'
import { TextTracks } from './textTrack'
import { CATALOG_PRIORITY } from './trackPriority'
import type { PlayerLogLevel, TrackContext } from './trackContext'
import { type KeyRing, validateKeyRing } from '../keyRing'

const PUBLISHER_RETRY_MS = 2_000
const LOG_TARGET = 'moq-wasm::media::broadcast_catalog'

/// Why the catalog could not be decrypted.
export type CatalogDecryptionError = 'missing-key' | 'wrong-key' | 'not-encrypted'

export type BroadcastCatalogOptions = {
  deliveryObserver?: DeliveryObserver
  /// Decrypts the catalog track with these keys; requires MoQT draft-18.
  keys?: KeyRing
  /// Receives the catalog's logs instead of the console. What it throws is
  /// reported with `reportError`.
  onLog?: (level: PlayerLogLevel, message: string) => void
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
  /// `close()` unsubscribed the catalog. A later `start` still notifies the
  /// listener.
  onClosed?(): void
  /// A catalog object could not be decrypted for `reason`; told once per
  /// reason until a catalog object decrypts or arrives in plaintext.
  onDecryptionError?(reason: CatalogDecryptionError): void
}

type Latest = { kind: 'catalog'; text: string } | { kind: 'absent'; done: PublishDone | undefined }

/// The catalog of one broadcast, subscribed once for every reader on the
/// session: draft-ietf-moq-transport-14 §9.7 forbids a second subscription to
/// the same track on one session, so `LivePlayer`s that play sources of one
/// broadcast, and the page itself, share one.
export class BroadcastCatalog {
  private readonly context: TrackContext
  private readonly textTracks: TextTracks
  private readonly listeners = new Set<BroadcastCatalogListener>()
  private latest: Latest | undefined
  private newestGroupId: bigint | undefined
  private starting: Promise<void> | undefined
  private generation = 0
  private readonly decryptionErrors = new Set<CatalogDecryptionError>()

  constructor(
    readonly session: MoqSession,
    readonly namespace: string[],
    options: BroadcastCatalogOptions = {}
  ) {
    validateKeyRing(session, options.keys)
    const onLog = options.onLog
    this.context = {
      session,
      namespace,
      keys: options.keys,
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
    for (const reason of this.decryptionErrors) {
      callPage(() => listener.onDecryptionError?.(reason))
    }
    return () => this.listeners.delete(listener)
  }

  /// Unsubscribes the catalog and tells listeners `onClosed`; `start`
  /// subscribes it again.
  async close(): Promise<void> {
    this.starting = undefined
    this.generation += 1
    this.newestGroupId = undefined
    this.latest = undefined
    this.decryptionErrors.clear()
    const unsubscribing = this.textTracks.unsubscribeAll()
    for (const listener of [...this.listeners]) {
      callPage(() => listener.onClosed?.())
    }
    await unsubscribing
  }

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
        onEnded: (done) => this.publisherLeft(generation, done),
        onDecryptionOutcome: (reason) => this.onDecryptionOutcome(reason)
      })
    } catch (error) {
      const absence = publisherAbsence(error)
      if (!absence) {
        throw error
      }
      if (generation === this.generation && this.latest?.kind !== 'absent') {
        this.update({ kind: 'absent', done: undefined })
      }
      return absence
    }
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

  private onDecryptionOutcome(reason: CatalogDecryptionError | undefined): void {
    if (reason === undefined) {
      this.decryptionErrors.clear()
      return
    }
    if (this.decryptionErrors.has(reason)) {
      return
    }
    this.decryptionErrors.add(reason)
    for (const listener of this.listeners) {
      callPage(() => listener.onDecryptionError?.(reason))
    }
  }

  /** @internal */
  unresolvedDecryptionErrors(): readonly CatalogDecryptionError[] {
    return [...this.decryptionErrors]
  }
}

function tell(listener: BroadcastCatalogListener, latest: Latest): void {
  callPage(() =>
    latest.kind === 'catalog' ? listener.onCatalog(latest.text) : listener.onPublisherAbsent(latest.done)
  )
}

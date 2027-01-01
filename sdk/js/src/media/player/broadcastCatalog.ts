import { type MoqSession, type PublishDone, SessionClosedError } from '../../core/session'
import { forwardSdkLog, sdkLog } from '../../core/log'
import { CATALOG_TRACK_NAME } from '../catalog'
import { getErrorMessage } from '../internal/status'
import { callEach, callPage } from '../internal/callPage'
import { PUBLISHER_RENDEZVOUS_MS, type PublisherAbsence, publisherAbsence } from '../internal/publisherRendezvous'
import { type DeliveryObserver, UNOBSERVED_DELIVERIES } from './deliveryObserver'
import { TextTracks } from './textTrack'
import { CATALOG_PRIORITY } from './trackPriority'
import type { PlayerLogLevel, TrackContext } from './trackContext'
import { type KeyRing, validateKeyRing } from '../keyRing'

export const PUBLISHER_RETRY_MS = 2_000
const LOG_TARGET = 'moq-wasm::media::broadcast_catalog'

export type CatalogDecryptionError = 'missing-key' | 'wrong-key' | 'not-encrypted' | 'malformed'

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
  /// reason until a catalog object decrypts, arrives in plaintext, or the
  /// publisher leaves.
  onDecryptionError?(reason: CatalogDecryptionError): void
}

type Latest = { kind: 'catalog'; text: string } | { kind: 'absent'; done: PublishDone | undefined }

/// The catalog SUBSCRIBE the relay has not answered. `close` cannot cancel it,
/// and draft-ietf-moq-transport-14 §9.7 forbids a second one for the track, so
/// the next SUBSCRIBE waits until this one is answered and, if stale, unsubscribed.
type Unanswered = { settled: Promise<void>; waitsForPublisher: boolean }

/// By session and namespace, not by `BroadcastCatalog`: a `LivePlayer` started
/// again creates another one while the SUBSCRIBE of the closed one is unanswered.
const unansweredSubscribes = new WeakMap<MoqSession, Map<string, Unanswered>>()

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
  /// first call's promise until `close`, or subscribes again after a refusal.
  start(): Promise<void> {
    this.starting ??= this.run()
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
    callEach([...this.listeners], (listener) => listener.onClosed?.())
    await unsubscribing
  }

  private async run(): Promise<void> {
    this.generation += 1
    const generation = this.generation
    if ((await this.subscribe(generation)) !== 'subscribed') {
      void this.waitForPublisher(generation)
    }
  }

  /// Resolves `'subscribed'` also when a later `close` made this SUBSCRIBE
  /// needless, as nothing is left to wait for.
  private async subscribe(generation: number, rendezvousTimeoutMs?: number): Promise<'subscribed' | PublisherAbsence> {
    let sessionSubscribes = unansweredSubscribes.get(this.session)
    if (!sessionSubscribes) {
      sessionSubscribes = new Map()
      unansweredSubscribes.set(this.session, sessionSubscribes)
    }
    const track = JSON.stringify(this.namespace)
    const unanswered = sessionSubscribes.get(track)
    if (unanswered) {
      // The relay still holds it for the publisher, so this `start` does not wait for the answer.
      if (unanswered.waitsForPublisher && rendezvousTimeoutMs === undefined) {
        this.update({ kind: 'absent', done: undefined })
        return 'timedOut'
      }
      await unanswered.settled
      return generation === this.generation ? this.subscribe(generation, rendezvousTimeoutMs) : 'subscribed'
    }
    const { promise, resolve } = Promise.withResolvers<void>()
    sessionSubscribes.set(track, { settled: promise, waitsForPublisher: rendezvousTimeoutMs !== undefined })
    try {
      return await this.sendSubscribe(generation, rendezvousTimeoutMs)
    } finally {
      sessionSubscribes.delete(track)
      resolve()
    }
  }

  private async sendSubscribe(
    generation: number,
    rendezvousTimeoutMs: number | undefined
  ): Promise<'subscribed' | PublisherAbsence> {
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
        if (generation === this.generation) {
          this.starting = undefined
          this.latest = undefined
        }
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
    this.decryptionErrors.clear()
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
    callEach(this.listeners, (listener) => listener.onDecryptionError?.(reason))
  }

  /** @internal */
  unresolvedDecryptionErrors(): readonly CatalogDecryptionError[] {
    return [...this.decryptionErrors]
  }
}

/// The newest catalog text a `BroadcastCatalog` reports, starting its
/// subscription if needed. The caller closes the catalog: closing the catalog
/// or the session rejects the wait (with `SessionClosedError` for the
/// session), and a catalog whose publisher is absent rejects without waiting
/// for the publisher. A refused SUBSCRIBE rejects with `RequestError`. The
/// decryption errors `'missing-key'`, `'not-encrypted'` and `'malformed'`
/// reject; on `'wrong-key'` it keeps waiting, because a key added to the
/// `KeyRing` can decrypt the next catalog object.
export async function catalogText(catalog: BroadcastCatalog): Promise<string> {
  const { promise, resolve, reject } = Promise.withResolvers<string>()
  const where = catalog.namespace.join('/')
  const unlisten = catalog.listen({
    onCatalog: resolve,
    onPublisherAbsent: () => reject(new Error(`${where} has no catalog`)),
    onClosed: () => reject(new Error(`${where} catalog closed`)),
    onDecryptionError: (reason) => {
      // `listen` replays unresolved reasons, so an older one can come with 'wrong-key'.
      if (!catalog.unresolvedDecryptionErrors().includes('wrong-key')) {
        reject(new Error(`${where} catalog cannot be decrypted: ${reason}`))
      }
    }
  })
  void catalog.session.closed.then((info) => reject(new SessionClosedError(info)))
  try {
    const [, text] = await Promise.all([catalog.start(), promise])
    return text
  } finally {
    unlisten()
  }
}

function tell(listener: BroadcastCatalogListener, latest: Latest): void {
  callPage(() =>
    latest.kind === 'catalog' ? listener.onCatalog(latest.text) : listener.onPublisherAbsent(latest.done)
  )
}

import type * as Moqt from '../../pkg/moqt'
import { loadMoqt } from './init'
import { RequestError } from './requestError'
import { bindLogToken, sdkLog } from './log'
import type { KeyRing } from '../media/keyRing'
import type { CatalogDecryptionError } from '../media/player/broadcastCatalog'

const TARGET = 'moq-wasm::core::session'

const callerClosedSessions = new WeakSet<MoqSession>()

export type LocValue = { varint: number } | { bytes: Uint8Array }

export type LocExtension = { id: number; value: LocValue }

/// An object's LOC properties (draft-ietf-moq-loc-04 §2.3); empty when it has none.
export type LocHeader = LocExtension[]

/// An object as the player reads it, copied out of the wasm memory.
export type ReceivedObject = {
  readonly groupId: bigint
  readonly subgroupId: bigint
  readonly objectId: bigint
  /// The draft-14 Object Status (§10.2.1.1); `undefined` for an object with a payload.
  readonly objectStatus: number | undefined
  readonly objectPayload: Uint8Array
  readonly objectPayloadLength: number
  readonly locHeader: LocHeader
}

export type MoqLocation = { readonly groupId: bigint; readonly objectId: bigint }

/** A PUBLISH_DONE code's name, the same on every draft. */
export type PublishDoneCode =
  | 'INTERNAL_ERROR'
  | 'UNAUTHORIZED'
  | 'TRACK_ENDED'
  | 'SUBSCRIPTION_ENDED'
  | 'GOING_AWAY'
  | 'EXPIRED'
  | 'TOO_FAR_BEHIND'
  | 'MALFORMED_TRACK'
  | 'UPDATE_FAILED'
  | 'EXCESSIVE_LOAD'

export type PublishDone = { readonly code: PublishDoneCode; readonly reason: string }

/** A stream reset code's name, the same on every draft. */
export type StreamResetCode =
  | 'INTERNAL_ERROR'
  | 'CANCELLED'
  | 'DELIVERY_TIMEOUT'
  | 'SESSION_CLOSED'
  | 'MALFORMED_TRACK'
  | 'GOING_AWAY'
  | 'TOO_FAR_BEHIND'
  | 'UNKNOWN_OBJECT_STATUS'
  | 'EXPIRED_AUTH_TOKEN'
  | 'EXCESSIVE_LOAD'

/// A `reset` event means the publisher reset a subgroup stream of the group;
/// its remaining objects are lost. A stream reset for objects that did not pass
/// `rangeFilters` is not reported.
export type SubscriptionEvent =
  | { readonly kind: 'object'; readonly object: ReceivedObject }
  | { readonly kind: 'reset'; readonly groupId: bigint; readonly code: StreamResetCode }

/// Thrown by a `MoqGroup` or `MoqFetch` whose stream the publisher reset.
export class StreamResetError extends Error {
  constructor(
    readonly code: StreamResetCode,
    message: string
  ) {
    super(message)
  }
}

export type CloseInfo = { readonly code: number | undefined; readonly reason: string }

/// Thrown by iteration of a subscription or namespace watch when the session
/// ended for any reason other than the caller closing it.
export class SessionClosedError extends Error {
  constructor(readonly closeInfo: CloseInfo) {
    super(
      closeInfo.code === undefined
        ? `session closed: ${closeInfo.reason}`
        : `session closed (${closeInfo.code}): ${closeInfo.reason}`
    )
  }
}

async function throwIfSessionLost(session: MoqSession, closedByCaller: () => boolean): Promise<void> {
  if (closedByCaller() || callerClosedSessions.has(session)) {
    return
  }
  const closeInfo = await session.closed
  if (closedByCaller() || callerClosedSessions.has(session)) {
    return
  }
  throw new SessionClosedError(closeInfo)
}

export type MoqVersion = 'draft-14' | 'draft-18' | 'draft-23'

export type TransportStats = {
  readonly sentBytes: number
  readonly receivedBytes: number
  readonly rttMs?: number
}

export type MoqConnectOptions = {
  /// Called before each CLIENT_SETUP (a reconnect or a GOAWAY move included), and during a
  /// session before the token expires, so the session can hand the relay a later token without
  /// reconnecting.
  token?: string | (() => Promise<string>)
  /// The drafts offered to the relay, most preferred first; draft-18, then draft-14, when omitted.
  /// draft-23 is offered only when listed.
  versions?: MoqVersion[]
}

export type PublishTrackOptions = {
  /// Object retention for `FETCH` in ms (default 60000 = 60 s; `0` keeps only the newest object).
  /// Rejects if the track was registered with another retention.
  retentionMs?: number
  /// Also send `PUBLISH` so the relay takes the track before anyone subscribes (announce the namespace first).
  publish?: boolean
  /// Send each object as an unreliable datagram (draft-14 §10.3; objects exceeding the path MTU, ~1 KB safe limit, are dropped; read via async iterator, not `groups()`).
  /// Rejects if re-registered with a different mode after objects exist.
  datagram?: boolean
  /// Publisher Priority (draft-14 §7.1, 0–255, default 128; lower is sent first among this session's tracks).
  priority?: number
}

/// A Range Filter (draft-23 §3.3.2): an object passes it when one of `ranges` holds the value
/// named by `on`, both ends included; an omitted end means no upper bound. Filters with one
/// `setId` (default 0) must all pass (AND); an object is sent when one set passes (OR).
/// `priority` is the Publisher Priority (0–255). An object without the property does not pass an
/// `objectProperty` filter, whose property type is even.
///
/// - Keyframes only, for a thumbnail: `[{ on: 'objectId', ranges: [[0, 0]] }]`.
/// - Only audio at least `-L` dBov loud: one filter on the LOC AUDIO_LEVEL property, whose low 7
///   bits are the level (0 loudest) and 0x80 the voice bit:
///   `[{ on: { objectProperty: 0x0c }, ranges: [[0, L], [0x80, 0x80 + L]] }]`.
///   A relay cannot see AUDIO_LEVEL on an end-to-end encrypted track.
export type MoqRangeFilter = {
  readonly on: 'subgroupId' | 'objectId' | 'priority' | { readonly objectProperty: number }
  readonly ranges: ReadonlyArray<readonly [start: number, end?: number]>
  readonly setId?: number
}

export type MoqSubscribeOptions = {
  filter?: 'largestObject' | 'nextGroupStart'
  forward?: boolean
  /// Subscriber Priority (draft-14 §7.2, default 128; lower goes first).
  priority?: number
  /// `DELIVERY TIMEOUT` in ms (draft-14 §9.2.1.2): measured from relay receipt; on expiry the relay resets that subgroup stream and skips its remaining objects (omitted disables timeout-based resets).
  deliveryTimeoutMs?: number
  /// `RENDEZVOUS_TIMEOUT` in ms (draft-18 §10.2.6): the relay holds the `SUBSCRIBE` this long for a publisher to appear (capped by the relay) and rejects it with `RequestErrorCode.Timeout` if none does. Omitted, or on draft-14, a track without a publisher is rejected at once with `TrackDoesNotExist`.
  rendezvousTimeoutMs?: number
  /// Group Order (draft-14 §7, default `'ascending'`; immutable after `SUBSCRIBE`). `'ascending'` sends older groups first (delay grows on congestion); `'descending'` sends newest first (older groups arrive late or drop with `deliveryTimeoutMs`).
  groupOrder?: 'ascending' | 'descending'
  /// Decrypts the track with these keys; requires MoQT draft-18. Undecryptable
  /// objects are dropped without ending the subscription.
  keys?: KeyRing
  /// The relay sends only the objects that pass these filters. Requires draft-23 (offer it with
  /// `versions`) and a relay that allows filters: otherwise the request throws a `RequestError`
  /// with `RequestErrorCode.NotSupported`. `MoqSubscription.updateRangeFilters` changes them.
  rangeFilters?: MoqRangeFilter[]
}

/// `subscribeGroupStart` chooses the filter itself and always asks for Forward 1.
export type MoqSubscribeGroupStartOptions = Omit<MoqSubscribeOptions, 'filter' | 'forward'>

export type MoqFetchOptions = {
  /// Decrypts the fetched track with these keys; requires MoQT draft-18.
  /// Undecryptable objects are dropped.
  keys?: KeyRing
  /// As `MoqSubscribeOptions.rangeFilters`.
  rangeFilters?: MoqRangeFilter[]
}

/// wasm takes these numbers as `Option<u32>` or `Option<u8>`, which wrap a
/// fraction, a negative number or a value past the maximum instead of
/// refusing it. `undefined` sends none.
export function checkInteger(name: string, value: number | undefined, min: number, max: number): void {
  if (value !== undefined && (!Number.isInteger(value) || value < min || value > max)) {
    throw new RangeError(`${name} ${value} is not an integer from ${min} to ${max}`)
  }
}

export function checkDeliveryTimeout(timeout: number | undefined): void {
  checkInteger('delivery timeout', timeout, 1, 0xffff_ffff)
}

/// The filters as wasm reads them. Throws a `RangeError` for what it would misread or refuse.
function rangeFilterArgument(filters: MoqRangeFilter[] | undefined): MoqRangeFilter[] | undefined {
  return filters?.map(({ on, ranges, setId = 0 }) => {
    if (typeof on === 'object' && on !== null && 'objectProperty' in on) {
      checkInteger('object property', on.objectProperty, 0, Number.MAX_SAFE_INTEGER)
    } else if (on !== 'subgroupId' && on !== 'objectId' && on !== 'priority') {
      throw new RangeError(`unknown range filter target: ${String(on)}`)
    }
    checkInteger('set id', setId, 0, 0xff)
    for (const [start, end] of ranges) {
      checkInteger('range start', start, 0, Number.MAX_SAFE_INTEGER)
      checkInteger('range end', end, start, Number.MAX_SAFE_INTEGER)
    }
    return { on, ranges: ranges.map(([start, end]) => [start, end] as const), setId }
  })
}

/// The numbers a `SUBSCRIBE` carries stay within the wasm argument types.
function checkSubscribeNumbers(options: MoqSubscribeOptions): void {
  checkDeliveryTimeout(options.deliveryTimeoutMs)
  checkInteger('rendezvous timeout', options.rendezvousTimeoutMs, 0, 0xffff_ffff)
  checkInteger('subscriber priority', options.priority, 0, 0xff)
}

/// `withdrawn` follows PUBLISH_NAMESPACE_DONE.
export type NamespaceEvent = { readonly kind: 'announced' | 'withdrawn'; readonly namespace: string[] }

type WasmSession = Pick<
  Moqt.Session,
  | 'closed'
  | 'token'
  | 'version'
  | 'transportStats'
  | 'subscribe'
  | 'subscribeCurrentGroup'
  | 'subscribeGroupStart'
  | 'fetch'
  | 'trackStatus'
  | 'watchNamespaces'
  | 'announce'
  | 'publishTrack'
  | 'broadcast'
  | 'mp4Broadcast'
  | 'close'
>
type WasmSubscription = Pick<
  Moqt.Subscription,
  | 'largest'
  | 'done'
  | 'next'
  | 'nextEvent'
  | 'nextGroup'
  | 'setDecryptionOutcomeListener'
  | 'setForward'
  | 'setPriority'
  | 'requestNewGroup'
  | 'endBeforeGroup'
  | 'updateRangeFilters'
  | 'close'
  | 'free'
>
type WasmGroup = Pick<Moqt.Group, 'groupId' | 'subgroupId' | 'next' | 'free'>
type WasmObject = Pick<
  Moqt.MoqObject,
  'groupId' | 'subgroupId' | 'objectId' | 'status' | 'payload' | 'locHeader' | 'free'
>
type WasmStream = Pick<Moqt.FetchStream, 'next' | 'free'>
type WasmNamespaceWatch = Pick<Moqt.NamespaceWatch, 'next' | 'close' | 'free'>

/// A request the relay rejects throws a `RequestError` with the draft-14 code.
export class MoqSession {
  readonly closed: Promise<CloseInfo>
  private open = true

  constructor(private readonly inner: WasmSession) {
    bindLogToken(this, () => inner.token)
    this.closed = inner.closed.then((close: Moqt.CloseInfo) => {
      this.open = false
      const info = { code: close.code, reason: close.reason }
      close.free()
      return info
    })
  }

  static async connect(url: string, options: MoqConnectOptions = {}): Promise<MoqSession> {
    const calledAtMs = performance.now()
    const moqt = await loadMoqt()
    const startedAtMs = performance.now()
    const session = await moqt.Session.connect(
      url,
      options.token,
      Math.round(startedAtMs - calledAtMs),
      options.versions
    )
    const elapsedMs = Math.round(performance.now() - startedAtMs)
    const moqSession = new MoqSession(session)
    sdkLog(moqSession, 'info', TARGET, 'session established', { transport: session.transport, duration_ms: elapsedMs })
    return moqSession
  }

  get isOpen(): boolean {
    return this.open
  }

  /** @internal */
  get version(): MoqVersion {
    return this.inner.version as MoqVersion
  }

  /// Bytes sent and received since the session opened, over every connection
  /// a GOAWAY move or reconnect opened. `rttMs` is the current connection's
  /// smoothed RTT, left out while unknown: the first call over WebTransport starts
  /// the measurement, and browsers without `WebTransport.getStats()` have none.
  transportStats(): TransportStats {
    const stats = this.inner.transportStats()
    const copy: TransportStats =
      stats.rttMs === undefined
        ? { sentBytes: stats.sentBytes, receivedBytes: stats.receivedBytes }
        : { sentBytes: stats.sentBytes, receivedBytes: stats.receivedBytes, rttMs: stats.rttMs }
    stats.free()
    return copy
  }

  async subscribe(namespace: string[], track: string, options: MoqSubscribeOptions = {}): Promise<MoqSubscription> {
    checkSubscribeNumbers(options)
    const rangeFilters = rangeFilterArgument(options.rangeFilters)
    const subscription = await request('SUBSCRIBE', () =>
      this.inner.subscribe(
        namespace,
        track,
        options.filter,
        options.forward,
        options.priority,
        options.deliveryTimeoutMs,
        options.rendezvousTimeoutMs,
        options.groupOrder,
        options.keys?.handle.share(),
        rangeFilters
      )
    )
    return new MoqSubscription(subscription, this)
  }

  /// SUBSCRIBE with a joining FETCH (draft-14 §9.16.2): the objects of the group
  /// the largest object is in come first.
  async subscribeCurrentGroup(
    namespace: string[],
    track: string,
    options: MoqSubscribeGroupStartOptions = {}
  ): Promise<MoqSubscription> {
    checkSubscribeNumbers(options)
    const rangeFilters = rangeFilterArgument(options.rangeFilters)
    const subscription = await request('SUBSCRIBE', () =>
      this.inner.subscribeCurrentGroup(
        namespace,
        track,
        options.priority,
        options.deliveryTimeoutMs,
        options.rendezvousTimeoutMs,
        options.groupOrder,
        options.keys?.handle.share(),
        rangeFilters
      )
    )
    return new MoqSubscription(subscription, this)
  }

  /// Subscribe from the start of a group (draft-18 §5.1.3.1): joins the current group via joining `FETCH`,
  /// or sends `NEW_GROUP_REQUEST` (§10.2.13) when a dynamic-group track's largest object ID is >= `newGroupAfter`.
  async subscribeGroupStart(
    namespace: string[],
    track: string,
    newGroupAfter: number,
    options: MoqSubscribeGroupStartOptions = {}
  ): Promise<MoqSubscription> {
    checkSubscribeNumbers(options)
    checkInteger('new group after', newGroupAfter, 0, 0xffff_ffff)
    const rangeFilters = rangeFilterArgument(options.rangeFilters)
    const subscription = await request('SUBSCRIBE', () =>
      this.inner.subscribeGroupStart(
        namespace,
        track,
        newGroupAfter,
        options.priority,
        options.deliveryTimeoutMs,
        options.rendezvousTimeoutMs,
        options.groupOrder,
        options.keys?.handle.share(),
        rangeFilters
      )
    )
    return new MoqSubscription(subscription, this)
  }

  /// `end` is the End Location of draft-14 §9.16.1: the last object plus 1,
  /// with Object 0 meaning the whole group.
  async fetch(
    namespace: string[],
    track: string,
    start: MoqLocation,
    end: MoqLocation,
    options: MoqFetchOptions = {}
  ): Promise<MoqFetch> {
    const rangeFilters = rangeFilterArgument(options.rangeFilters)
    const stream = await request('FETCH', () =>
      this.inner.fetch(
        namespace,
        track,
        start.groupId,
        start.objectId,
        end.groupId,
        end.objectId,
        options.keys?.handle.share(),
        rangeFilters
      )
    )
    return new MoqFetch(stream)
  }

  /// The track's largest location, `undefined` while it has none.
  async trackStatus(namespace: string[], track: string): Promise<MoqLocation | undefined> {
    const largest = await request('TRACK_STATUS', () => this.inner.trackStatus(namespace, track))
    return largest && location(largest)
  }

  /// SUBSCRIBE_NAMESPACE on `prefix`; resolves once the relay accepts it.
  async watchNamespaces(prefix: string[]): Promise<MoqNamespaceWatch> {
    const watch = await request('SUBSCRIBE_NAMESPACE', () => this.inner.watchNamespaces(prefix))
    return new MoqNamespaceWatch(watch, this)
  }

  /// PUBLISH_NAMESPACE; the returned announcement's `close` withdraws it.
  async announce(namespace: string[]): Promise<Moqt.Announcement> {
    return request('PUBLISH_NAMESPACE', () => this.inner.announce(namespace))
  }

  /// Numbers, caches and sends what the writer writes, and answers the track's
  /// SUBSCRIBE and FETCH. The track is sent in plaintext, never encrypted; to
  /// publish an encrypted track in a broadcast, use `LocalBroadcast.publishTrack`
  /// from `moq-wasm/media`.
  async publishTrack(namespace: string[], track: string, options: PublishTrackOptions = {}): Promise<Moqt.TrackWriter> {
    checkInteger('publisher priority', options.priority, 0, 0xff)
    return this.inner.publishTrack(
      namespace,
      track,
      options.retentionMs,
      options.publish,
      options.datagram,
      options.priority
    )
  }

  /// The broadcast `createBroadcast` of `moq-wasm/media` feeds.
  /** @internal */
  broadcast(namespace: string[], keys?: KeyRing): Moqt.MediaBroadcast {
    return this.inner.broadcast(namespace, keys?.handle.share())
  }

  /// Throws when `index` has no H.264 video.
  /** @internal */
  mp4Broadcast(namespace: string[], index: Moqt.Mp4Index): Moqt.Mp4Broadcast {
    return this.inner.mp4Broadcast(namespace, index)
  }

  close(): void {
    this.open = false
    callerClosedSessions.add(this)
    this.inner.close()
  }
}

export class MoqSubscription implements AsyncIterable<ReceivedObject> {
  readonly largest: MoqLocation | undefined
  /// Resolves once the publisher ends the subscription (PUBLISH_DONE), or to
  /// `undefined` once the session ends without one.
  readonly done: Promise<PublishDone | undefined>
  /// A call in flight borrows the wasm object until it settles, so the object
  /// is freed only after the last call.
  private calls = 0
  private closed = false
  private freed = false

  constructor(
    private readonly inner: WasmSubscription,
    private readonly session?: MoqSession
  ) {
    const largest = inner.largest
    this.largest = largest && location(largest)
    this.done = inner.done.then((done: Moqt.PublishDoneInfo | undefined) => {
      if (!done) {
        return undefined
      }
      const info = { code: done.code as PublishDoneCode, reason: done.reason }
      done.free()
      return info
    })
  }

  /// @internal
  setDecryptionOutcomeListener(listener: (reason: CatalogDecryptionError | undefined) => void): void {
    this.inner.setDecryptionOutcomeListener(listener)
  }

  /// Every object, status objects excepted; ordered within a subgroup only.
  /// Throws a `SessionClosedError` when the session ends other than by the
  /// caller closing the subscription or the session.
  async *[Symbol.asyncIterator](): AsyncIterator<ReceivedObject> {
    yield* objects(
      () => this.call(() => this.inner.next()),
      () => this.finished()
    )
  }

  /// The iterator's objects, with each subgroup stream the publisher reset.
  /// Throws a `SessionClosedError` as `[Symbol.asyncIterator]` does.
  async *events(): AsyncIterable<SubscriptionEvent> {
    for (;;) {
      const event: Moqt.MoqObject | Moqt.StreamReset | undefined = await this.call(() => this.inner.nextEvent())
      if (!event) {
        await this.finished()
        return
      }
      if ('code' in event) {
        const reset = { kind: 'reset', groupId: event.groupId, code: event.code as StreamResetCode } as const
        event.free()
        yield reset
      } else {
        yield { kind: 'object', object: received(event) }
      }
    }
  }

  /// Each subgroup stream, status objects included. Throws a
  /// `SessionClosedError` as `[Symbol.asyncIterator]` does.
  async *groups(): AsyncIterable<MoqGroup> {
    for (;;) {
      const group = await this.call(() => this.inner.nextGroup())
      if (!group) {
        await this.finished()
        return
      }
      const received = new MoqGroup(group)
      sdkLog(this.session, 'debug', TARGET, 'subgroup header received', {
        group_id: received.groupId,
        subgroup_id: received.subgroupId
      })
      yield received
    }
  }

  async setForward(forward: boolean): Promise<void> {
    await this.call(() => this.inner.setForward(forward))
  }

  /// Changes the Subscriber Priority (draft-14 §7.1): the relay sends a lower
  /// value first, and orders what it has not sent yet by the new value.
  async setPriority(priority: number): Promise<void> {
    checkInteger('subscriber priority', priority, 0, 0xff)
    await this.call(() => this.inner.setPriority(priority))
  }

  /// Send `NEW_GROUP_REQUEST` (draft-18 §10.2.13) with `largestGroup + 1`, or `0` if omitted (`largestGroup` is the largest group ID seen).
  /// Returns `false` without sending for non-dynamic tracks; relays suppress requests for already-started groups or duplicate outstanding requests.
  async requestNewGroup(largestGroup?: bigint): Promise<boolean> {
    return (await this.call(() => this.inner.requestNewGroup(largestGroup))) ?? false
  }

  /// Delivers the groups before `groupId`, after which the publisher ends the
  /// subscription.
  async endBeforeGroup(groupId: bigint): Promise<void> {
    await this.call(() => this.inner.endBeforeGroup(groupId))
  }

  /// Replaces the range filters with `filters`, the whole list to be in force: a kind of filter
  /// missing from it is removed, and `[]` removes every filter. Objects not sent yet are judged
  /// by the new ones. Throws a `RequestError` with `RequestErrorCode.NotSupported`, also for
  /// `[]`, when the session allows no filters.
  async updateRangeFilters(filters: MoqRangeFilter[]): Promise<void> {
    const rangeFilters = rangeFilterArgument(filters)
    await this.call(() => request('SUBSCRIBE', () => this.inner.updateRangeFilters(rangeFilters)))
  }

  /// UNSUBSCRIBE. Reads end once the publisher stops the streams.
  async close(): Promise<void> {
    if (this.closed) {
      return
    }
    this.closed = true
    await this.call(() => this.inner.close())
  }

  private async call<T>(send: () => Promise<T>): Promise<T | undefined> {
    if (this.freed) {
      return undefined
    }
    this.calls += 1
    try {
      return await send()
    } finally {
      this.calls -= 1
      this.freeIfIdle()
    }
  }

  private freeIfIdle(): void {
    if (this.closed && this.calls === 0 && !this.freed) {
      this.freed = true
      this.inner.free()
    }
  }

  private async finished(): Promise<void> {
    const session = this.session
    if (this.closed || !session) {
      return
    }
    if (await this.done) {
      return
    }
    await throwIfSessionLost(session, () => this.closed)
  }
}

/// Every namespace published under the prefix, those published before the
/// watch included, until the session ends or `close` is called.
export class MoqNamespaceWatch implements AsyncIterable<NamespaceEvent> {
  private ended = false
  private closed = false
  private calls = 0
  private freed = false

  constructor(
    private readonly inner: WasmNamespaceWatch,
    private readonly session?: MoqSession
  ) {}

  /// Throws a `SessionClosedError` when the session ends other than by the
  /// caller closing the watch or the session.
  async *[Symbol.asyncIterator](): AsyncIterator<NamespaceEvent> {
    for (;;) {
      const change = this.ended ? undefined : await this.call(() => this.inner.next())
      if (!change) {
        this.ended = true
        this.end()
        await this.finished()
        return
      }
      const event: NamespaceEvent = { kind: change.active ? 'announced' : 'withdrawn', namespace: change.namespace }
      change.free()
      yield event
    }
  }

  /// UNSUBSCRIBE_NAMESPACE; the iteration ends.
  async close(): Promise<void> {
    this.closed = true
    if (this.ended) {
      return
    }
    this.ended = true
    await this.call(() => this.inner.close())
  }

  private async call<T>(send: () => Promise<T>): Promise<T> {
    this.calls += 1
    try {
      return await send()
    } finally {
      this.calls -= 1
      this.end()
    }
  }

  private end(): void {
    if (this.ended && this.calls === 0 && !this.freed) {
      this.freed = true
      this.inner.free()
    }
  }

  private async finished(): Promise<void> {
    if (this.session) {
      await throwIfSessionLost(this.session, () => this.closed)
    }
  }
}

export class MoqGroup implements AsyncIterable<ReceivedObject> {
  readonly groupId: bigint
  readonly subgroupId: bigint

  constructor(private readonly inner: WasmGroup) {
    this.groupId = inner.groupId
    this.subgroupId = inner.subgroupId
  }

  /// Ends once the stream finishes; throws a `StreamResetError` when the
  /// publisher reset it.
  [Symbol.asyncIterator](): AsyncIterator<ReceivedObject> {
    return streamObjects(this.inner)
  }
}

/// The objects of one FETCH response; throws a `StreamResetError` when the
/// publisher reset its stream.
export class MoqFetch implements AsyncIterable<ReceivedObject> {
  constructor(private readonly inner: WasmStream) {}

  [Symbol.asyncIterator](): AsyncIterator<ReceivedObject> {
    return streamObjects(this.inner)
  }
}

async function* streamObjects(stream: WasmGroup | WasmStream): AsyncGenerator<ReceivedObject> {
  try {
    yield* objects(() => stream.next())
  } catch (error) {
    throw streamResetError(error)
  } finally {
    stream.free()
  }
}

function streamResetError(error: unknown): unknown {
  const code = (error as { streamResetCode?: StreamResetCode } | undefined)?.streamResetCode
  return code ? new StreamResetError(code, (error as Error).message) : error
}

async function* objects(
  next: () => Promise<WasmObject | undefined>,
  finished: () => Promise<void> = async () => {}
): AsyncGenerator<ReceivedObject> {
  for (;;) {
    const object = await next()
    if (!object) {
      await finished()
      return
    }
    yield received(object)
  }
}

function received(object: WasmObject): ReceivedObject {
  const objectPayload = object.payload
  const copy = {
    groupId: object.groupId,
    subgroupId: object.subgroupId,
    objectId: object.objectId,
    objectStatus: object.status,
    objectPayload,
    objectPayloadLength: objectPayload.byteLength,
    locHeader: object.locHeader
  }
  object.free()
  return copy
}

function location(location: Moqt.MoqLocation): MoqLocation {
  const copy = { groupId: location.groupId, objectId: location.objectId }
  location.free()
  return copy
}

async function request<T>(messageType: string, send: () => Promise<T>): Promise<T> {
  try {
    return await send()
  } catch (error) {
    if (error instanceof Error && typeof (error as { code?: unknown }).code === 'bigint') {
      throw new RequestError(messageType, {
        errorCode: (error as Error & { code: bigint }).code,
        reasonPhrase: error.message
      })
    }
    throw error
  }
}

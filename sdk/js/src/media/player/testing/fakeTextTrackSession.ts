import type {
  CloseInfo,
  MoqLocation,
  MoqNamespaceWatch,
  MoqSession,
  MoqSubscribeGroupStartOptions,
  MoqSubscription,
  NamespaceEvent,
  PublishDone,
  ReceivedObject
} from '../../../core/session'
import { RequestError, RequestErrorCode } from '../../../core/requestError'
import type { CatalogDecryptionError } from '../broadcastCatalog'

export type FakeTextSubscription = {
  namespace: string[]
  track: string
  options: MoqSubscribeGroupStartOptions
  closed: boolean
  deliver(groupId: bigint, text: string, objectId?: bigint): void
  end(done: PublishDone | undefined): void
  outcome(reason: CatalogDecryptionError | undefined): void
}

export type FakeNamespaceWatch = {
  prefix: string[]
  closed: boolean
  announce(namespace: string[]): void
  withdraw(namespace: string[]): void
}

export class FakeTextTrackSession {
  readonly subscriptions: FakeTextSubscription[] = []
  readonly watches: FakeNamespaceWatch[] = []
  readonly absentTracks = new Set<string>()
  readonly closed: Promise<CloseInfo>
  readonly finishSession: (info: CloseInfo) => void
  absent = false
  holdsForPublisher = false
  largest: MoqLocation | undefined
  private held: { accept: () => void; refuse: (error: RequestError) => void }[] = []

  constructor() {
    const deferred = Promise.withResolvers<CloseInfo>()
    this.closed = deferred.promise
    this.finishSession = deferred.resolve
  }

  get heldCount(): number {
    return this.held.length
  }

  appear(): void {
    this.absent = false
    this.absentTracks.clear()
    for (const { accept } of this.held.splice(0)) {
      accept()
    }
  }

  timeOutHeld(): void {
    for (const { refuse } of this.held.splice(0)) {
      refuse(new RequestError('SUBSCRIBE_ERROR', { errorCode: RequestErrorCode.Timeout, reasonPhrase: 'timeout' }))
    }
  }

  get session(): MoqSession {
    return this as unknown as MoqSession
  }

  get isOpen(): boolean {
    return true
  }

  async subscribe(
    namespace: string[],
    track: string,
    options: MoqSubscribeGroupStartOptions = {}
  ): Promise<MoqSubscription> {
    return this.subscribeCurrentGroup(namespace, track, options)
  }

  async subscribeGroupStart(
    namespace: string[],
    track: string,
    _newGroupAfter: number,
    options: MoqSubscribeGroupStartOptions = {}
  ): Promise<MoqSubscription> {
    return this.subscribeCurrentGroup(namespace, track, options)
  }

  async subscribeCurrentGroup(
    namespace: string[],
    track: string,
    options: MoqSubscribeGroupStartOptions = {}
  ): Promise<MoqSubscription> {
    if ((this.absent || this.absentTracks.has(track)) && this.holdsForPublisher && options.rendezvousTimeoutMs) {
      await new Promise<void>((accept, refuse) => this.held.push({ accept, refuse }))
    }
    if (this.absent || this.absentTracks.has(track)) {
      throw new RequestError('SUBSCRIBE_ERROR', {
        errorCode: RequestErrorCode.TrackDoesNotExist,
        reasonPhrase: 'track does not exist'
      })
    }
    const queued: ReceivedObject[] = []
    let wake = () => {}
    let ended = false
    let endDone = (_done: PublishDone | undefined) => {}
    let outcomeListener: ((reason: CatalogDecryptionError | undefined) => void) | undefined
    const done = new Promise<PublishDone | undefined>((resolve) => {
      endDone = resolve
    })
    const subscription: FakeTextSubscription = {
      namespace,
      track,
      options,
      closed: false,
      deliver: (groupId, text, objectId = 0n) => {
        queued.push(textObject(groupId, text, objectId))
        wake()
      },
      end: (published) => {
        ended = true
        endDone(published)
        wake()
      },
      outcome: (reason) => {
        outcomeListener?.(reason)
      }
    }
    this.subscriptions.push(subscription)
    return {
      largest: this.largest,
      done,
      async *[Symbol.asyncIterator]() {
        while (!ended) {
          const object = queued.shift()
          if (object) {
            yield object
          } else if (subscription.closed) {
            return
          } else {
            await new Promise<void>((resolve) => {
              wake = resolve
            })
          }
        }
      },
      close: async () => {
        subscription.closed = true
        wake()
      },
      setDecryptionOutcomeListener: (listener: (reason: CatalogDecryptionError | undefined) => void) => {
        outcomeListener = listener
      }
    } as unknown as MoqSubscription
  }

  async watchNamespaces(prefix: string[]): Promise<MoqNamespaceWatch> {
    const queued: NamespaceEvent[] = []
    let wake = () => {}
    const push = (event: NamespaceEvent) => {
      queued.push(event)
      wake()
    }
    const watch: FakeNamespaceWatch = {
      prefix,
      closed: false,
      announce: (namespace) => push({ kind: 'announced', namespace }),
      withdraw: (namespace) => push({ kind: 'withdrawn', namespace })
    }
    this.watches.push(watch)
    return {
      async *[Symbol.asyncIterator]() {
        while (!watch.closed) {
          const event = queued.shift()
          if (event) {
            yield event
          } else {
            await new Promise<void>((resolve) => {
              wake = resolve
            })
          }
        }
      },
      close: async () => {
        watch.closed = true
        wake()
      }
    } as unknown as MoqNamespaceWatch
  }

  open(track: string): FakeTextSubscription[] {
    return this.subscriptions.filter((subscription) => subscription.track === track && !subscription.closed)
  }
}

export function textObject(groupId: bigint, text: string, objectId = 0n): ReceivedObject {
  const objectPayload = new TextEncoder().encode(text)
  return {
    groupId,
    subgroupId: 0n,
    objectId,
    objectStatus: undefined,
    objectPayload,
    objectPayloadLength: objectPayload.byteLength,
    locHeader: []
  }
}

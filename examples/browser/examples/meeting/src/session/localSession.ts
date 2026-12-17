import { MoqSession, type MoqSubscription, type ReceivedObject, type TrackWriter } from 'moq-wasm'
import {
  type BroadcastWatch,
  type RemoteBroadcast,
  type TranscriptRecord,
  type TranscriptSubscription,
  subscribeTranscript,
  watchBroadcasts
} from 'moq-wasm/media'
import { LocalMember } from '../types/member'
import { ChatMessage } from '../types/chat'
import { MediaPublisher } from '../media/mediaPublisher'
import { RemotePlayers } from '../media/remotePlayers'
import { parseTranscriberStatus, type TranscriberStatus } from '../media/transcript'
import { connectOptions } from '../../../../utils/access'
import { warnUnlessSessionClosed } from '../../../../utils/sessionClosed'
import {
  type ParsedTrackNamespace,
  TRANSCRIBER_BOT_TYPE,
  buildNamespacePrefix,
  buildTrackNamespace,
  buildTranscriberNamespace,
  parseTrackNamespace
} from './trackNamespace'
import { SharedPublish } from './sharedPublish'

interface LocalSessionOptions {
  roomName: string
  userName: string
  relayUrl: string
}

const CHAT_TRACK_NAME = 'chat'
const TRANSCRIBER_STATUS_TRACK_NAME = 'status'

export enum LocalSessionState {
  Idle = 'idle',
  Connecting = 'connecting',
  Ready = 'ready',
  Disconnecting = 'disconnecting',
  Disconnected = 'disconnected'
}

export type RoomWatchHandlers = {
  onMemberAdd: (member: ParsedTrackNamespace, broadcast: RemoteBroadcast) => void
  onMemberRemove: (member: ParsedTrackNamespace, broadcast: RemoteBroadcast) => void
  onTranscriberChange: (present: boolean) => void
}

export class LocalSession {
  readonly roomName: string
  readonly relayUrl: string
  readonly localMember: LocalMember
  readonly publisher: MediaPublisher
  readonly players = new RemotePlayers()
  /// Publishes the member's media and chat and subscribes to the others' chat;
  /// `players` play the others' media on it.
  private session: MoqSession | null = null
  private roomWatch: Promise<BroadcastWatch> | null = null
  private roomWatchHandlers: RoomWatchHandlers | null = null
  private readonly chatTrack = new SharedPublish<TrackWriter>()
  private state: LocalSessionState = LocalSessionState.Idle
  private chatMessageHandler: ((message: ChatMessage) => void) | null = null
  /// Keyed by the id that `subscribeChat` and the transcriber subscriptions return.
  private readonly subscriptions = new Map<bigint, MoqSubscription | TranscriptSubscription>()
  private nextSubscriptionId = 0n

  constructor({ roomName, userName, relayUrl }: LocalSessionOptions) {
    this.roomName = roomName
    this.relayUrl = relayUrl
    this.localMember = { id: userName, name: userName }
    this.publisher = new MediaPublisher(this.trackNamespace)
  }

  get status(): LocalSessionState {
    return this.state
  }

  get trackNamespace(): string[] {
    return buildTrackNamespace(this.roomName, this.localMember.name)
  }

  get trackNamespacePrefix(): string[] {
    return buildNamespacePrefix(this.roomName)
  }

  setRoomWatchHandlers(handlers: RoomWatchHandlers | null): void {
    this.roomWatchHandlers = handlers
  }

  setOnChatMessageHandler(handler: ((message: ChatMessage) => void) | null): void {
    this.chatMessageHandler = handler
  }

  async initialize(): Promise<void> {
    if (this.state === LocalSessionState.Ready || this.state === LocalSessionState.Connecting) {
      return
    }

    this.state = LocalSessionState.Connecting
    try {
      const session = await MoqSession.connect(this.relayUrl, connectOptions())
      this.session = session
      void session.closed.then((close) => {
        if (this.session === session) {
          console.info('[meeting][moqt] connection closed', close)
          this.state = LocalSessionState.Disconnected
        }
      })
      // Published at join so a recorder can subscribe to the chat before the first message.
      // A failure only affects chat: sendChatMessage publishes again.
      this.chatTrack
        .writer(() => session.publishTrack(this.trackNamespace, CHAT_TRACK_NAME))
        .catch((error: unknown) => console.warn('[meeting] chat track publish failed', error))
      await this.publisher.start(session)
      this.state = LocalSessionState.Ready
    } catch (error) {
      this.session?.close()
      this.session = null
      this.state = LocalSessionState.Idle
      throw error
    }
  }

  async disconnect(): Promise<void> {
    if (this.state === LocalSessionState.Idle || this.state === LocalSessionState.Disconnected) {
      return
    }

    this.state = LocalSessionState.Disconnecting
    try {
      await this.unsubscribeAllActiveSubscriptions()
      await this.roomWatch
        ?.then((watch) => watch.close())
        .catch((error) => console.warn('[meeting] failed to close the room watch', error))
      await this.publisher.dispose().catch((error) => console.warn('[meeting] failed to stop the media', error))
      this.players.dispose()
    } finally {
      this.roomWatch = null
      this.roomWatchHandlers = null
      this.chatMessageHandler = null
      this.chatTrack.reset()
      const session = this.session
      this.session = null
      session?.close()
      this.state = LocalSessionState.Disconnected
    }
  }

  private connected(action: string): MoqSession {
    if (this.state !== LocalSessionState.Ready || !this.session) {
      throw new Error(`Cannot ${action} when session state is "${this.state}"`)
    }
    return this.session
  }

  /// Calls the room handlers for every member and bot published in the room,
  /// those already present included. Only the first call sends
  /// SUBSCRIBE_NAMESPACE (draft-14 §9.28 rejects an overlapping one on the
  /// session); later calls wait for it.
  async watchRoom(handlers: RoomWatchHandlers): Promise<void> {
    this.roomWatchHandlers = handlers
    if (this.roomWatch) {
      await this.roomWatch
      return
    }
    const watching = watchBroadcasts(this.connected('watch room'), this.trackNamespacePrefix, {
      filter: (namespace) => this.state === LocalSessionState.Ready && this.roomMember(namespace) !== null,
      onBotChange: (botType, present) => {
        if (botType === TRANSCRIBER_BOT_TYPE) {
          this.activeRoomWatchHandlers()?.onTranscriberChange(present)
        }
      },
      onAdd: (broadcast) => {
        const member = this.roomMember(broadcast.namespace)
        const handlers = this.activeRoomWatchHandlers()
        if (member && handlers) {
          handlers.onMemberAdd(member, broadcast)
        }
      },
      onRemove: (broadcast) => {
        const member = this.roomMember(broadcast.namespace)
        const handlers = this.activeRoomWatchHandlers()
        if (member && handlers) {
          handlers.onMemberRemove(member, broadcast)
        }
      },
      onLog: (level, message) => {
        if (level !== 'info') {
          console[level](`[meeting] ${message}`)
        }
      }
    })
    this.roomWatch = watching
    try {
      await watching
    } catch (error) {
      if (this.roomWatch === watching) {
        this.roomWatch = null
      }
      throw error
    }
  }

  /// The remote member a namespace of this room announces, other than the local
  /// member; null for the transcriber's namespace and anything else.
  private roomMember(namespace: string[]): ParsedTrackNamespace | null {
    const announced = parseTrackNamespace(namespace)
    if (!announced || announced.roomName !== this.roomName || announced.userName === this.localMember.name) {
      return null
    }
    return announced
  }

  private activeRoomWatchHandlers(): RoomWatchHandlers | null {
    return this.state === LocalSessionState.Ready ? this.roomWatchHandlers : null
  }

  /// A member's chat from its next group on. `onEnded` is called when the
  /// publisher ends it with PUBLISH_DONE.
  async subscribeChat(trackNamespace: string[], onEnded: (subscribeId: bigint) => void): Promise<bigint> {
    const session = this.connected('subscribe chat')
    const sender = parseTrackNamespace(trackNamespace)?.userName ?? CHAT_TRACK_NAME
    const handle = await session.subscribe(trackNamespace, CHAT_TRACK_NAME, { filter: 'nextGroupStart' })
    const id = this.track(handle, () => onEnded(id))
    this.read(id, handle, (object) => this.receiveChat(id, sender, trackNamespace, object))
    return id
  }

  private receiveChat(subscriptionId: bigint, sender: string, trackNamespace: string[], object: ReceivedObject): void {
    // The subscription id next to the location tells a second subscription from a second delivery of one object.
    console.info('[meeting][chat] receive', {
      sender,
      subscriptionId: subscriptionId.toString(),
      groupId: object.groupId.toString(),
      subgroupId: object.subgroupId.toString(),
      objectId: object.objectId.toString()
    })
    try {
      const { text, timestamp } = decodeChatPayload(new TextDecoder().decode(object.objectPayload))
      this.chatMessageHandler?.({
        sender,
        trackNamespace: [...trackNamespace],
        groupId: object.groupId,
        text,
        timestamp,
        isLocal: false
      })
    } catch (error) {
      console.error('Failed to decode a chat message:', error)
    }
  }

  /// The transcriber's event timeline, from the current group on.
  async subscribeTranscript(onRecords: (records: TranscriptRecord[]) => void, onEnded: () => void): Promise<bigint> {
    const session = this.connected('subscribe transcript')
    let id: bigint | undefined
    const handle = await subscribeTranscript(session, buildNamespacePrefix(this.roomName), (records) => {
      if (id === undefined || this.subscriptions.has(id)) {
        onRecords(records)
      }
    })
    id = this.track(handle, onEnded)
    return id
  }

  /// The transcriber's recognizer and whether it answers yet: one object per group.
  async subscribeTranscriberStatus(onStatus: (status: TranscriberStatus) => void): Promise<bigint> {
    const session = this.connected('subscribe transcriber status')
    const handle = await session.subscribeCurrentGroup(
      buildTranscriberNamespace(this.roomName),
      TRANSCRIBER_STATUS_TRACK_NAME
    )
    const id = this.track(handle, () => {})
    this.read(id, handle, ({ objectPayload }) => {
      const status = parseTranscriberStatus(objectPayload)
      if (status) {
        onStatus(status)
      }
    })
    return id
  }

  isSubscribed(subscribeId: bigint): boolean {
    return this.subscriptions.has(subscribeId)
  }

  async unsubscribe(subscribeId: bigint): Promise<void> {
    this.connected('unsubscribe')
    const handle = this.subscriptions.get(subscribeId)
    this.subscriptions.delete(subscribeId)
    await handle?.close()
  }

  /// Keeps `handle` under a new id until it is unsubscribed or the publisher ends it
  /// with PUBLISH_DONE, when `onEnded` is called.
  private track(handle: MoqSubscription | TranscriptSubscription, onEnded: () => void): bigint {
    const id = this.nextSubscriptionId++
    this.subscriptions.set(id, handle)
    void handle.done.then((done) => {
      if (done && this.subscriptions.get(id) === handle) {
        this.subscriptions.delete(id)
        onEnded()
      }
    })
    return id
  }

  /// Hands each object of `handle` to `onObject` while `id` stays subscribed.
  private read(id: bigint, handle: MoqSubscription, onObject: (object: ReceivedObject) => void): void {
    void (async () => {
      for await (const object of handle) {
        if (this.subscriptions.get(id) === handle) {
          onObject(object)
        }
      }
    })().catch((error: unknown) => warnUnlessSessionClosed(`[meeting] subscription ${id.toString()} read ended`, error))
  }

  private async unsubscribeAllActiveSubscriptions(): Promise<void> {
    const handles = Array.from(this.subscriptions.entries())
    for (const [subscribeId] of handles) {
      this.subscriptions.delete(subscribeId)
    }
    await Promise.all(
      handles.map(async ([subscribeId, handle]) => {
        try {
          await handle.close()
        } catch (error) {
          console.warn(`[meeting] failed to unsubscribe during disconnect (${subscribeId.toString()})`, error)
        }
      })
    )
  }

  async sendChatMessage(message: string): Promise<void> {
    if (!message.trim()) {
      return
    }
    const session = this.connected('send chat message')
    const writer = await this.chatTrack.writer(() => session.publishTrack(this.trackNamespace, CHAT_TRACK_NAME))
    await writer.writeGroup(new TextEncoder().encode(encodeChatPayload(message)))
  }
}

type ChatEventRecord = {
  T?: number
  data?: { text?: string }
}

function decodeChatPayload(payload: string): { text: string; timestamp: number } {
  const fallback = { text: payload, timestamp: Date.now() }
  try {
    const parsed = JSON.parse(payload)
    const record = Array.isArray(parsed) ? parsed[parsed.length - 1] : parsed
    if (!isObject(record)) {
      return fallback
    }
    const data = isObject(record.data) ? record.data : null
    const text = typeof data?.text === 'string' && data.text.trim() ? data.text : payload
    const timestamp = typeof record.T === 'number' && Number.isFinite(record.T) ? record.T : fallback.timestamp
    return { text, timestamp }
  } catch {
    return fallback
  }
}

function encodeChatPayload(message: string): string {
  const record: ChatEventRecord = { T: Date.now(), data: { text: message } }
  return JSON.stringify([record])
}

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null
}

import { MoqSession, type MoqSubscription, type ReceivedObject } from 'moq-wasm'
import {
  KeyRing,
  type KeyRotationNeeded,
  type LocalBroadcast,
  type LocalSource,
  type TrackWriter,
  RemoteBroadcast,
  createBroadcast,
  parseCatalog,
  parseEventTimelineObject
} from 'moq-wasm/media'
import 'moq-wasm/media/player.css'
import { connectOptions } from '../../utils/access'

const KEY1 = new Uint8Array(16).fill(1)
const KEY2 = new Uint8Array(16).fill(2)
const AUDIO_LEVEL_ID = 0x0c
const VIDEO_CONFIG_ID = 0x0d

let publisherSession: MoqSession | undefined
let publisherKeys: KeyRing | undefined
let broadcast: LocalBroadcast | undefined
let source: LocalSource | undefined
let rawTrack: TrackWriter | undefined

async function publish(url: string, namespace: string[]): Promise<void> {
  publisherSession = await MoqSession.connect(url, connectOptions())
  publisherKeys = KeyRing.withSendKey(1n, KEY1)
  broadcast = await createBroadcast(publisherSession, namespace, { keys: publisherKeys, offerChat: true })
  source = await broadcast.addSource('camera', { label: 'Camera', video: true, audio: true })
  rawTrack = await broadcast.publishTrack('events', { priority: 64 })
}

async function sendChat(text: string): Promise<void> {
  await broadcast!.eventTimeline('chat').send(text)
}

async function sendRaw(payload: string): Promise<void> {
  await rawTrack!.write(new TextEncoder().encode(payload), true, undefined)
}

function prepareKey2(): void {
  publisherKeys!.addKey(2n, KEY2)
}

function useKey2(): void {
  publisherKeys!.setSendKey(2n)
}

function validateKeyRing(): string[] {
  const results: string[] = []
  try {
    KeyRing.withSendKey(1n, new Uint8Array(15))
  } catch (error) {
    results.push(`short:${error instanceof Error ? error.message : String(error)}`)
  }
  const ring = KeyRing.withSendKey(1n, KEY1)
  try {
    ring.setSendKey(2n)
  } catch (error) {
    results.push(`unknown:${error instanceof Error ? error.message : String(error)}`)
  }
  try {
    ring.removeKey(1n)
  } catch (error) {
    results.push(`active:${error instanceof Error ? error.message : String(error)}`)
  }
  const events: KeyRotationNeeded[] = []
  const unsubscribe = ring.onKeyRotationNeeded((event) => events.push(event))
  unsubscribe()
  unsubscribe()
  results.push(`unsubscribed:${events.length}`)
  return results
}

let subscriberSession: MoqSession | undefined
let subscriberKeys: KeyRing | undefined
let remote: RemoteBroadcast | undefined
let chatSubscription: MoqSubscription | undefined
let chatTexts: string[] = []
let chatErrors: string[] = []
let rawSubscription: MoqSubscription | undefined
let rawPayloads: string[] = []
let rawErrors: string[] = []
let subscriberAudioLevels = 0
let lastAudioLevel: { level: number; voiceActivity: boolean } | undefined

async function startSubscriber(url: string, namespace: string[]): Promise<void> {
  subscriberSession = await MoqSession.connect(url, connectOptions())
  subscriberKeys = KeyRing.receiveOnly()
  subscriberKeys.addKey(1n, KEY1)
  remote = new RemoteBroadcast(subscriberSession, namespace, {
    keys: subscriberKeys,
    pauseHiddenVideo: false
  })
  remote.listen({
    onSourceAdd: (view) => {
      document.getElementById('subscriber')?.append(view.element)
    },
    onAudioLevel: (_view, level) => {
      subscriberAudioLevels += 1
      lastAudioLevel = { level: level.level, voiceActivity: level.voiceActivity }
    }
  })
}

async function subscribeChat(namespace: string[]): Promise<void> {
  chatSubscription = await subscriberSession!.subscribeCurrentGroup(namespace, 'chat', {
    keys: subscriberKeys
  })
  void (async () => {
    try {
      for await (const object of chatSubscription!) {
        for (const record of parseEventTimelineObject(object.objectPayload)) {
          const data = record.data as { text?: unknown } | undefined
          if (typeof data?.text === 'string') {
            chatTexts.push(data.text)
          }
        }
      }
    } catch (error) {
      chatErrors.push(error instanceof Error ? error.message : String(error))
    }
  })()
}

async function subscribeRaw(namespace: string[]): Promise<void> {
  rawSubscription = await subscriberSession!.subscribe(namespace, 'events', { keys: subscriberKeys })
  void (async () => {
    try {
      for await (const object of rawSubscription!) {
        rawPayloads.push(new TextDecoder().decode(object.objectPayload))
      }
    } catch (error) {
      rawErrors.push(error instanceof Error ? error.message : String(error))
    }
  })()
}

function prepareSubscriberKey2(): void {
  subscriberKeys!.addKey(2n, KEY2)
}

function subscriberSnapshot() {
  const view = remote?.sources.get('camera')
  return {
    sources: [...(remote?.sources.keys() ?? [])],
    video: view?.state.video,
    audio: view?.state.audio,
    videoSize: view?.state.videoSize,
    videoObjects: view?.stats().videoObjects ?? 0,
    audioObjects: view?.stats().audioObjects ?? 0,
    audioLevels: subscriberAudioLevels,
    lastAudioLevel,
    playingAudioLevel: view?.playingAudioLevel(),
    chatTexts: [...chatTexts],
    chatErrors: [...chatErrors],
    rawPayloads: [...rawPayloads],
    rawErrors: [...rawErrors]
  }
}

let wrongKeySession: MoqSession | undefined
let keylessWireSession: MoqSession | undefined
let wrongKeyRemote: RemoteBroadcast | undefined
let wrongKeySources: string[] = []
let wrongKeyAudioLevels = 0
let wrongKeyCatalogs = 0
let wrongKeyLogs: string[] = []
let wrongKeyDecryptionErrors: string[] = []

async function startWrongKey(url: string, namespace: string[]): Promise<void> {
  wrongKeySession = await MoqSession.connect(url, connectOptions())
  const keys = KeyRing.receiveOnly()
  keys.addKey(1n, new Uint8Array(16).fill(9))
  wrongKeyRemote = new RemoteBroadcast(wrongKeySession, namespace, {
    keys,
    pauseHiddenVideo: false,
    onLog: (level, message) => wrongKeyLogs.push(`${level}:${message}`)
  })
  wrongKeyRemote.catalog.listen({
    onCatalog: () => {
      wrongKeyCatalogs += 1
    },
    onPublisherAbsent: () => {}
  })
  wrongKeyRemote.listen({
    onSourceAdd: (view) => {
      wrongKeySources.push(view.name)
    },
    onAudioLevel: () => {
      wrongKeyAudioLevels += 1
    },
    onDecryptionError: (reason) => wrongKeyDecryptionErrors.push(reason)
  })
}

function wrongKeySnapshot() {
  return {
    sources: [...wrongKeySources],
    audioLevels: wrongKeyAudioLevels,
    catalogs: wrongKeyCatalogs,
    logs: [...wrongKeyLogs],
    decryptionErrors: [...wrongKeyDecryptionErrors]
  }
}

let keylessSession: MoqSession | undefined
let keylessRemote: RemoteBroadcast | undefined
let keylessDecryptionErrors: string[] = []

async function startKeyless(url: string, namespace: string[]): Promise<void> {
  keylessSession = await MoqSession.connect(url, connectOptions())
  keylessWireSession = await MoqSession.connect(url, connectOptions())
  keylessRemote = new RemoteBroadcast(keylessSession, namespace, { pauseHiddenVideo: false })
  keylessRemote.listen({
    onDecryptionError: (reason) => keylessDecryptionErrors.push(reason)
  })
}

function keylessSnapshot() {
  return {
    decryptionErrors: [...keylessDecryptionErrors]
  }
}

async function nextObjects(subscription: MoqSubscription, count: number, timeoutMs: number): Promise<ReceivedObject[]> {
  const iterator = subscription[Symbol.asyncIterator]()
  const objects: ReceivedObject[] = []
  for (let index = 0; index < count; index += 1) {
    const next = await Promise.race([
      iterator.next(),
      new Promise<IteratorResult<ReceivedObject>>((resolve) =>
        setTimeout(() => resolve({ done: true, value: undefined as unknown as ReceivedObject }), timeoutMs)
      )
    ])
    if (next.done) {
      break
    }
    objects.push(next.value)
  }
  await subscription.close()
  return objects
}

async function probeWire(namespace: string[]) {
  const session = keylessWireSession!
  const catalogSubscription = await session.subscribeCurrentGroup(namespace, 'catalog')
  const catalogObjects = await nextObjects(catalogSubscription, 1, 5_000)
  const catalogText = catalogObjects[0] ? new TextDecoder().decode(catalogObjects[0].objectPayload) : ''
  let catalogParsed = true
  try {
    parseCatalog(catalogText)
  } catch {
    catalogParsed = false
  }

  const chatSubscription = await session.subscribeCurrentGroup(namespace, 'chat')
  const chatObjects = await nextObjects(chatSubscription, 2, 5_000)
  const chatRecords = chatObjects.flatMap((object) =>
    parseEventTimelineObject(object.objectPayload).map((record) => JSON.stringify(record.data))
  )
  const chatPlain = chatObjects.map((object) => new TextDecoder().decode(object.objectPayload))

  const audioSubscription = await session.subscribeCurrentGroup(namespace, 'camera_audio')
  const audioObjects = await nextObjects(audioSubscription, 1, 10_000)
  const audioHeaders = audioObjects[0]?.locHeader ?? []
  const audioHeaderIds = Array.isArray(audioHeaders)
    ? audioHeaders.map((extension: { id: number }) => extension.id)
    : []

  const rawSubscription = await session.subscribeCurrentGroup(namespace, 'events')
  const rawObjects = await nextObjects(rawSubscription, 1, 10_000)
  const rawPlain = rawObjects.map((object) => new TextDecoder().decode(object.objectPayload))

  return {
    catalogCount: catalogObjects.length,
    catalogParsed,
    catalogHasTracks: catalogText.includes('"tracks"'),
    chatCount: chatObjects.length,
    chatRecords,
    chatPlain,
    audioCount: audioObjects.length,
    audioHeaderIds,
    audioProtectedHeaders: audioHeaderIds.includes(AUDIO_LEVEL_ID) || audioHeaderIds.includes(VIDEO_CONFIG_ID),
    rawCount: rawObjects.length,
    rawPlain
  }
}

const api = {
  publish,
  sendChat,
  sendRaw,
  prepareKey2,
  useKey2,
  validateKeyRing,
  startSubscriber,
  subscribeChat,
  subscribeRaw,
  prepareSubscriberKey2,
  subscriberSnapshot,
  startWrongKey,
  wrongKeySnapshot,
  startKeyless,
  keylessSnapshot,
  probeWire
}

declare global {
  interface Window {
    e2eeE2E: typeof api
  }
}

window.e2eeE2E = api

window.addEventListener('pagehide', () => {
  publisherSession?.close()
  subscriberSession?.close()
  wrongKeySession?.close()
  keylessSession?.close()
  keylessWireSession?.close()
})

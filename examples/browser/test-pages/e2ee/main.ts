import { MoqSession, type MoqSubscription, type ReceivedObject } from 'moq-wasm'
import {
  KeyRing,
  type KeyRotationNeeded,
  type LocalBroadcast,
  type LocalSource,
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

async function publish(url: string, namespace: string[]): Promise<void> {
  publisherSession = await MoqSession.connect(url, connectOptions())
  publisherKeys = KeyRing.withSendKey(1n, KEY1)
  broadcast = await createBroadcast(publisherSession, namespace, { keys: publisherKeys, offerChat: true })
  source = await broadcast.addSource('camera', { label: 'Camera', video: true, audio: true })
}

async function sendChat(text: string): Promise<void> {
  await broadcast!.eventTimeline('chat').send(text)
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
    chatErrors: [...chatErrors]
  }
}

let keylessSession: MoqSession | undefined
let keylessWireSession: MoqSession | undefined
let keylessKeys: KeyRing | undefined
let keylessRemote: RemoteBroadcast | undefined
let keylessSources: string[] = []
let keylessAudioLevels = 0
let keylessCatalogs = 0
let keylessLogs: string[] = []

async function startKeyless(url: string, namespace: string[]): Promise<void> {
  keylessSession = await MoqSession.connect(url, connectOptions())
  keylessWireSession = await MoqSession.connect(url, connectOptions())
  keylessKeys = KeyRing.receiveOnly()
  keylessRemote = new RemoteBroadcast(keylessSession, namespace, {
    keys: keylessKeys,
    pauseHiddenVideo: false,
    onLog: (level, message) => keylessLogs.push(`${level}:${message}`)
  })
  keylessRemote.catalog.listen({
    onCatalog: () => {
      keylessCatalogs += 1
    },
    onPublisherAbsent: () => {}
  })
  keylessRemote.listen({
    onSourceAdd: (view) => {
      keylessSources.push(view.name)
    },
    onAudioLevel: () => {
      keylessAudioLevels += 1
    }
  })
}

function keylessSnapshot() {
  return {
    sources: [...keylessSources],
    audioLevels: keylessAudioLevels,
    catalogs: keylessCatalogs,
    logs: [...keylessLogs]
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

  return {
    catalogCount: catalogObjects.length,
    catalogParsed,
    catalogHasTracks: catalogText.includes('"tracks"'),
    chatCount: chatObjects.length,
    chatRecords,
    chatPlain,
    audioCount: audioObjects.length,
    audioHeaderIds,
    audioProtectedHeaders: audioHeaderIds.includes(AUDIO_LEVEL_ID) || audioHeaderIds.includes(VIDEO_CONFIG_ID)
  }
}

const api = {
  publish,
  sendChat,
  prepareKey2,
  useKey2,
  validateKeyRing,
  startSubscriber,
  subscribeChat,
  prepareSubscriberKey2,
  subscriberSnapshot,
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
  keylessSession?.close()
  keylessWireSession?.close()
})

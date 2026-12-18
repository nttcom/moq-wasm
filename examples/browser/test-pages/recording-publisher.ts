import { MoqSession } from 'moq-wasm'
import { type LocalBroadcast, createBroadcast } from 'moq-wasm/media'

let session: MoqSession | undefined
let eventSession: MoqSession | undefined
let broadcast: LocalBroadcast | undefined
let chatSession: MoqSession | undefined
let chatBroadcast: LocalBroadcast | undefined

// Publishes a fixed transcript without an ASR dependency.
export async function publishTranscript(relay: string, namespace: string[]): Promise<void> {
  session = await MoqSession.connect(relay)
  const writer = await session.publishTrack(namespace, 'transcript')
  const status = await session.publishTrack(namespace, 'status')
  await status.writeGroup(new TextEncoder().encode(JSON.stringify({ asr: 'test', state: 'ready' })))
  const payload = JSON.stringify([{ T: Date.now(), data: { speaker: 'alice', text: 'archived transcript' } }])
  await writer.writeGroup(new TextEncoder().encode(payload))
  await session.announce(namespace)
}

export async function publishEventTimelines(relay: string, namespace: string[]): Promise<void> {
  eventSession = await MoqSession.connect(relay)
  broadcast = await createBroadcast(eventSession, namespace, {
    offerChat: true,
    eventTimelines: [{ name: 'reaction', eventType: 'io.example.reaction.v1' }]
  })
  await broadcast.addSource('camera', { label: 'Camera', video: true, audio: true })
  await broadcast.eventTimeline('chat').send('archive chat message')
  await broadcast.eventTimeline('reaction').push({ emoji: '👍' })
}

/// Publishes a broadcast with a chat timeline and no media, as a participant who only listens and chats.
/// `sendChat` sends to it.
export async function publishChatOnly(relay: string, namespace: string[]): Promise<void> {
  chatSession = await MoqSession.connect(relay)
  chatBroadcast = await createBroadcast(chatSession, namespace, { offerChat: true })
}

export async function sendChat(text: string): Promise<void> {
  await chatBroadcast!.eventTimeline('chat').send(text)
}

window.addEventListener('pagehide', () => {
  session?.close()
  eventSession?.close()
  chatSession?.close()
})

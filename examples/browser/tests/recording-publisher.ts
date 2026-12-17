import { MoqSession } from 'moq-wasm'
import { type LocalBroadcast, createBroadcast } from 'moq-wasm/media'

let session: MoqSession | undefined
let eventSession: MoqSession | undefined
let broadcast: LocalBroadcast | undefined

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

// Publishes a participant with camera, chat and a custom event timeline through the media SDK.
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

window.addEventListener('pagehide', () => {
  session?.close()
  eventSession?.close()
})

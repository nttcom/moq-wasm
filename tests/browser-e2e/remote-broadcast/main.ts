import { MoqSession } from 'moq-wasm'
import {
  type BroadcastWatch,
  LivePlayer,
  type LocalBroadcast,
  type LocalSource,
  PhoneCall,
  RemoteBroadcast,
  type SourceView,
  createBroadcast,
  watchBroadcasts
} from 'moq-wasm/media'
import 'moq-wasm/media/player.css'
import { connectOptions } from '../../../examples/browser/utils/access'
import { getErrorMessage } from '../../../examples/browser/utils/page'

export type ViewSnapshot = {
  name: string
  video: string
  audio: string
  hasVideoSize: boolean
  videoObjects: number
  parent: string | undefined
}

const events: string[] = []
let remote: RemoteBroadcast | undefined

async function start(url: string, namespace: string[]): Promise<void> {
  const session = await MoqSession.connect(url, connectOptions())
  remote = new RemoteBroadcast(session, namespace)
  remote.listen({
    onSourceAdd: (view) => {
      events.push(`add ${view.name}`)
      document.getElementById('first')?.append(view.element)
    },
    onSourceRemove: (view) => events.push(`remove ${view.name} attached=${view.element.isConnected}`)
  })
}

function snapshot(): ViewSnapshot[] {
  return [...(remote?.sources.values() ?? [])].map((view: SourceView) => ({
    name: view.name,
    video: view.state.video,
    audio: view.state.audio,
    hasVideoSize: view.state.videoSize !== undefined,
    videoObjects: view.stats().videoObjects,
    parent: view.element.parentElement?.id
  }))
}

/// Moves the view in one task, as a page that enlarges a tile does.
function move(name: string, slot: string): void {
  const view = remote?.sources.get(name)
  if (view) {
    document.getElementById(slot)?.append(view.element)
  }
}

const watched: string[] = []
let watch: BroadcastWatch | undefined

async function startWatching(url: string, prefix: string[], own: string[], bot: string[]): Promise<void> {
  const session = await MoqSession.connect(url, connectOptions())
  const botSession = await MoqSession.connect(url, connectOptions())
  await createBroadcast(session, own)
  await createBroadcast(botSession, bot)
  watch = await watchBroadcasts(session, prefix, {
    filter: (namespace) => namespace.join('/') !== bot.join('/'),
    onAdd: (broadcast) => watched.push(`add ${broadcast.namespace.join('/')}`),
    onRemove: (broadcast) => watched.push(`remove ${broadcast.namespace.join('/')}`)
  })
}

let published: LocalBroadcast | undefined

/// Publishes a broadcast on a session of its own, which `closePublished` leaves open.
async function publish(url: string, namespace: string[]): Promise<void> {
  const session = await MoqSession.connect(url, connectOptions())
  published = await createBroadcast(session, namespace)
}

/// How many times `reportError` reported each throwing callback, by callback name.
const reported = new Map<string, number>()
/// What the recording listener received, and how often the throwing `LivePlayer`
/// callbacks ran before they threw.
const heard = { events: [] as string[], audioLevels: 0, liveFrames: 0, playerAudioLevels: 0 }
let player: LivePlayer | undefined

class PageBug extends Error {}

addEventListener('error', (event) => {
  if (event.error instanceof PageBug) {
    reported.set(event.error.message, (reported.get(event.error.message) ?? 0) + 1)
    event.preventDefault()
  }
})

function bug(callback: string): never {
  throw new PageBug(callback)
}

/// Plays the broadcast as `start` does, through a listener whose every
/// callback throws ahead of one that records, and through a `LivePlayer`
/// whose every callback throws.
async function startThrowing(url: string, namespace: string[]): Promise<void> {
  const session = await MoqSession.connect(url, connectOptions())
  remote = new RemoteBroadcast(session, namespace, { onLog: () => bug('RemoteBroadcastOptions.onLog') })
  remote.listen({
    onSourceAdd: (view) => {
      document.getElementById('first')?.append(view.element)
      view.listen({ onChange: () => bug('onChange'), onPlayerChange: () => bug('onPlayerChange') })
      bug('onSourceAdd')
    },
    onSourceRemove: () => bug('onSourceRemove'),
    onAudioLevel: () => bug('onAudioLevel')
  })
  remote.listen({
    onSourceAdd: (view) => heard.events.push(`add ${view.name}`),
    onSourceRemove: (view) => heard.events.push(`remove ${view.name}`),
    onAudioLevel: () => {
      heard.audioLevels += 1
    }
  })
  // Its own session: `remote` already subscribes to this broadcast's catalog on
  // `session`, and a session subscribes to a track once.
  const playerSession = await MoqSession.connect(url, connectOptions())
  player = new LivePlayer({
    container: document.getElementById('player') as HTMLElement,
    callbacks: {
      onStateChange: () => bug('LivePlayer.onStateChange'),
      onLiveFrame: () => {
        heard.liveFrames += 1
        bug('LivePlayer.onLiveFrame')
      },
      onLog: () => bug('LivePlayer.onLog'),
      onAudioLevel: () => {
        heard.playerAudioLevels += 1
        bug('LivePlayer.onAudioLevel')
      }
    }
  })
  await player.start(playerSession, namespace)
}

function throwing() {
  return {
    reported: Object.fromEntries(reported),
    heard: { ...heard, events: [...heard.events] },
    playerVideoObjects: player?.stats().videoObjects ?? 0
  }
}

/// Chrome's track a page writes frames to, absent from the DOM types.
declare class MediaStreamTrackGenerator extends MediaStreamTrack {
  constructor(init: { kind: 'video' })
  readonly writable: WritableStream<VideoFrame>
}

let stillSource: LocalSource | undefined
const stillCanvas = document.createElement('canvas')
let generator: MediaStreamTrackGenerator | undefined
/// How long `writeGenerated` writes frames, so a subscriber has taken the
/// track up before the last ones.
const GENERATED_MS = 2_000

/// Publishes a 1080p picture painted once, from a canvas, which Chrome
/// captures only when it changes, or from a generator track that
/// `writeGenerated` writes to.
async function publishStill(url: string, namespace: string[], capture: 'canvas' | 'generator'): Promise<void> {
  const canvas = stillCanvas
  canvas.width = 1920
  canvas.height = 1080
  generator = capture === 'generator' ? new MediaStreamTrackGenerator({ kind: 'video' }) : undefined
  const track = generator ?? canvas.captureStream().getVideoTracks()[0]
  const session = await MoqSession.connect(url, connectOptions())
  const broadcast = await createBroadcast(session, namespace)
  stillSource = await broadcast.addSource('screen', { video: track })
  const context = canvas.getContext('2d')!
  context.fillStyle = 'teal'
  context.fillRect(0, 0, canvas.width, canvas.height)
  context.fillStyle = 'white'
  context.font = '48px sans-serif'
  for (let line = 0; line < 18; line++) {
    context.fillText(
      `A shared document, line ${line}: the quick brown fox jumps over the lazy dog`,
      40,
      60 * (line + 1)
    )
  }
}

/// Writes the still picture to the generator track at 30 fps for
/// `GENERATED_MS` and then no more, as a camera that froze.
async function writeGenerated(): Promise<void> {
  const writer = generator!.writable.getWriter()
  for (let at = 0; at < GENERATED_MS; at += 33) {
    await writer.write(new VideoFrame(stillCanvas, { timestamp: at * 1000 }))
    await new Promise((resolve) => setTimeout(resolve, 33))
  }
}

function stillPublished() {
  const video = stillSource?.stats().video
  return { encodedKbps: video?.encodedKbps, encodedFramesPerSecond: video?.encodedFramesPerSecond }
}

/// Times the still player turned stalled.
let stalls = 0

async function playStill(url: string, namespace: string[]): Promise<void> {
  const session = await MoqSession.connect(url, connectOptions())
  let stalled = false
  const still: LivePlayer = new LivePlayer({
    container: document.getElementById('player') as HTMLElement,
    callbacks: {
      onStateChange: () => {
        stalls += !stalled && still.state.stalled ? 1 : 0
        stalled = still.state.stalled
      }
    }
  })
  player = still
  await still.start(session, namespace)
}

function stillPlayback() {
  return { stalls, stalled: player?.state.stalled ?? false, videoObjects: player?.stats().videoObjects ?? 0 }
}

let call: PhoneCall | undefined
/// The `control` track's commands, then `done <code>` once it ended.
const control: string[] = []

/// Joins a call no gateway answers as `local`, and follows its `control`
/// track on another session.
async function joinCall(url: string, callNamespace: string[], local: string[]): Promise<void> {
  const session = await MoqSession.connect(url, connectOptions())
  call = await PhoneCall.join(session, { call: callNamespace, local, audio: true })
  const follower = await MoqSession.connect(url, connectOptions())
  const subscription = await follower.subscribe(local, 'control')
  void (async () => {
    try {
      for await (const object of subscription) {
        control.push(new TextDecoder().decode(object.objectPayload))
      }
      control.push(`done ${(await subscription.done)?.code}`)
    } catch (error) {
      control.push(`failed ${getErrorMessage(error)}`)
    }
  })()
}

const api = {
  start,
  snapshot,
  move,
  events: () => [...events],
  startWatching,
  watched: () => [...watched],
  publish,
  closePublished: () => published?.close(),
  startThrowing,
  throwing,
  publishStill,
  stillPublished,
  writeGenerated,
  playStill,
  stillPlayback,
  joinCall,
  hangUp: () => call?.hangUp(),
  control: () => [...control]
}

declare global {
  interface Window {
    remoteBroadcastE2E: typeof api
  }
}

window.remoteBroadcastE2E = api

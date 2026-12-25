# moq-wasm for JavaScript

Browser SDK for publishing and playing live video, audio, and data over Media over QUIC Transport (MoQT), using WebTransport (with WebSocket fallback) and WebCodecs.

## Core concepts

- **Session (`MoqSession`)**: A connection to a MoQT relay. Reconnects and `GOAWAY` handoffs are handled automatically. Iterating a subscription (`for await`, `events()`, `groups()`) or a namespace watch ends normally on `PUBLISH_DONE` or when you close it or the session; if the session ends for any other reason (connection lost, relay closed it, token expired), iteration delivers what already arrived and then throws `SessionClosedError`, whose `closeInfo` is the `CloseInfo` that `session.closed` resolves to. A reconnect the session survives does not end iteration.
- **Namespace & track**: Streams live at a `namespace` path (e.g. `['anon', 'room-1']`) and a track name (e.g. `'camera'`). Public demo namespaces start with `'anon'`; authenticated apps use a JWT whose `appId` is the first segment.
- **Broadcast (MSF)**: A bundle of video, audio, and event tracks described by a `catalog` track, interoperable with the [Python](https://github.com/nttcom/moq-wasm/blob/master/sdk/python/README.md) and [Rust](https://github.com/nttcom/moq-wasm/blob/master/sdk/rust/README.md) SDKs.

## Entry points

| Import path          | Use for                                                                                                                                           |
| -------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------- |
| `moq-wasm`           | `MoqSession`, raw tracks (`publishTrack`, `subscribe`, `fetch`), namespace watches                                                                |
| `moq-wasm/media`\*   | `createBroadcast`, `LivePlayer`, `RemoteBroadcast`, `PhoneCall`, `watchBroadcasts`, `subscribeTranscript`, `KeyRing`, `botNamespace`, `botTypeOf` |
| `moq-wasm/element`   | `<moq-player>` custom HTML element                                                                                                                |
| `moq-wasm/recording` | `openRecording` for replaying a recorded MoQ archive by app and recording ID, `listRecordings` for the recorder's recordings                      |

\*`moq-wasm/media` is unstable and may change in any minor release.

## Install

In an empty directory, install Vite and the latest SDK release:

```shell
npm install -D vite
npm install https://github.com/nttcom/moq-wasm/releases/download/js-sdk-v0.15.1/moq-wasm-0.15.1.tgz
```

Exclude `moq-wasm` from Vite pre-bundling in `vite.config.mjs` so Vite can load its `.wasm` binary and workers:

```js
export default { optimizeDeps: { exclude: ['moq-wasm'] } }
```

### Other bundlers

Webpack 5 loads the SDK's `.wasm` binary and workers with no SDK-specific configuration, so an existing webpack 5 config works unchanged.

Next.js (App Router) needs only a client component that calls `MoqSession.connect` from an effect, with no `next.config` changes:

```tsx
'use client'

import { useEffect } from 'react'
import { MoqSession } from 'moq-wasm'

export default function Page() {
  useEffect(() => {
    const connecting = MoqSession.connect('https://relay.moqt.research.skyway.io:443')
    connecting
      .then((session) => {
        // use session
      })
      .catch(console.error)
    return () => {
      connecting.then((session) => session.close()).catch(() => {})
    }
  }, [])
  return null
}
```

## Quickstart: Publish your camera

Create `index.html`:

```html
<button id="publish">Publish camera</button>
<video autoplay muted playsinline></video>
<output></output>
<script type="module" src="/main.js"></script>
```

Create `main.js`. This connects to the public demo relay on a random `anon` namespace (anyone with that namespace can watch while the tab stays open):

```js
import { MoqSession } from 'moq-wasm'
import { createBroadcast } from 'moq-wasm/media'

const button = document.querySelector('#publish')
button.onclick = async () => {
  button.disabled = true
  const session = await MoqSession.connect('https://relay.moqt.research.skyway.io:443')
  const namespace = ['anon', crypto.randomUUID()]
  const broadcast = await createBroadcast(session, namespace)
  const camera = await broadcast.addSource('camera', { video: true })
  document.querySelector('video').srcObject = camera.stream
  document.querySelector('output').textContent = namespace.join('/')
}
```

Try it:

1. Run `npx vite` and open the local URL in Chrome.
2. Click **Publish camera** and allow camera access — your preview and namespace appear.
3. Open [Live Viewer](https://nttcom.github.io/moq-wasm/examples/live-viewer/?access=public), paste the namespace, and click **Watch**. Close the publisher tab to stop.

### Noise suppression

Pass an `audioProcessor` to run the microphone through a noise suppressor before it is encoded. The SDK includes `rnnoise` ([RNNoise](https://github.com/xiph/rnnoise) in an `AudioWorklet`); wrap any other library as an `AudioProcessor` the same way:

```js
import { rnnoise } from 'moq-wasm/media'

const microphone = await broadcast.addSource('microphone', { audio: true, audioProcessor: rnnoise })
await microphone.setAudioProcessor(undefined) // publish the microphone as captured
await microphone.setAudioProcessor(async (track) => {
  const processed = await otherLibrary.process(track)
  return { track: processed, close: () => otherLibrary.stop() }
})
```

### Silence in calls

For the microphone of a call, we recommend `skipSilence: true`, which sends almost nothing while nobody speaks. It is off by default:

```js
const microphone = await broadcast.addSource('microphone', { audio: true, skipSilence: true })
```

- Leave it off for music and the sound of a shared screen, whose quiet passages it cuts.
- Update every viewer to 0.15.1 or later first; older players can count the silence as audio breaks.
- The amount of traffic shows the relay and network observers when somebody speaks, even with end-to-end encryption.

## Watch a broadcast

### Option A: `LivePlayer`

Create `watch.html` and `watch.js` next to the publisher:

```html
<input placeholder="namespace" />
<button id="watch">Watch</button>
<div id="player"></div>
<script type="module" src="/watch.js"></script>
```

```js
import { MoqSession } from 'moq-wasm'
import { LivePlayer } from 'moq-wasm/media'
import 'moq-wasm/media/player.css'

const player = new LivePlayer({ container: document.querySelector('#player') })

document.querySelector('#watch').onclick = async () => {
  const session = await MoqSession.connect('https://relay.moqt.research.skyway.io:443')
  await player.start(session, document.querySelector('input').value.split('/'))
}
```

Open `/watch.html` in another tab, paste the publisher's namespace, and click **Watch** (calling `player.start()` inside a click handler lets the browser play audio). Also import `moq-wasm/media/controls.css` if you attach `PlayerControls`.

On a draft-18 connection the relay accepts one subscription per track in each role and refuses a second with `DUPLICATE_SUBSCRIPTION` after waiting 1 s for the first to end. Two `LivePlayer`s on one session therefore cannot play the same track: use one player, or open a second session for the second player. Passing one shared `BroadcastCatalog` to both (`player.start(session, namespace, catalog)`) shares the catalog subscription; each player still subscribes its own media tracks.

### Option B: `<moq-player>` element

`<moq-player>` embeds a player without constructing `LivePlayer` manually:

```html
<input placeholder="namespace" />
<button id="watch">Watch</button>
<moq-player controls></moq-player>
<script type="module" src="/watch.js"></script>
```

```js
import 'moq-wasm/element'
import 'moq-wasm/media/player.css'
import 'moq-wasm/media/controls.css'

const player = document.querySelector('moq-player')
document.querySelector('#watch').onclick = () => {
  player.setAttribute('namespace', document.querySelector('input').value)
  player.setAttribute('src', 'https://relay.moqt.research.skyway.io:443')
}
```

Playback starts while the element is in the document with `namespace` and `src` (or `session`), restarts when `src`, `session`, `namespace`, `token`, or `tracks` changes, and stops on removal (closing any session opened via `src`).

| Attribute / property | Description                                                                                |
| -------------------- | ------------------------------------------------------------------------------------------ |
| `src`                | Relay URL                                                                                  |
| `namespace`          | `/`-separated track namespace                                                              |
| `token`              | Auth JWT string (attribute), or `() => Promise<string>` returning a fresh token (property) |
| `controls`           | Show seek bar and quality, audio, and buffer controls                                      |
| `packaging`          | `loc` (default) or `cmaf`; changing while playing switches without restarting              |
| `session` (property) | Existing `MoqSession` to reuse instead of `src` (never closed by the element)              |
| `tracks` (property)  | Explicit tracks to play instead of catalog discovery (same shape as `LivePlayer.start`)    |
| `player` (read-only) | Active `LivePlayer` while playing (for `setVolume`, `stats`, etc.)                         |

Events: `statechange`, `liveframe` (mirroring `LivePlayerCallbacks`), and `error` (`ErrorEvent`) on connect/start failure. See the [Embed example](https://github.com/nttcom/moq-wasm/tree/master/examples/browser/examples/embed).

## Room bots and captions

Bots launched in a room publish at `[...room, 'bots', botType]`. Pass `onBotChange` to `watchBroadcasts` to track when bots enter or leave (including bots already in the room), and call `subscribeTranscript` while the `transcriber` bot is present:

```js
import { botTypeOf, subscribeTranscript, watchBroadcasts } from 'moq-wasm/media'

const room = ['app-id', 'room-1']
let transcript // the latest subscribeTranscript() promise, if the transcriber is in the room

const watch = await watchBroadcasts(session, room, {
  // Exclude bot namespaces if you only play human participants.
  filter: (namespace) => botTypeOf(room, namespace) === undefined,
  onBotChange: (botType, present) => {
    setBotBadge(botType, present)
    if (botType !== 'transcriber') return
    // Close the subscription of the transcriber's previous stay, even one still being set up.
    transcript?.then((subscription) => subscription.close()).catch(() => {})
    transcript = present ? subscribeTranscript(session, room, renderTranscript) : undefined
    transcript?.catch(console.error)
  },
  onAdd: (broadcast) => addParticipant(broadcast),
  onRemove: (broadcast) => removeParticipant(broadcast)
})
```

- `onBotChange` is independent of `filter` and playback: a bot namespace another session published is still passed to `filter` and played unless excluded, while a bot this session published is only reported. Bots are reported on the same watch because a relay rejects a second `SUBSCRIBE_NAMESPACE` with an overlapping prefix (`NAMESPACE_PREFIX_OVERLAP`). `onBotChange` is not called on `watch.close()`.
- `subscribeTranscript` follows the `transcript` track of `botNamespace(room, 'transcriber')` with a joining FETCH and live subscription, skipping malformed objects and records. `onRecords` receives every record in the order the transcriber published them each time they change; history from the joining FETCH has `live === false`, and `onRecords` is not called after `close()`. It rejects with `RequestError` when the transcriber is absent, and its returned `TranscriptSubscription` exposes `done` and `close()`. It subscribes again after 1 s when a SUBSCRIBE is rejected with `InternalError` or `Timeout`, when reading fails, or when a `PUBLISH_DONE` other than `TRACK_ENDED`, `SUBSCRIPTION_ENDED`, `UNAUTHORIZED` or `MALFORMED_TRACK` ends the subscription; records published in between have `live === false`. `done` resolves with the `PUBLISH_DONE` that ends the transcript, or `undefined` if the session ends or `close()` is called first, or when it cannot subscribe again after a failed read.
- Pages reading `session.watchNamespaces(room)` directly can use `botTypeOf(room, namespace)` to recognize bot namespaces and `botNamespace(room, botType)` to build them.

## Event timelines and recorded events

`createBroadcast` lists event timelines in the catalog with `offerChat` (`chat`, `io.skyway.research.moqt.chat.v1`) or `eventTimelines` (`{ name, eventType, priority?, retentionMs? }`). Write them through `LocalBroadcast.eventTimeline(name)`: the SDK registers each track with the offered priority and retention, indexes records by wall-clock time `T`, and opens one group of incremental objects (§8.4). `chat` adds `send(text)` for `data: { text }`:

```js
const broadcast = await createBroadcast(session, namespace, {
  offerChat: true,
  eventTimelines: [{ name: 'reaction', eventType: 'io.example.reaction.v1', retentionMs: 0 }]
})
await broadcast.eventTimeline('chat').send('hello')
await broadcast.eventTimeline('reaction').push({ emoji: '👍' })
```

For a recording opened with `openRecording`, `readRecordedEvents(catalog, participant)` reads every event timeline track the replay catalog of `catalog`'s namespace lists, including arbitrary `eventType`s, as `RecordedEvent`s with `atMicros` in microseconds from the recording start (the record's `M` in milliseconds × 1000, the clock of `PlaybackGroup.positionMicros`), `eventType`, `participant`, `data`, and for chat/transcript `kind`, `speaker` and `text`. `catalog` is a `BroadcastCatalog` for the replay namespace and provides the session and namespace; to read without a player, create one with `new BroadcastCatalog(session, namespace)` and close it after the read. `catalogText(catalog)` resolves with the newest catalog text, starting the subscription if needed; it rejects when the publisher is absent, when the catalog closes, with `RequestError` when the relay refuses the SUBSCRIBE, or with `SessionClosedError` when the session closes. It also rejects on the decryption errors `'missing-key'` and `'not-encrypted'`, but keeps waiting on `'wrong-key'`, because a key added to the `KeyRing` can decrypt the next catalog object; `onDecryptionError` of `catalog.listen` reports all three. `readRecordedEvents` waits for the catalog the same way.

Share the catalog with `LivePlayer.start(session, namespace, catalog)` (its third argument) to subscribe the catalog once: either call may start it, the event tracks are subscribed once each, and the caller closes the catalog after stopping the player. Closing the catalog or the session rejects a pending read; a catalog whose publisher is absent rejects without waiting for it. `PlaybackGroup.shownEvents(events)` returns the events at or before the group's position in time order (for chat and transcript lists) along with each speaker's latest transcript from the preceding 4 s as `captions` (for tile captions); pass an explicit `positionMicros` to preview another position. A rejected event timeline subscription or FETCH propagates:

```js
const catalog = new BroadcastCatalog(session, namespace)
const player = new LivePlayer({ container })
await player.start(session, namespace, catalog)
const events = await readRecordedEvents(catalog, participant)
// On each render with the recording's PlaybackGroup:
const { events: shown, captions } = group.shownEvents(events)
const chat = shown.filter((event) => event.kind === 'chat')
const caption = captions.get(participant)
// When done:
await player.dispose()
await catalog.close()
```

A recording cannot play without its media timeline. When a player cannot receive it, `start` still resolves and `state.mediaTimelineStatus` becomes `mediaTimelineError`. To try again, `stop` and `start` the player. A `PlaybackGroup` ends without waiting for that player, so it need not be removed:

```ts
const player = new LivePlayer({
  container,
  callbacks: {
    onStateChange: () => {
      const { mediaTimelineStatus } = player.state
      if (mediaTimelineStatus.state === 'error') {
        showError(mediaTimelineStatus.text)
      }
    }
  }
})
```

## Receive only some objects (Range Filters)

On draft-23 (offer it with `versions`) the relay sends a subscriber only the objects that pass its `rangeFilters`. Filters with one `setId` must all pass; an object is sent when one set passes.

```ts
const session = await MoqSession.connect(url, { versions: ['draft-23', 'draft-18'] })
// A thumbnail: only keyframes, which are Object 0 of their group.
const video = await session.subscribeCurrentGroup(namespace, 'video', {
  rangeFilters: [{ on: 'objectId', ranges: [[0, 0]] }]
})
// Only audio at -40 dBov or louder: LOC AUDIO_LEVEL (0x0C) is -dBov in the low 7 bits and 0x80 for voice.
const audio = await session.subscribe(namespace, 'audio', {
  rangeFilters: [
    {
      on: { objectProperty: 0x0c },
      ranges: [
        [0, 40],
        [0x80, 0x80 + 40]
      ]
    }
  ]
})
await video.updateRangeFilters([]) // the whole list to be in force: now every frame
```

A relay cannot see AUDIO_LEVEL on an end-to-end encrypted track. Without draft-23, or against a relay that allows no filters, the calls throw a `RequestError` with `RequestErrorCode.NotSupported`; nothing is received unfiltered instead.

### Thumbnails with `LivePlayer`

`keyframesOnly` makes a player receive only the keyframes of its video, so a wall of thumbnails costs a fraction of the bandwidth. `setKeyframesOnly` switches the same player to full video and back. It needs draft-23 and live LOC playback:

```ts
const session = await MoqSession.connect(url, { versions: ['draft-23', 'draft-18'] })
const player = new LivePlayer({ container, keyframesOnly: true })
await player.start(session, namespace)
// The viewer opens this tile.
await player.setKeyframesOnly(false)
```

- The picture changes once per group, as often as the publisher makes keyframes. Turned on during playback, it holds the last frame until the next keyframe; the player never asks for one.
- Audio is not filtered. A rewind fetches every frame.
- While on, automatic quality and `state.stalled` are off.
- On a session without filters the video SUBSCRIBE fails with `RequestErrorCode.NotSupported`: `setKeyframesOnly` rejects with it, `start` logs it through `onLog`, and no full video is received instead. `setKeyframesOnly(false)` subscribes the full video.
- A session cannot subscribe to one track twice. To show a thumbnail and a full view of the same track at once, use two sessions.

## Authentication

Pass a static JWT or an async provider to `MoqSession.connect`. The provider is called before every `CLIENT_SETUP` (including reconnects and `GOAWAY` moves) and during a session before its token expires, so it must return a token of the same app that expires later than the one the session has:

```js
const session = await MoqSession.connect('https://relay.example.com:443', {
  token: async () => fetchTokenFromYourServer()
})
```

## End-to-end encryption

Attach a `KeyRing` to a broadcast to encrypt every object (catalog, media, event timelines, and raw tracks published with `broadcast.publishTrack`) and to a receiver to decrypt one. Tracks published with `MoqSession.publishTrack` are not encrypted. Both require MoQT draft-18. Rotate by adding the new key on every endpoint before switching the publisher's send key. Create the ring after the wasm module has loaded (for example after `MoqSession.connect` or `await init()`):

```js
import { MoqSession } from 'moq-wasm'
import { KeyRing, RemoteBroadcast, createBroadcast } from 'moq-wasm/media'

const publisherSession = await MoqSession.connect(url)
const keys = KeyRing.withSendKey(1n, new Uint8Array(16).fill(1))

const unsubscribe = keys.onKeyRotationNeeded(({ keyId, namespace, trackName }) => {
  console.log(`rotate key ${keyId} for ${namespace.join('/')}/${trackName}`)
})

const broadcast = await createBroadcast(publisherSession, ['anon', 'room'], { keys, offerChat: true })
await broadcast.eventTimeline('chat').send('hello')

const subscriberSession = await MoqSession.connect(url)
const subscriberKeys = KeyRing.receiveOnly()
subscriberKeys.addKey(1n, new Uint8Array(16).fill(1))
const remote = new RemoteBroadcast(subscriberSession, ['anon', 'room'], { keys: subscriberKeys })

// Rotate: add key 2 on every endpoint before switching the send key
const key2 = new Uint8Array(16).fill(2)
keys.addKey(2n, key2)
subscriberKeys.addKey(2n, key2)
keys.setSendKey(2n)
```

`broadcast.publishTrack` publishes a data track of your own, encrypted with the broadcast's keys. The catalog does not list it, so a subscriber takes it by name with the same keys. Keys encrypt the payload and the LOC properties Audio Level and Video Config; the relay can read every other property you pass to `write`, so put secrets in the payload:

```js
const events = await broadcast.publishTrack('events')
const subscription = await subscriberSession.subscribe(['anon', 'room'], 'events', { keys: subscriberKeys })
await events.write(new TextEncoder().encode('hello'), true, undefined) // `true` starts a new group
for await (const object of subscription) {
  console.log(new TextDecoder().decode(object.objectPayload))
}
```

`KeyRing` key ids are u64 `bigint`s and keys are 16-byte `Uint8Array`s; `withSendKey` and `addKey` throw on other lengths, `setSendKey` and `removeKey` throw on unknown key ids, and `removeKey` refuses the active send key. `createBroadcast` encrypts catalog, media, event timelines, and raw tracks written through `broadcast.publishTrack`; `MoqSession.publishTrack` stays plaintext. `RemoteBroadcast`, `watchBroadcasts`, `LivePlayer`, and `BroadcastCatalog` take `keys` as an option, and `MoqSession.subscribe*` / `fetch` accept `keys`. Pass the same keys to a shared `BroadcastCatalog` and its `LivePlayer`. Undecryptable objects are dropped without ending the subscription. `BroadcastCatalogListener.onDecryptionError` and `RemoteBroadcastListener.onDecryptionError` report why the catalog could not be decrypted: `'missing-key'` when no keys are given and the catalog carries a Secure Objects Key ID, `'wrong-key'` for an unknown key ID or failed authentication, and `'not-encrypted'` when keys are given but the catalog has no Key ID. Each reason is told once until a catalog object decrypts, arrives in plaintext, or the publisher leaves; `listen` replays unresolved reasons to a listener added later. `LivePlayer` reports it as `catalogError` in `state.catalogStatus`. Decrypted LOC properties (including `VIDEO_CONFIG` and `AUDIO_LEVEL`) are restored before `LivePlayer` decodes video and reports `onAudioLevel` / `playingAudioLevel()`, and `DeliveryObserver` sees decrypted lengths and timestamps. `KeyRing` bytes cross into wasm once and are never readable back.

## Reference & examples

- **API docs**: [MoqSession](https://nttcom.github.io/moq-wasm/docs/js/classes/core.MoqSession.html), [LivePlayer](https://nttcom.github.io/moq-wasm/docs/js/classes/media.LivePlayer.html), [LivePlayerOptions](https://nttcom.github.io/moq-wasm/docs/js/types/media.LivePlayerOptions.html), [recording](https://nttcom.github.io/moq-wasm/docs/js/modules/recording.html)
- **Multi-party meeting**: [Meeting example](https://github.com/nttcom/moq-wasm/tree/master/examples/browser/examples/meeting) (`watchBroadcasts()`)
- **Changelog**: [CHANGELOG.md](https://github.com/nttcom/moq-wasm/blob/master/sdk/js/CHANGELOG.md)

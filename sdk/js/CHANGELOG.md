# Changelog

## 0.15.1

- `SourceOptions.skipSilence` stops sending the silence of a call's microphone: while the audio is silent, a 1-byte Opus DTX packet goes out every 400 ms in place of the audio. It is off by default, and not for music or the sound of a shared screen. Update every receiver to this version before a publisher turns it on: older players can count the silence as audio breaks. `LivePlayer` and recording playback play these gaps as silence, and leave them out of `audioBreaks`, `audioConcealedMs`, and `maxArrivalGapMs`.

- `LivePlayerState.mediaTimelineStatus` reports the status of the broadcast's media timeline: `mediaTimelineNotLoaded`, `mediaTimelineLoaded`, or `mediaTimelineError` with a `message`. A recording cannot play without its media timeline; `stop` and `start` the player to try again. `PlayerStatusDetail` has these three new keys, so an exhaustive `switch` over `key` needs a case for each.

- `LivePlayer` reports a catalog it cannot decrypt as `catalogError` in `state.catalogStatus` and logs it, instead of staying at `catalogNotLoaded`. A decryption error is told again after the publisher leaves and returns.

- `BufferPolicy.arrivalQuantile` applies to the audio and the video separately, and the buffer follows the slower of the two. A policy below 1 can hold a slightly larger buffer than before.

- Browser telemetry reports video publisher statistics for `LocalBroadcast`, including video-only sources and per-rendition bitrate, frame rate, and resolution.

- Fixed the first words of a participant sounding robotic or breaking up when their audio arrives before any video, including after each unmute without a camera. When live playback opens on audio alone, `LivePlayer` and `RemoteBroadcast` leave room for 150 ms of arrival jitter instead of one audio chunk, capped by `setBufferPolicy`'s `maximumMs`, and shed the excess by playing slightly faster once 10 s of arrivals have been measured. With `setCatchUp('off')` or an `audioVideoSync` other than `'synced'`, playback opens as before.

- Fixed audio timestamps after lost microphone input in Chrome: when the encoder worker stalls and Chrome drops captured audio, later audio keeps its true capture time, so players no longer show the video late against the sound.

- Fixed `PlaybackGroup`:
  - It closes the `AudioContext` it made once its last player leaves, by `group.remove(player)` or `player.dispose()`. An `AudioContext` passed as `LivePlayerOptions.audioContext` stays open. `player.dispose()` also takes the player out of its group, so calling `group.remove(player)` first is no longer required.
  - It ends even when the media timeline of one recorded player could not be received.
  - Adding a player back while the group plays no longer moves the group's position when that player's audio arrives late. Audio that arrives too late is skipped.

- Fixed `MoqSession.connect` leaving its WebTransport open when connecting fails after the transport opened, for example when the `token` function rejects.

- Fixed `TrackWriter.nextSubscriber()` not resolving for subscriptions the broadcast accepts itself (the catalog, declared tracks, and offered timelines).

- End-to-end encrypted broadcasts:
  - The catalog is resent immediately when the send key changes, so a joiner holding only the new key sees it without waiting for the refresh interval.
  - Encrypting and decrypting large objects is faster.
  - The catalog JSON is no longer logged at DEBUG level, so telemetry no longer receives it.
  - Keyed group readers no longer pass an empty Normal object through as decrypted; a relay can no longer inject forged extension headers this way.

- Fixed edge cases: extension headers that other readers could not decode are refused before they are sent (#2903), writing to a track after `end()` no longer makes it subscribable again, and timeline or chat writes no longer grow a record without limit (#2883), an MP4 whose edit list holds extreme values no longer crashes the parser (#2818), and an MP4 that lists no samples is rejected (#2892).

## 0.15.0

- Breaking: in `moq-wasm/recording`, the type `CompositeState` is renamed to `JobState`, and its state `composing` is now `running`. Replace the type name, and compare with `'running'` where you compared with `'composing'`.

- End-to-end encryption (MoQT Secure Objects, AES-128-GCM) on MoQT draft-18 sessions: create a `KeyRing` from `moq-wasm/media` with `KeyRing.withSendKey(keyId, key)` or `KeyRing.receiveOnly()` and pass it as `keys` to `createBroadcast`, `RemoteBroadcast`, `watchBroadcasts`, `LivePlayer`, `BroadcastCatalog`, or `MoqSession.subscribe*` / `fetch`. Pass the same `KeyRing` to a `BroadcastCatalog` shared with a `LivePlayer`. Rotate by calling `addKey` on every endpoint before `setSendKey` on the publisher, and register `onKeyRotationNeeded` for the 75% AEAD-limit signal.

- `BroadcastCatalogListener.onDecryptionError` and `RemoteBroadcastListener.onDecryptionError` report why an encrypted catalog cannot be decrypted (`CatalogDecryptionError`: `'missing-key'`, `'wrong-key'`, or `'not-encrypted'`), once per reason until a catalog decrypts or arrives in plaintext. Without keys, `BroadcastCatalog` and `RemoteBroadcast` drop encrypted catalog objects.

- `RoomRecording` includes a `transcript` job state; `composite` and `transcript` both use `JobState`.

## 0.14.0

- Breaking: `TrackWriter.write(payload, false, …)` right after `writeGroup` now drops the object and resolves to `undefined`, because `writeGroup` already ended that group with End of Group. Start a new group (`write(payload, true, …)` or another `writeGroup`) for the next object.

- `LivePlayer.playingAudioLevel()` and `SourceView.playingAudioLevel()` return the LOC Audio Level of the audio that is playing now, live or in review, so a meter follows the sound rather than its arrival. They return `undefined` while paused, when no audio plays, when the object carries no level, or more than 100 ms past the capture time of the object at that position. The level is the publisher's measurement and ignores the player's output volume. `onAudioLevel` is unchanged.

- Audio over datagrams: `addSource` takes `audioDelivery: 'stream' | 'datagram'` (default `'stream'`). `'datagram'` sends each audio object in a datagram of its own, so a lost packet is skipped instead of holding up the audio behind it; on a session that cannot send datagrams, the source stops at the first audio a subscriber takes and `onError` reports why. `LivePlayer` and `RemoteBroadcast` play such a track (catalog `io.skyway.research.moqt.datagram: true`) object by object: a missing object waits at most 20 ms for a reordered one, and a lost one is concealed like other gaps. Players before this version play no sound from such a track.

- `LivePlayer` treats a group the publisher ended with End of Group as closed, so reviewing the last group of an intermittent audio broadcast plays to its end and returns to live.

- Pause at live is consistent: `seek`, `skip`, a seekbar drag or `End` at the right end, `PlaybackGroup` seeks and skips, and an automatic return to live after an evicted review keep the player paused; only `goLive()` and the LIVE button resume playback. A right-end seekbar drag or `End` goes live even when the seekbar maximum has gone stale.

- Fixed `LivePlayer` live-edge tracking: a single far-future or stale capture timestamp is ignored, and a publisher clock step of more than 10 s lasting 5 s re-baselines the live edge, so rewind becomes available again instead of staying unavailable until a track switch.

- Fixed `skip(-N)` from live: it goes back N seconds from the live edge and stops at the oldest retained group; in silence after the newest group, it lands at the start of the newest closed group, so repeated skips keep moving back. `PlaybackGroup` applies the same rule.

- Fixed namespace subscriptions (`watchNamespaces`, `watchBroadcasts`) that were ended right after being accepted, or failed with `NAMESPACE_PREFIX_OVERLAP` on draft-14, when they were made while another subscription to the same prefix was timing out, being rejected or being unsubscribed (#2721, #2723).

## 0.13.0

- Breaking: `loadMoqt` is no longer exported from `moq-wasm`. Call `init(options)` instead; it loads the wasm module (pass `wasmUrl` to load it from another URL).

- Breaking: `MoqSession.mp4Broadcast` is removed from the published type declarations. Publish an MP4 with `mp4File.mp4Broadcast(session, namespace)`.

- Breaking: the `LogLevel` type exported from `moq-wasm/media` (the level passed to `onLog`) is renamed to `PlayerLogLevel`. Replace `import type { LogLevel } from 'moq-wasm/media'` with `import type { PlayerLogLevel } from 'moq-wasm/media'`; its values `'info' | 'warn' | 'error'` are unchanged. `LogLevel` from `moq-wasm` is unchanged.

- Fixed namespace subscriptions across a GOAWAY migration: when the new relay rejects the last carried subscription for a prefix, the subscription it accepted is withdrawn, and a draft-14 subscription sharing the prefix with another interest is no longer withdrawn with it (#2683).

## 0.12.0

- Breaking: `openRecording` takes the app ID of the recording before its ID: `openRecording(session, recorderUrl, appId, id, options)`, where `appId` is the first element of the recorded room's namespace. It posts to the recorder's `POST /apps/{appId}/recordings/{id}/publish`, so it needs a recorder with this change, and earlier SDK versions cannot replay from that recorder.

- Fixed a draft-18 bug where a namespace subscription ending during an in-flight NAMESPACE announcement could leave the namespace advertised and prevent a later PUBLISH_NAMESPACE_DONE from reaching the peer.

## 0.11.1

- `PlaybackGroup.addEvents(events)` and `PlaybackGroupState.range`: add the `RecordedEvent`s you read with `readRecordedEvents` to the group, and `range` spans the players' ranges and those events. Seeking and the end of playback follow it, so a replay reaches events before the first or after the last media, and a group of events alone plays and ends. Recordings now also replay a participant who published event timelines but no media (one who only chats): their namespace is announced with a catalog of the timelines alone, so `readRecordedEvents` reads them; give that namespace no `LivePlayer` and pass its events to `addEvents`.

- `openRecording` now rejects with `RecorderError` status 404 instead of 403 for a recording outside the token's scope, the same as an unknown recording.

- Fixed `LivePlayer` live edge jitter: the live edge is monotonic, ignores cached joining FETCH frames and late or out-of-order objects when estimating capture-to-arrival lag, and observed marks and media-timeline listed groups now expire at one 60 s capture-time horizon behind the live edge.

- Fixed `LivePlayer` review and seek around the replayable window: a live seek before the oldest retained group now reports rewind unavailable instead of jumping to an older group; a live seek at or past the live edge, or at or past the newest group start, returns to live (including after more than 60 s of publisher silence).

- Fixed live skip during audio-only silence: before any frame has been shown, skips measure from the live edge (wall-clock capture time) rather than the newest group; skips clamp at the oldest retained group; and a standalone player's `seek`/`skip` that lands at live keeps it paused (`goLive()` and `PlaybackGroup` still resume playback). `PlayerControls` clamps a seekbar drag that ends before an advanced replayable start to the replayable start and keeps an aged-out review anchor on the seekbar.

- Receiving is sturdier: a subgroup stream whose object carries malformed Immutable Properties while its payload is still arriving no longer panics and keeps reporting the malformed track error, and a cancelled stream read resumes the same object (#2648, #2668).

## 0.11.0

- Breaking: `Mp4Index`, `Mp4SampleTable`, `Mp4VideoTrack` and `Mp4AudioTrack` are no longer exported from `moq-wasm/media`, and `MoqSession.mp4Broadcast` is internal. Open the file with `openMp4(file)` and call `mp4File.mp4Broadcast(session, namespace)` instead. `openMp4(file)` reads a progressive MP4 `Blob` through slices and returns an `Mp4File`: its track info, timing, per-sample payloads (video as Annex B), and `mp4Broadcast(session, namespace)` to publish it; `free()` releases the wasm index. MP4 files whose `moov` box uses a 64-bit or to-end-of-file size now open.

- `LocalBroadcast.eventTimeline(name)` writes the event timelines offered with `offerChat` or `eventTimelines`: `push(data)` appends a record `{ T, data }` (draft-ietf-moq-msf-02 §8.2), and `eventTimeline('chat').send(text)` appends a chat message. The SDK publishes the track with the offered `priority` and `retentionMs`, so you no longer build records or call `publishTrack` yourself:

  ```js
  const broadcast = await createBroadcast(session, namespace, {
    offerChat: true,
    eventTimelines: [{ name: 'reaction', eventType: 'io.example.reaction.v1' }]
  })
  await broadcast.eventTimeline('chat').send('hello')
  await broadcast.eventTimeline('reaction').push({ emoji: '👍' })
  ```

- `readRecordedEvents(catalog, participant)` reads every event timeline (chat, transcript and other `eventType`s) of a recording opened with `openRecording`, as `RecordedEvent`s timed in microseconds from the recording start (`atMicros`). Pass the `BroadcastCatalog` you give `LivePlayer.start` so the catalog is subscribed once. `PlaybackGroup.shownEvents(events)` returns the events up to the playback position and each speaker's latest caption, and `BroadcastCatalogListener.onClosed` is called when the `BroadcastCatalog` is closed:

  ```js
  const catalog = new BroadcastCatalog(session, namespace)
  await player.start(session, namespace, catalog)
  const events = await readRecordedEvents(catalog, participant)
  const { events: shown, captions } = group.shownEvents(events)
  ```

- `encodeChatPayload` and `decodeChatPayload` in `moq-wasm/media` write and read the payload of a broadcast's `chat` track; `decodeChatPayload` also reads plain-text and the older JSON payloads. `eventKindOf(eventType)` tells chat and transcript event types apart.

- `parseEventTimelineObject` and the `EventRecord` type in `moq-wasm/media` parse MSF event timeline objects (draft-ietf-moq-msf-02 §8.2). Malformed input yields no records, and entries that are not JSON objects or whose indexes have the wrong type are dropped.

- `listRecordings(recorder, namespacePrefix)` and the recording state types (`Recorder`, `RoomRecording`, `RoomRecordingState`, `RecordingLayout`, `RecordingFormat`, `CompositeState`) are in `moq-wasm/recording`. A failed listing rejects with a `RecorderError` that carries the HTTP status. `OpenRecordingOptions.token` and `Recorder.token` take the same `RecordingToken` (a string, or a function returning one or a promise of one), so one token source serves both listing and playback.

- `LiveStats.videoFramesPerSecond` reports the video frames per second the player presented over the last second, covering both video element and canvas pictures, and is `undefined` while no video is shown.

- Fixed:
  - calling `setForward`, `setPriority`, or `endBeforeGroup` concurrently on the same subscription could widen End Group, after which the publisher closed the session with PROTOCOL_VIOLATION (#2635);
  - dropping the last session handle, or opening a watch or publishing a track after `close()`, left `nextSubscriber`, namespace and track watches, or demand-change waits pending forever; they now end (#2628);
  - on draft-14, when a GOAWAY moved the session to another relay before the old relay answered `announce`, the call waited 10 s and failed as a timeout and the new relay then received the namespace's withdrawal; it now fails at once as a closed session and the namespace stays announced (#2578);
  - `MoqSubscription.events()` reported a reset before earlier objects from the same subgroup during `subscribeGroupStart` fallback to a Joining FETCH (#2569);
  - a source added with `cmaf: true` lost the last video frame of its `_cmaf` tracks when the video configuration changed, the video or the source was removed, or the broadcast closed (#2568);
  - a stale device capture could replace a newer selection or stop; it is now discarded (#2612).

## 0.10.1

- Fixed when the session moves to another relay after a GOAWAY, as when a relay restarts:
  - video and audio published from Chromium stopping for good, for every track of the source, when the old relay stopped one of its streams; publishing now resumes at the next group (#2546);
  - `watchBroadcasts` and `watchNamespaces` removing a broadcast that is still live on the new relay, so a participant disappeared until they joined again (#2540).

## 0.10.0

- Breaking: on draft-18, a session can hold one subscription to a track. A second `subscribe`, `subscribeCurrentGroup` or `subscribeGroupStart` to a track the session already subscribes to waits up to 1 s for the first to end, and the relay then refuses it with `DUPLICATE_SUBSCRIPTION` instead of accepting it. The call rejects with a `RequestError` whose `reasonPhrase` is `duplicate subscription` (`errorCode` is `0n`, because draft-14 has no code for it). The relay enforces this, so it starts when the relay is updated, also for pages on earlier SDK versions. draft-14 sessions are unchanged.
  - Two `LivePlayer`s on one session can no longer play the same broadcast, because the second one's subscriptions are refused. Open a session for the second player:

    ```js
    // before
    await first.start(session, namespace)
    await second.start(session, namespace)

    // after
    await first.start(session, namespace)
    const secondSession = await MoqSession.connect(url, { token })
    await second.start(secondSession, namespace)
    ```

  - Passing one `BroadcastCatalog` to both players (`player.start(session, namespace, catalog)`) shares the catalog subscription only; the second player's video and audio are still refused.
  - The same holds for two `<moq-player>` elements given the same `session`, and for subscribing to one track twice yourself: close the first subscription before you subscribe again, or use another session.
  - Players of different tracks share a session as before, such as the sources of a `RemoteBroadcast`.
  - On both drafts, a `subscribe` to a track the relay already sends the session by PUBLISH is refused as well, instead of delivering every object twice.

- Breaking: iterating a `MoqSubscription` (`for await`, `events()`, `groups()`) or a `MoqNamespaceWatch` throws a `SessionClosedError` when the session ends for any reason other than your own `close()` of the subscription, the watch or the session; before, the loop ended silently. Everything that had arrived is delivered first, and `closeInfo` is the `CloseInfo` that `session.closed` resolves to. PUBLISH_DONE and your own closes still end the loop normally, and `subscription.done` still resolves to `undefined` when the session ends. Catch the error to tell a lost session from a normal end:

  ```js
  try {
    for await (const object of subscription) render(object)
  } catch (error) {
    if (!(error instanceof SessionClosedError)) throw error
    showDisconnected(error.closeInfo)
  }
  ```

- Breaking: `PublishDone.code` (from `subscription.done`) is the name of the PUBLISH_DONE code, a `PublishDoneCode` such as `'TRACK_ENDED'`, instead of a draft-14 number, and is the same on draft-14 and draft-18. Compare against the names: `done.code === 'TRACK_ENDED'` instead of `done.code === 2n`.

- Breaking: `new Mp4Index(moov, fileSize)` takes the size of the file as its second argument and rejects samples that end past it; pass `file.size`. It also rejects malformed sample tables, and `Mp4Index.annexBVideoSample` malformed AVCC NAL lengths, with an `Error` instead of panicking.

- Breaking: `MoqSession.publishTrack` rejects when a track is registered again with another `retentionMs` than the first time, instead of silently keeping the first. `EventTimelineOffer` (`createBroadcast`'s `eventTimelines`) takes `retentionMs` (60000 by default; `0` keeps only the newest object): give it the `retentionMs` you pass to `publishTrack` for that timeline.

- Breaking: in `moq-wasm/media`, `StreamKind` is renamed to `DeliveryKind`, `Playhead.trackAlias` to `Playhead.deliveryId`, and `LivePlayerState.delivery.liveVideoAlias` / `liveAudioAlias` to `liveVideoDeliveryId` / `liveAudioDeliveryId`. Update imports and property accesses.

- Breaking: logs write track namespaces and track names in the draft-18 §1.5 text form: fields joined by `-`, and bytes outside `[A-Za-z0-9_]` as `.xx` (`room/alice` is logged as `room-alice`). Update saved log searches on `track_namespace` and `track_name`.

- Breaking: on draft-14 sessions, End of Group datagrams follow draft-14 §10.3.1, without the extra `0x01` byte after the Group ID. A relay or an SDK on an earlier version cannot read them, so upgrade both ends together. draft-18 sessions are unaffected.

- Noise suppression: `addSource(name, { audioProcessor })` runs the source's audio through an `AudioProcessor` before it is encoded, and `LocalSource.setAudioProcessor(processor)` switches it during a call without capturing the microphone again (`undefined` publishes the microphone as captured). An `AudioProcessor` takes the captured track and resolves with `{ track, close }`, so any noise suppression library can be wrapped. `source.stream` keeps the captured audio.
  - `rnnoise` (`moq-wasm/media`) is a built-in `AudioProcessor` that suppresses steady background noise with RNNoise in an `AudioWorklet` at 48 kHz, 10 ms behind the input. It does not remove other voices. Its 400 KB wasm is fetched at the first call.

- `audioVideoSync: 'independent'` (`LivePlayer.setAudioVideoSync`, and the new `LivePlayerOptions.audioVideoSync`) shows live LOC video as soon as it is decoded instead of on the audio clock, for games and remote control. Audio keeps its own buffer: `setBufferPolicy`, `setCatchUp` and `setLateSamples` then apply to audio only, and `LiveStats.syncOffsetMs` reports how far the sound trails.

- `LivePlayer.setDeliveryTimeout(ms)` changes the DELIVERY TIMEOUT of one player while it plays, such as a longer one for a screen share than for the cameras of the same `RemoteBroadcast` (`view.player.setDeliveryTimeout(8_000)`); `null` sends none. It subscribes the selected video and audio again, so the picture restarts from the start of a group and a review goes back to live. The media timeline and tracks added with `addAudioTrack` keep their timeout.

- `LivePlayer.stepFrame(direction)` steps a LOC review one video frame forward (`1`) or back (`-1`) from the frame on screen, crossing into the neighboring group at a group's end. It does nothing for CMAF or in a `PlaybackGroup`.

- `PlayerStatus` (`catalogStatus`, `playbackStatus` and `rewindStatus` of `LivePlayerState`) carries a `key` and the values its `text` is made of, for a page that words the status in its own language: for example `{ key: 'playing', trackName }`, `{ key: 'rewound', behindSeconds, syncOffsetMs }` or `{ key: 'tracksLoaded', source, videoTracks, audioTracks }`. `PlayerStatusDetail` lists every key. `text` and `state` are unchanged.

- A still shared screen (`getDisplayMedia`) or canvas (`captureStream`) no longer shows buffering on players. The publisher sends its last frame again once a second while the source produces none and lists `io.skyway.research.moqt.stillFrameRepeat` (ms) on its video tracks in the catalog (`MediaCatalogTrack.stillFrameRepeat`), and `LivePlayer` waits three repeats (3 s) before it counts such video as stalled. `LocalSource.stats()` reports an `encodedFramesPerSecond` of about 1 for a still source. Cameras are not repeated and still show buffering when their frames stop. Players before 0.10.0 flash buffering once a second on such a still source.

- Waiting for a publisher:
  - `MoqSubscribeOptions.rendezvousTimeoutMs` (`subscribe`, `subscribeCurrentGroup`, `subscribeGroupStart`) has the relay hold the SUBSCRIBE until the track's publisher appears (draft-18 `RENDEZVOUS_TIMEOUT`, capped by the relay) and reject it with `RequestErrorCode.Timeout` if none does. Without it, or on draft-14, a track without a publisher is still rejected at once with `TrackDoesNotExist`.
  - `LivePlayer` and `PhoneCall` use it (10 s) for the catalog and the call state, so these are subscribed when the publisher appears instead of at the next retry.
  - `LivePlayer.start` with explicit `LiveTracks` waits for the publisher and subscribes once the tracks appear, instead of stopping after a `TRACK_DOES_NOT_EXIST` refusal. When one kind plays and the other is absent, only the absent kind is retried.

- Stream resets:
  - `MoqSubscription.events()` yields each object as `{ kind: 'object', object }` and each subgroup stream the publisher reset as `{ kind: 'reset', groupId, code }`.
  - A `MoqGroup` whose stream is reset, and a `MoqFetch` whose response stream is reset, throw a `StreamResetError` with the `StreamResetCode` (`'CANCELLED'`, `'DELIVERY_TIMEOUT'`, …).
  - `LivePlayer` asks the publisher for a new group when a live video group is reset with a code other than `CANCELLED` (for instance when the relay loses it upstream), instead of waiting for the next keyframe.

- A `token` function passed to `MoqSession.connect` is also called during a session, before its JWT expires, and the SDK hands the later token to the relay, so the session stays connected across the expiry. The function must return a token of the same app that expires later than the current one. Tokens that are not JWTs with an `appId` claim connect as before, without the refresh.

- Ending what you publish:
  - `LocalBroadcast.close()` ends the catalog track with PUBLISH_DONE and withdraws the namespace (PUBLISH_NAMESPACE_DONE, draft-ietf-moq-msf-02 §11.4), also when a source fails to close, so `watchBroadcasts` on other sessions removes the broadcast while the publisher's session stays open.
  - `MediaBroadcast` (from `MoqSession.broadcast()`) has `close()`: it sends the media its sources still queue, ends their tracks and the catalog with PUBLISH_DONE, and withdraws the namespace. Pushes to its sources fail from the call on.
  - `TrackWriter.end()` ends every subscription to the track with PUBLISH_DONE (Track Ended). `PhoneCall` ends its `control` track this way after `hangUp`, when the call ends, and when `join` fails.
  - Closing a source stops the camera and microphone the SDK captured even when its encoder fails to close.

- `MoqSession.transportStats()` returns `rttMs`, the connection's smoothed RTT in milliseconds over WebTransport, when the browser's `WebTransport.getStats()` reports it; older browsers and the first call omit it.

- `LivePlayerOptions.audioContext` also plays rewound (review) LOC audio and `PlaybackGroup` playback, so their sound follows the page's `setSinkId`. Pausing a review no longer suspends that context. `PlaybackGroup.add` throws when the player was given another `audioContext` than a player already in the group.

- The SDK's wasm is less than half its former size: 2.0 MB instead of 4.9 MB, and a third less over the wire (gzip 0.82 MB instead of 1.21 MB).

- The package declares the MIT license and includes `LICENSE` and `THIRD_PARTY_NOTICES.md`, which lists the license of every crate built into its wasm files.

- A namespace element may contain `/`: it is sent and received as one element. Before, it reached the relay as several elements, and a namespace such as `['anon', 'directory/filename']` announced by another implementation was reported as three.

- `watchNamespaces([])` watches every namespace on draft-18 sessions instead of failing; draft-14 sessions still reject an empty prefix.

- A request that fails because the session closed names the relay's close reason and code in its error message, such as `the session closed before the response arrived: authorization token expired (code 24)`.

- Streams that wait for the relay's stream credit open in priority order (Subscriber Priority, then Publisher Priority) instead of in the order they happened to be polled.

- A fractional, negative, `NaN` or out-of-range `priority` (0–255), `deliveryTimeoutMs` (1–4294967295), `rendezvousTimeoutMs` or `newGroupAfter` (0–4294967295) passed to `subscribe`, `subscribeCurrentGroup`, `subscribeGroupStart`, `publishTrack`, `MoqSubscription.setPriority` or `createBroadcast`'s event timelines rejects with a `RangeError` instead of being wrapped silently.

- Fixed in `LivePlayer` and `PlaybackGroup`:
  - a seek in LOC playback starting up to 250 ms past the requested position in long keyframe groups; the frame at the position is shown as soon as it is decoded, and the players of a `PlaybackGroup` start together once each shows its frame;
  - a review skipping the sound of groups whose camera was off (or that the played rendition lacks), stopping the seek bar before such groups, and not moving its playhead while it plays a stretch without video;
  - a broadcast played without video not seeking, skipping or replaying; its audio groups are now the seek targets;
  - a review skipping a group on every FETCH stream failure; only a cache eviction skips it now, and other failures fail the review as a refused FETCH does;
  - live LOC video without audio keeping a buffer above `targetBufferMs`; `setCatchUp` now applies to it as with audio (`'skip'` drops the excess at once, `'speed-up'` plays faster until it is gone);
  - the first chunk of a `LivePlayer.addAudioTrack` track that arrives within the audio output latency playing late; it is dropped and counted in `droppedLate` like later chunks;
  - media timeline, video or audio SUBSCRIBEs still being sent after `stop()` or `dispose()`, which could delay disposal and `watchBroadcasts`'s `onRemove`; `LivePlayer.state.started` turns `false` as soon as either is called;
  - a `stop()` followed by a `start` with other `LiveTracks`, while the first run was still subscribing, letting the stopped run apply its tracks to the new one.

- Fixed in `RemoteBroadcast` and `<moq-player>`:
  - `onSourceRemove` waiting for the source's player to finish disposing; it now runs as soon as the source leaves `sources`, and always before the `onSourceAdd` of a returning source of the same name;
  - a rendition such as `camera_low` being reported as a source of its own (added, then removed) when the catalog lists it before its source's video and audio;
  - `<moq-player>` reconnecting when it is moved to another parent within one task, and not resuming when `src`, `namespace` or `token` is set to the same value after its session ended.

- Fixed when publishing:
  - a track the relay unsubscribed from staying off the new connection after a reconnect or a GOAWAY until the page was reloaded;
  - a relay that had unsubscribed from the PUBLISH of `video`, `audio` or the media timeline being refused its later SUBSCRIBE with `TRACK_DOES_NOT_EXIST`, so its viewers received none of those tracks until the publisher reconnected;
  - renditions and audio tracks stalling after a source timestamp rewinds;
  - the periodic catalog resend of a `LocalBroadcast` stopping for the rest of the session after the relay refused one resend;
  - on draft-18, closing a broadcast or a track whose PUBLISH the relay had not answered yet ending the whole session with "request stream ended before its response";
  - the catalog listing an `audio` track that is never written, for an `Mp4Broadcast` of a file without audio and for a source whose audio track has another name;
  - `Mp4Broadcast.pushVideo()` and `pushAudio()` reporting the cause of a publishing failure only once; later calls report it too.

- Namespace watches: watching a prefix again right after closing its `MoqNamespaceWatch` is no longer refused with `NAMESPACE_PREFIX_OVERLAP` on draft-18, and a watch read slower than the relay announces yields one event per changed namespace with its latest state instead of queueing every event without limit.

- GOAWAY migration, protocol limits and malformed input: a session that follows a GOAWAY keeps retrying the new relay while the old connection lasts and reconnects when the relay closes the old connection, instead of ending (#2278); it no longer drops or cuts short a group delivered on the previous connection, or mixes up subscriptions after its 256th connection or with request IDs and track aliases at or above 2^56 (#2413, #2482); a session stays open when the relay sends a track namespace or track name that is not UTF-8, and `MoqNamespaceWatch` skips such a namespace (#2419); up to 1,000 concurrent bidirectional streams are allowed over WebSocket, as over WebTransport (#2402); a PUBLISH the relay never answers no longer blocks ending other tracks (#2154); Prior Group ID Gap is no longer sent for an existing group after a group's stream failed to open (#2252); requests with IDs near 2^64 are answered and a subgroup ID of 2^64 − 1 is no longer taken for a datagram (#2401, #2407); and reading a `MoqSubscription` with `groups()` while an object read is waiting, or the reverse, rejects at once (#2337).

## 0.9.0

- Breaking: a live seek bar now spans only the window the relay can replay, and its left end shows how far that window reaches behind live; the time since the broadcast started is no longer shown while live. `LivePlayer.elapsedMsAt` returns `undefined` while live, and `SeekAxis.broadcastStartSeconds` is set only for a broadcast that is not live. To label a live position, use how far it is behind `SeekAxis.liveEdgeSeconds`.

- Breaking: the chat track's `eventType` is now `io.skyway.research.moqt.chat.v1` (was `com.skyway.chat.v1`). Accept both names to read the chat of publishers on 0.8.0 and earlier.

- Breaking: `parseCatalog`, `new Mp4Index`, `Mp4Index.video()` and `Mp4Index.annexBVideoSample` throw an `Error` instead of a string, and `parseCatalog` throws for a catalog without a `tracks` array (draft-ietf-moq-msf-02 §5.1.4). `LivePlayer` and `RemoteBroadcast` ignore such a catalog and keep their current tracks.

- `<moq-player>`, a custom element in `moq-wasm/element`, plays a broadcast: `<moq-player src="…" namespace="room/alice" controls>`.
  - It connects while it is in the page, reconnects when `src`, `namespace` or `token` change, and closes its session when removed. `token` is an attribute, or a property holding a function that returns a fresh token.
  - Set its `session` property to play on a session the page opened (it never closes that session), `tracks` to choose the tracks, and the `packaging` attribute (`loc` or `cmaf`).
  - `player` returns its `LivePlayer`; it fires `statechange` and `liveframe`, and `error` when connecting fails.
  - Import `moq-wasm/media/player.css`, and with `controls` also `moq-wasm/media/controls.css`.

- `PlayerControls.dispose()` removes the controls from their container and stops listening to the page's keys.

- `LivePlayer.setAudioVideoSync('video-ahead')` presents live LOC video without waiting for the audio output, so the sound follows the picture by the output latency plus 20 ms. It is for games and remote control, where the picture has to answer the input. `'synced'`, the default, presents a frame as its sound is heard. `AudioVideoSync` is exported from `moq-wasm/media`.

- `LivePlayerOptions.callbacks` and each of `onStateChange`, `onLiveFrame` and `onLog` are optional: `new LivePlayer({ container })` is enough. Code that calls the members of a `LivePlayerCallbacks` value itself now needs `?.`.

- `PhoneCall` (`moq-wasm/media`) joins a phone call that the SIP gateway placed or answered for the page's app server: `PhoneCall.join(session, { call, local, audio })` publishes the microphone and plays the phone, `listen` reports `dialing`, `ringing`, `answered` and `ended` with the reason, `sendDtmf` sends DTMF digits, and `hangUp` ends the call.

- Bots in a room:
  - `botNamespace(room, botType)` returns `[...room, 'bots', botType]`, and `botTypeOf(room, namespace)` returns `<type>` for exactly that namespace, otherwise `undefined`.
  - `WatchBroadcastsOptions.onBotChange(botType, present)` reports bots announced and withdrawn under the watched prefix, independently of `filter` and playback. Follow bots on this watch instead of a second `watchNamespaces`, which a relay rejects with `NAMESPACE_PREFIX_OVERLAP`.
  - `subscribeTranscript(session, room, onRecords)` follows the transcriber's `transcript` track and calls `onRecords` with every `TranscriptRecord` (`{ startedAtMs, speaker, text, live }`) each time they change. It rejects with `RequestError` while the transcriber is absent; the returned `TranscriptSubscription` has `done` and `close()`.

  ```js
  import { botTypeOf, subscribeTranscript, watchBroadcasts } from 'moq-wasm/media'

  const room = ['app-id', 'room-1']
  let transcript

  const watch = await watchBroadcasts(session, room, {
    filter: (namespace) => botTypeOf(room, namespace) === undefined,
    onBotChange: (botType, present) => {
      if (botType !== 'transcriber') return
      transcript?.then((subscription) => subscription.close()).catch(() => {})
      transcript = present ? subscribeTranscript(session, room, renderTranscript) : undefined
      transcript?.catch(console.error)
    },
    onAdd: (broadcast) => addParticipant(broadcast),
    onRemove: (broadcast) => removeParticipant(broadcast)
  })
  ```

- `createBroadcast` takes `eventTimelines`: each `{ name, eventType, priority }` is listed in the catalog as a JSON event timeline; write it with `session.publishTrack`, passing the same `priority`.

- `AudioPublishStats` (from `LocalSource.stats()`) has `input`: the `AudioData` the encoder read per second, the latest sample rate and channel count, and the minimum and mean-power levels over the last second, in dBov. With `init({ telemetry })`, each source that publishes audio sends them as the `client.publisher.audio_*` metrics, and a source logs `mute`, `unmute` and `ended` of its audio track.

- With `init({ telemetry })`, a failed `MoqSession.connect` sends a `session connect failed` warning with the error of each transport tried or the server's rejection of the SETUP, and a wasm module that fails to load (such as a stale cached page after a redeploy) sends a `wasm module failed to load` error.

- CMAF tracks published with `cmaf: true` carry the same clock as their LOC tracks (the capture time in Unix microseconds), and the media timeline lists that time as its presentation time (draft-ietf-moq-msf-02 §7.1.1). Players before 0.9.0 show a wrong elapsed time for such broadcasts.

- A callback or listener the page passes to `moq-wasm/media` that throws no longer breaks the SDK: the exception is reported with `reportError` and the SDK carries on as if the callback had returned. `watchBroadcasts` also keeps watching when creating or disposing of a `RemoteBroadcast` fails, calls `filter` on announcements only (a withdrawn played namespace is always removed), and calls nothing after `BroadcastWatch.close()`.

- `LivePlayer.setBufferPolicy`: while audio plays, a `maximumMs` below what the audio output needs is raised to it, so the sound no longer drops out and the picture no longer stutters from 10 s into playback.

- `MoqSession.connect` rejects when the relay accepts the connection but sends no SERVER_SETUP within 30 s, instead of waiting forever.

- `session.publishTrack` with `datagram: true` accepts a track registered again on the same session and keeps sending it in datagrams; without `datagram`, it rejects for a track that has sent objects in datagrams.

- A track published with `retentionMs` no longer serves to FETCH, or keeps in memory, objects older than `retentionMs` when it has not been written to since.

- A SUBSCRIBE to a track a broadcast removed (such as when its camera track ends) is refused with `TRACK_DOES_NOT_EXIST` until the track is published again.

- A source's renditions no longer grow memory without bound while the relay does not take their objects: beyond about 300 queued frames, rendition frames are dropped up to the next keyframe.

- Fixed:
  - a video muted and unmuted in quick succession sometimes never being published again;
  - a subscriber missing objects written while an earlier `TrackWriter.write` or `writeGroup` to the same track had not resolved;
  - a subscription's `done` not resolving when PUBLISH_DONE arrives right after SUBSCRIBE_OK;
  - on draft-18, `publish` failing with "request stream reset" when the peer accepted and at once unsubscribed;
  - an unhandled `InvalidStateError` when CMAF playback was closed during an append;
  - `Mp4Index` and `Mp4Broadcast` giving enormous sample times for MP4 files with negative composition offsets;
  - CMAF video samples overlapping or leaving a one-tick gap, and media publishing stopping when a video frame or keyframe repeated the previous timestamp.

- GOAWAY migration, protocol limits and malformed input: after a GOAWAY a subscription no longer drops or duplicates a group, and a session closed during the migration stays closed (#2073, #2074); a request with more than 32 namespace fields, an empty field on draft-18, or a Full Track Name over 4,096 bytes fails alone instead of closing the session (#1740, #1812); NEW_GROUP_REQUEST throttling and Prior Group ID Gap are sent correctly (#2071, #2072); and stream and draft-14 parsing edge cases are handled (#1707, #1738, #1791).

## 0.8.0

- Breaking: `LiveStats.receivedKbps` is now `{ video: number; audio: number }`, and `receivedAudioKbps` is removed:

  ```ts
  // before
  stats.receivedKbps
  stats.receivedAudioKbps
  // after
  stats.receivedKbps.video
  stats.receivedKbps.audio
  ```

## 0.7.0

- Breaking: catalogs are now draft-ietf-moq-msf-02. `parseCatalog` rejects a catalog whose `version` is not `draft-02`, or whose namespace, `depends` or required fields (§5.2.4.1) are invalid. Publishers and players must be updated together.

- Breaking: `MoqSession.subscribeGroupStart` takes `priority` and `deliveryTimeoutMs` in an options object instead of a positional `priority`:

  ```ts
  // before
  await session.subscribeGroupStart(ns, track, 60, 7)
  // after
  await session.subscribeGroupStart(ns, track, 60, { priority: 7 })
  ```

- Breaking: `Mp4Broadcast` is created on a session with
  `MoqSession.mp4Broadcast(namespace, index)` instead of
  `new Mp4Broadcast(url, namespace, index)`, so it publishes with the
  session's token and versions. It no longer has `close()`; close the session
  instead.

  ```ts
  // before
  const broadcast = new Mp4Broadcast(url, namespace, index)
  await broadcast.close()
  // after
  const session = await MoqSession.connect(url, { token })
  const broadcast = session.mp4Broadcast(namespace, index)
  session.close()
  ```

- The stats of every started `LivePlayer`, including the players of a
  `RemoteBroadcast`'s views, are sent with `init({ telemetry })` without any
  code in the page: each under the token of the player's session, so they
  land in that session's app instead of `anon`, with the player's namespace
  as `trackNamespace` and its source's video track name as `mediaSource`.
  Set `telemetry.playerStats: false` to stop them. A page that sends its
  players' stats through `telemetry.stats` should drop them there, or they
  are sent twice.

- Fixed a `LivePlayer` track keeping the old Forward State when playback paused or resumed forwarding while its SUBSCRIBE was in flight: it stayed silent after a resume, or kept delivering during a review.

- `moq-wasm/media` exports `SeekAxis`, `StatusState`, `CatalogTrackRole`, `LogLevel` and `ReviewFetchWindow`, the types `LivePlayer`, `PlayerStatus` and `extractCatalogTracks` refer to.

- Fixed a video rendition of `publish()` logging a warning for every frame after the session ended; it now stops at the first failure and reports it as the main video does.

- Fixed a source sometimes sending no video or audio to a subscriber when the relay asked for a track right after accepting its PUBLISH.

- `depends` of a parsed catalog track lists track names; a `renderGroup` number is resolved to the names of its tracks.

- The MSF catalog of a `MediaBroadcast` now lists a `bitrate` for every audio and video track and a `framerate` for every video track, estimated when the encoder does not set them (30 fps when the frame rate is not capped).

- A player subscribes its catalog at Subscriber Priority 0, its text tracks (the media timeline, captions, `addTextTrack`) at 16 and its audio (`addAudioTrack` included) at 32; the catalog, the text tracks and an `addAudioTrack` track were at 128, the selected audio at 0. The media timeline also takes the player's `deliveryTimeoutMs` and `groupOrder`. On a congested downlink the unsent streams of the catalog and the media timeline no longer keep a prioritized video from being sent. `setVideoPriority` of 32 or less now puts a video level with or ahead of the audio, 16 the text tracks, 0 the catalog.

- `MoqSession.subscribeCurrentGroup` takes the options of `subscribeGroupStart` (`priority`, `deliveryTimeoutMs`, `groupOrder`).

- On draft-18 sessions, `MoqSubscription.setForward`, `setPriority` and `endBeforeGroup` now resolve once the relay has applied the update, so objects published right after `setForward(true)` are delivered. They reject if the relay refuses the update, does not answer within 10 s, or the subscription ends first.

- `addSource` takes `cmaf: true` to also send the video and its renditions as
  CMAF in `<track>_cmaf`, which a `LivePlayer` plays after
  `setPackaging('cmaf')`. The audio stays LOC only, so CMAF playback is video
  only.

- `MoqSubscribeOptions`, `LivePlayerOptions` and `RemoteBroadcastOptions` take
  `groupOrder` (`'ascending'` by default): the Group Order a SUBSCRIBE
  carries. With `'descending'` a relay sends the newest group first when a
  congested link holds more than one, so live playback jumps ahead instead
  of falling behind.

- `LivePlayer.setVideoPriority` called while the first video SUBSCRIBE is still unanswered is no longer dropped: the track kept its previous Subscriber Priority until the next change.

- Added `deliveryTimeoutMs` to `MoqSubscribeOptions`, `LivePlayerOptions` and `RemoteBroadcastOptions`: the DELIVERY TIMEOUT a SUBSCRIBE carries. A relay that honours it gives up on an object that many milliseconds after receiving it and resets the stream of its group, so a congested downlink carries recent media instead of a growing backlog. A player applies it to its selected video and audio track, not to tracks added with `addAudioTrack`, and throws a `RangeError` unless it is an integer from 1 to 4294967295. Without it every object is delivered, as before.

- `buildMsfCatalogJson(tracks, initDataList?)` and its `MsfTrack` / `MsfInitData` types are exported from `moq-wasm/media`, for a page that publishes its own media tracks with `publishTrack` and needs an MSF catalog `LivePlayer` can read.

- A draft-14 server whose SERVER_SETUP carries a parameter that is not UTF-8 no longer crashes the page's wasm module.

- Fixed: after a GOAWAY, the SDK no longer subscribes on the new relay to a track whose publisher ended it with PUBLISH_DONE.

- Fixed: when the relay a GOAWAY names rejects a published track, the track now ends with an unsubscribe once the previous relay closes, instead of staying with no subscriber and failing every write.

- Fixed: a subscription moved by GOAWAY from a draft-14 relay to a draft-18 relay no longer fails as a malformed track when it receives a datagram after a subgroup stream.

- A session no longer queues an unlimited number of control messages while the application handles them slower than they arrive.

- `setVideo`, `setAudio` and `setVideoEncoding` called while a `setVideo(false)` or `setAudio(false)` is still pending now apply after it. Before, an encoding change started an encoder for the removed video, and a track set during the removal was dropped from `source.stream` and not encoded again after an unmute.

- An `addSource` still pending when `close()` is called now rejects with "the broadcast is closed" and stops the devices it captured, instead of resolving with a source that kept publishing on the closed broadcast.

- `session.publishTrack(namespace, track, { datagram: true })` sends each object of the track in its own datagram instead of on a subgroup stream: a lost object is not resent and never delays the next one. Keep an object under about 1 KB; one larger than the path allows is dropped. It rejects for a track already written to on streams.

- A FETCH response that arrives after its FETCH was cancelled, as when a
  viewer leaves right after it joins, no longer logs an error, and the
  response stream is stopped instead of being left open.

- A session now closes with PROTOCOL_VIOLATION when the peer sends a datagram or unidirectional stream of an unknown type, or a malformed one, as draft-14 and draft-18 require.

- The automatic quality of `LivePlayer` no longer waits about 13 s to step up when its container grows right after the video is subscribed, or when the catalog adds a rendition above the one playing.

- A live LOC video no longer freezes when the page moves the player's
  container to another element. The browser paused it, and it stayed paused
  until the next resubscribe.

- A seek right after `LivePlayer` switches video rendition no longer fails
  with `Decoding error.`. The player passed the rest of the group before the
  switch to the decoder.

- `parseCatalog` throws on a delta update; `RemoteBroadcast` ignores a catalog `parseCatalog` rejects, and `LivePlayer` reports a catalog error.

- Fixed: on a draft-14 session, a request whose control message is longer than
  65,535 bytes, for example one with a very long authorization token or track
  name, now fails instead of being sent with a truncated length, which broke
  the session.

- On draft-18 sessions, an object, a FETCH object or its properties declared longer than 16 MiB is refused, as on draft-14, instead of being buffered until all of it arrives.

- `addSource()` takes a `codec` per rendition, the source's `encoding.codec` by default, so a source can publish H.265 video with an H.264 rendition for viewers that cannot decode H.265. A rendition the browser cannot encode is reported through `onError` and left out of the catalog.

  ```ts
  await local.addSource('camera', {
    video: true,
    encoding: { codec: 'h265' },
    renditions: [{ name: 'avc', label: '720p', width: 1280, height: 720, bitrate: 2_000_000, codec: 'h264' }]
  })
  ```

- `LivePlayer` picks video only from the tracks the browser can decode, and of renditions with the same size in one switching set it keeps the one with the lowest bitrate. Players of 0.6.0 and earlier do not check the codec and may pick a rendition they cannot decode.

- `LivePlayer` switching to a rendition in another codec, such as from H.265 to H.264, now reconfigures its decoder at the rendition's first keyframe instead of decoding it with the previous codec.

- `LivePlayer.addAudioTrack(name, listener)` plays another live LOC audio
  track of the catalog next to the selected one, on the same clock. It
  starts silent; `onFirstScheduled(dueMs)` tells when it has caught up, and
  the returned `AddedAudioTrack` sets its volume and closes it.

- `LivePlayer.addTextTrack(name, listener)` delivers the objects of a text
  track, such as captions, when the live sound captured with them plays.

- `LivePlayer.setLateSamples('drop' | 'move-clock')` chooses what a sample
  that arrives after its time does, next to `setBufferPolicy` and
  `setCatchUp`.

- `LivePlayer.setVolume(volume, timeConstantSeconds)` takes the time
  constant the live sound approaches the volume with.

- `LivePlayer.stats()` adds `audioDroppedLateSamples`,
  `videoDroppedLateFrames`, `audioCaptureMicros` and `audioObjects`.

- `RemoteBroadcastOptions.keepLiveWhileReviewing` (also an option of
  `watchBroadcasts`) keeps the live subscriptions of every view's player
  forwarding behind a review, as `LivePlayerOptions.keepLiveWhileReviewing`
  does, so going live shows the live picture at once.

- `LivePlayer` asks for a new group once when it switches rendition, returns
  to live or loses its group, instead of repeating the request every 2.2
  seconds. Deploy a relay without the 2-second NEW_GROUP_REQUEST interval
  before upgrading the SDK: an older relay can hold the request back, and the
  picture then waits for the next keyframe.

- `MoqSession.subscribeGroupStart()` sends its joining FETCH after the
  SUBSCRIBE_OK instead of right behind the SUBSCRIBE, so it no longer sends a
  FETCH it then cancels. A join that reads the current group takes one more
  round trip.

- A published video starts a new group on a viewer's request
  (NEW_GROUP_REQUEST) only once its current group is 2 seconds old or holds
  60 objects. A request that arrives earlier is answered when the group
  reaches either.

- Stepping a paused review no longer waits for a FETCH each time:
  `LivePlayer` keeps each group a seek landed on, and the two groups ahead of
  the last move, until it goes live, the tracks change or it stops.

- `LivePlayer.state.seek.shownSeconds` is the capture time of the review
  frame on screen, and undefined while the frame of a seek is being fetched.

- Fixed: going live from a LOC review showed, for a moment, the frame the
  live picture held when it was paused.

- Fixed: a live LOC picture without sound waited 400 ms after a pause before
  it showed a frame again.

- When a source's publish queue overflows and drops video, the source is asked for a keyframe, so viewers get video back as soon as the queue drains instead of at the next periodic keyframe, up to 30 seconds later.

- `LivePlayer` asks the publisher for a new group (NEW_GROUP_REQUEST) when its video decoder fails or loses its reference frames, so the picture comes back without waiting for the next keyframe.

- `addSource` takes `encoding.codec: 'h265'` (Main Profile), or an `hvc1.*` / `hev1.*` codec string. H.265 needs a browser with a hardware encoder for it, such as Chrome on a Mac.

- `LivePlayer` plays an H.265 track where the browser has a hardware decoder for it; other browsers show no picture.

## 0.6.0

- Breaking: the video, each rendition and the audio of a source are encoded
  and sent only while a subscriber takes them, so `stats()` reports 0 for a
  track nobody watches. A track taken up again starts with a keyframe. Deploy
  a relay that turns on a track published in Forward State 0 before upgrading
  the SDK; with an older relay no video or audio is sent.

- Breaking: `MoqSubscription.endBeforeGroup(groupId)` no longer takes the
  Forward State, which the subscription now keeps. Drop the second argument:

  ```ts
  // before
  await subscription.endBeforeGroup(groupId, forward)
  // after
  await subscription.endBeforeGroup(groupId)
  ```

- `LivePlayer.setVideoPriority(priority)` sets the Subscriber Priority of the
  video a player receives: on a congested downlink the relay sends the video
  of a lower value first. It is an integer from 0 to 255, 128 by default; the
  audio stays at 0, ahead of every video. A `SourceView` sets it through
  `view.player`.

  ```ts
  remote.listen({
    onSourceAdd: (view) => {
      if (view.name === 'screen') view.player.setVideoPriority(64)
    }
  })
  ```

- `MoqSubscription.setPriority(priority)` changes the Subscriber Priority of
  a subscription, and `MoqSession.subscribeGroupStart()` takes one as its
  fourth argument.

- `addSource` takes `encoding.latencyMode` (`'realtime'` by default), which
  applies to the video and its renditions. `'quality'` can be set again, for
  example for text on a shared screen.

- `LivePlayerOptions.latencyTolerance` and `LivePlayer.setLatencyTolerance()`
  set how much the live video may fall behind before the automatic quality
  steps down: `'low'` (400 ms, the default), `'high'` (2 s), or milliseconds.
  A `SourceView` sets it through `view.player`.

  ```ts
  remote.listen({
    onSourceAdd: (view) => {
      if (view.name === 'screen') view.player.setLatencyTolerance('high')
    }
  })
  ```

- The `adaptive quality:` log names the reason of the switch (`height`,
  `raise`, `congested` or `calm`) with the picture height, lag and throughput
  it was decided on.

- The automatic quality no longer steps down while a picture stands still. A
  shared screen sends no frames while the screen does not change, and each
  pause dropped it to its lowest rendition, where it stayed until the screen
  kept moving for 10 s.

- A source with renditions keeps publishing when its video and audio start
  within a few frames of each other. Its video and audio could stop with
  `media publishing stopped: group ... precedes the next group ...` while the
  renditions kept flowing.
- `LivePlayer` logs at debug instead of warning that the catalog codec
  changed after the decoder started, when it switches to a rendition whose
  codec string differs only in its level, such as `avc1.64001E` and
  `avc1.64000B`.

- `LivePlayer` and `RemoteBroadcast` start a live broadcast with audio as soon
  as the audio output reports its latency. Playback waited 400 ms before it
  presented anything. A picture without audio, and a browser without
  `AudioContext.outputLatency`, still wait 400 ms.

- Under `Auto`, `LivePlayer` waits for its container to have a height before
  it subscribes to the video, and starts on the rendition that fits it. A
  player of a `RemoteBroadcast` source started on the top rendition and
  switched down about 80 ms later, so the first picture waited for a keyframe
  of the top rendition. A container that never gets a height, such as one the
  page never places, subscribes to no video.

## 0.5.0

- Breaking: `addSource()` takes the video's encoder settings in `encoding`,
  shared by the video and its renditions (`codec`,
  `keyframeIntervalSeconds`, `hardwareAcceleration`), and `main`, the track
  `<source>` (`width`, `height`, `bitrate`, `framerate`), instead of
  `videoEncoderConfig` and `keyframeIntervalFrames`. The keyframe interval is
  in seconds of the frames' timestamps instead of in captured frames.
  `LocalSource.setVideoEncoderConfig()` is
  `setVideoEncoding({ encoding, main })`. Other `VideoEncoderConfig` fields
  are no longer taken: the SDK always encodes with `latencyMode: 'realtime'`
  and `scalabilityMode: 'L1T1'`.

  ```ts
  // Before
  addSource('camera', {
    keyframeIntervalFrames: 60,
    videoEncoderConfig: { codec, width, height, bitrate, framerate: 30 }
  })
  // After
  addSource('camera', {
    encoding: { codec, keyframeIntervalSeconds: 2 },
    main: { width, height, bitrate, framerate: 30 }
  })
  ```

- `LivePlayer`'s automatic quality compares a rendition's height with the
  container's height in CSS pixels instead of device pixels, so a small tile
  on a high-density screen takes a lower rendition: a 215 px tall tile at a
  device pixel ratio of 2 takes 240p instead of 480p.
- `main.framerate` and the new `Rendition.framerate` cap the frames a track
  encodes; `videoEncoderConfig.framerate` was only the encoder's estimate.
  The encoder worker skips frames that come faster, except keyframes, so
  every rendition still starts its groups on the same frames. A rendition
  takes the main video's frame rate unless it sets its own. Without
  `framerate` every frame is encoded, as before.
- A rendition takes `scaleResolutionDownBy` in place of `width` and
  `height`: it divides the captured frame's size, as in WebRTC, so a page
  asks for a quarter of the camera without knowing its size. `addSource()`
  rejects a value below 1 with a `RangeError`.
- The catalog lists a video track's `framerate` only when `main.framerate`
  or the rendition's `framerate` caps it, at that value, instead of 30 for
  every track.
- `encoding.codec` takes a name, `'h264'`, `'vp8'`, `'vp9'` or `'av1'`, and
  the SDK picks the profile; a WebCodecs codec string still picks it
  yourself.
- `encoding.hardwareAcceleration` defaults to `'no-preference'` instead of
  `'prefer-hardware'`. Chrome tries only a hardware encoder for
  `'prefer-hardware'`, so on a machine without a hardware H.264 encoder the
  video failed to start with a `configError`.
- `LivePlayer`'s automatic quality follows a resized tile again as soon as
  the rendition it switched to plays, instead of up to 30 seconds later at
  the next group.

## 0.4.4

- `addSource()` encodes a keyframe every 30 seconds by default instead of
  every 60 frames, and encodes one when a subscriber asks for a new group
  (draft-18 NEW_GROUP_REQUEST). `LivePlayer` asks for one when it switches
  rendition or goes live, and when it joins a broadcast whose current group
  is 60 objects or longer. A viewer on 0.4.3 or older, or on a draft-14
  session, does not ask: set `keyframeIntervalFrames: 60` to keep the old
  interval while such viewers remain.
- `MoqSession.subscribeGroupStart()` subscribes from the first object of a
  group and asks the publisher for a new group when the current one is
  `newGroupAfter` objects or longer. `MoqSubscription.requestNewGroup()` asks
  for a new group on an open subscription.
- The SDK's logs that belong to a session (playback, publishing, encoders,
  session setup and close) reach the telemetry sink with that session's
  token.
- `LivePlayer` changes rendition automatically for a viewer that subscribed
  to a video before the catalog listed its renditions.

## 0.4.3

- `LivePlayer` no longer opens a live broadcast with audio about the audio
  output latency (around 190 ms in Chrome) later than its buffer target for
  the first 10 s. The audio held through the warm-up and due within the
  output latency was scheduled late and pushed the playout clock back.
- A `RemoteBroadcast` view that is told of several visibility changes at once,
  as on a busy page, follows the latest instead of the oldest, so a view on
  screen no longer keeps its video unsubscribed.

## 0.4.2

- `MoqSession.connect()` without `versions` offers draft-18, then draft-14,
  instead of draft-14 only, so a relay that accepts draft-18 is reached over
  it. Pass `versions: ['draft-14']` to stay on draft-14.
- `addSource()` raises the H.264 level of `videoEncoderConfig.codec` to the
  lowest one that holds the encoded size and frame rate. The default
  `avc1.640028` (level 4.0) holds at most 1920x1088 at 30 fps, so since 0.4.1
  a 1920x1200 or larger screen share failed to start with a `configError`.
- The `onError` of a video `configError` names the codec, size and frame
  rate the browser refused, and its error.

## 0.4.1

- `addSource()` encodes each frame at its own size unless `width` and
  `height` in `videoEncoderConfig` bound it, instead of at most 1280x720, so a
  screen share that sets only the bitrate and frame rate is no longer shrunk
  to 720p. A page that wants 720p sets `width` and `height`.
- A new video encoder encodes one frame and drops it before sending live
  frames. Chrome on macOS takes seconds to make the first encoder ready, and
  the frames captured meanwhile were sent together seconds late, so the
  receiver froze on the first frame and widened its buffer to the delay.
- `watchBroadcasts()` and `MoqSession.watchNamespaces()` over draft-18 ask the
  relay for the namespaces only, not for PUBLISH of their tracks, which the
  session refused.
- `init({ telemetry: { stats } })` sends the player stats it returns with each
  report, as `TelemetryStatsSample`s, and `telemetry.url` may be a function
  called at each send. `reportLog()` hands a page's own log to `onLog` and
  `telemetry`.

## 0.4.0

- Breaking: `createBroadcast()` replaces `publish()`, which is removed with
  `Publication`, `PublishOptions` and `SourcePublication`. It announces a
  namespace, and `addSource(name, input)` publishes each source, a camera
  included, in the tracks `name`, `name_audio` and `name_<rendition>`, where
  `publish()` named the first source's tracks `video` and `audio`. A source
  takes devices the SDK captures, the page's tracks, a stream or the screen;
  `LocalSource` switches or releases a device, mutes it, shows the published
  tracks as `stream` and reports encoder `stats()`.
- `watchBroadcasts()` plays every broadcast under a prefix but the session's
  own, as a `RemoteBroadcast`: one catalog subscription and one view per source
  the catalog lists, with an element the SDK owns, its `state`, volume and
  stats. A view subscribes its video only while its element is on screen.
- `RemoteBroadcastOptions.audioContext`, which `watchBroadcasts` passes on,
  plays every view's live sound through the page's `AudioContext`.
- A player limited to a source plays the alternates of its audio too, such as
  translated audio.
- `MoqSession.transportStats()` returns the bytes the session has sent and
  received over all its connections (`sentBytes`, `receivedBytes`), so a page
  can show its send and receive rate next to `encodedKbps`. Over WebTransport
  the SDK counts them itself; they are the bytes the browser accepted, with
  no round-trip time or loss.
- `stats()` on each source returns the video and audio that source's
  encoders output over the last second
  (`encodedKbps`, `encodedFramesPerSecond`), the encoded video `frameSize`
  and that of each rendition, and, since it was published, the frames
  dropped before encoding and the encoder failures.
- `LivePlayer` plays a broadcast with audio and no video, such as a member
  who joined with the camera off: `LiveTracks.video` is optional, the playback
  status names the audio track, and the PUBLISH_DONE of the audio takes the
  tracks given to `start` back to waiting for the publisher, as that of the
  video does. A player whose video `setVideoEnabled(false)` turned off
  behaves alike. `start` rejects given tracks that list neither. Rewind and
  VOD still need a video track.
- `LivePlayerOptions.audioContext` plays the live LOC sound through the page's
  `AudioContext` instead of one per player, so players on a page share one
  output stream and the page picks the speaker with `setSinkId` on it. The
  player never suspends or closes it. Review and CMAF sound do not play
  through it.
- `LivePlayer.dispose()` stops the player and releases its decoder workers,
  audio contexts and pictures, so a page that creates a player per broadcast
  it shows does not keep them after the broadcast leaves.
- `LivePlayer.setVideoEnabled(false)` unsubscribes the live video and leaves
  the audio playing, so a page that hides the picture lets the publisher stop
  sending it; `setVideoEnabled(true)` subscribes it again from its current
  group.
- `BroadcastCatalog` subscribes the catalog of one broadcast once for every
  reader on the session, and `LivePlayer.start(session, namespace, catalog)`
  listens to it instead of subscribing the catalog itself. Players that play
  sources of one broadcast (`LivePlayerOptions.source`) share one, as
  draft-ietf-moq-transport-14 §9.7 forbids a second subscription to the same
  track on one session; the page can listen to it as well.
- `addSource()` passes every field of `videoEncoderConfig` to the encoder and
  fills the unset ones with the package's defaults, so `latencyMode: 'quality'`
  now reaches the encoder instead of always `'realtime'`. Renditions take the
  same fields, with their own size and bitrate.
- `videoEncoderConfig` and `setVideoEncoderConfig` take a
  `Partial<VideoEncoderConfig>`, so a page may set only the bitrate and frame
  rate. `width` and `height` (1280x720 by default) bound the encoded size: a
  frame smaller than them is encoded at its own size instead of scaled up.
- `init()` can be called more than once, as React's StrictMode does: a later
  call returns the first call's promise and ignores its own options, instead
  of rejecting with "the log sink is already set". A call after the first
  one rejected starts again.
- `init({ telemetry: { redact } })` rewrites the fields of each log and span
  before they are sent, so a page can mask or drop a `track_namespace` that
  holds a user id.
- `MoqSubscription.close()`, `MoqNamespaceWatch.close()` and
  `Announcement.close()` resolve instead of rejecting with "connection lost"
  when the session has already ended.
- `LivePlayer`'s live playout buffer has no minimum by default: it is as long
  as the arrival spread plus the audio output latency, instead of at least
  200 ms. A page that wants a floor sets `minimumMs` with `setBufferPolicy`.

## 0.3.0

- `MoqSession.connect(url, { versions })` offers the MoQT drafts `versions`
  names (`MoqVersion`: `'draft-14'`, `'draft-18'`), most preferred first;
  without it only draft-14 is offered, as before.
- `MediaCatalogTrack` carries `eventType`, which names the records of an event
  timeline track (draft-ietf-moq-msf-01 §5.2.5), so a page can tell a chat
  from a transcript.
- `MediaCatalogTrack` carries `namespace`, set when a track is published
  under another namespace than its catalog's (draft-ietf-moq-msf-01 §5.2.2),
  and `LivePlayer` subscribes to the track there. It also carries `lang`.
- The catalog `publish()` sends gives its `version` as the string
  `"draft-01"` (draft-ietf-moq-msf-01 §5.1.1) instead of the number `1`.
- `init({ onSpan })` receives the wasm module's closed spans as `SpanRecord`s,
  and a `LogRecord` logged inside one carries its `traceId` and `spanId`.
- `RequestError.reasonPhrase` holds the reason phrase of the rejection.
- `publish()` reports through `onError` an encoder worker that fails to load
  or throws, and reports a failure whose `String()` equals the previous one
  only once.
- `moq-wasm/recording`: `openRecording(session, recorderUrl, id, { token })`
  asks the recorder to replay a finished recording and holds the answer of
  `POST /recordings/{id}/publish`, which keeps the replay running, until
  `close()` or until the session closes. `Recording.prefix` is the namespace
  prefix of the replay's broadcasts, and `Recording.startedAtMs` the Unix time
  in milliseconds the recording started, from which the replay's LOC
  Timestamps count as media time. Every `renew_after_seconds` it opens a new
  answer and closes the previous one a minute later, and it replaces an answer
  that ends on its own; `Recording.closed` gives the error when it could not.
  A refused request rejects with a `RecorderError` carrying the HTTP `status`.
  `token` is a string or an async function called before each request.
- `PlaybackGroup` plays several `LivePlayer`s at one position, a LOC
  Timestamp (the capture time live, media time in a recording), on one clock
  and one AudioContext: `add`, `remove`, `play`,
  `pause`, `seek`, `skip`, `goLive` and `state` (`mode`, `positionMicros`,
  `paused`, `ended`). While live every player plays at its own live edge;
  rewinding and VOD align them. A player whose range does not cover the
  position fetches nothing and reports `LivePlayerState.inRange` false. A
  player's own `seek`, `skip`, `goLive` and `setPaused` act on its group while
  it is in one.
- `LivePlayer` plays a broadcast none of whose catalog tracks is live
  (`isLive: false`), such as a recorder replay, as VOD: it subscribes to no
  media track, reads the media timeline with a joining FETCH, plays from the
  timeline's first group through FETCH, and pauses at the end.
  `LivePlayerState.isLive` and `LivePlayerState.ended` say so; the seek axis
  ends `trackDuration` after the timeline's first record, `goLive` does
  nothing, `PlayerControls` hides `LIVE`, and resuming after the end plays
  from the start. `MediaCatalogTrack` carries `isLive` and `trackDuration`.
- `init({ telemetry: { url, page } })` sends the wasm module's logs (at
  `logLevel` or above) and spans to the observability server at `url` every
  10 s and when the page is hidden, each session's under its token. The page's
  own logs are not sent.
- `onLog` (and `telemetry`) also receives the logs of the SDK's TypeScript,
  including its encoder and decoder workers and what `LivePlayer` and
  `PlayerControls` hand their `onLog`, with a `moq-wasm::…` `target` and no
  token. The console messages they replace now read
  `[<target>] <message> <field>=<value>…`.
- `LivePlayer` subscribes to audio with subscriber priority 0 and to video
  with 128, so a relay short of downlink bandwidth sends the audio first.
- `LivePlayerCallbacks.onAudioLevel` receives the LOC Audio Level of each
  live audio object that carries one, and `moq-wasm/media` exports its type
  `AudioLevel`, so a page can tell who is speaking.
- `LivePlayer` under automatic quality plays no rendition taller than its
  `container` needs: it watches the container's height in device pixels and
  starts on, steps down to or raises to the first rendition at least that tall.
- `init({ onLog, onSpan })` calls both with the token of the record's
  `MoqSession` as a second argument (the provider's newest), and `undefined`
  for a record of no session or of a session without a token, so a page can
  send each session's telemetry under its own token.
- `LivePlayer` starts its video subscription with a joining FETCH, from the
  first object of the group the largest object is in, so a picture shows as
  soon as playback starts even when its publisher sends no new group, such as
  a still screen share. A switch between renditions still waits for the next
  group.

## 0.2.0

- `LiveStats.arrivalDelayMs` gives the median delay from capture to arrival
  of the live audio and video over the last 10 s; their difference tells
  which kind lags the other and by how much.
- `publish()` stamps each encoder's chunks from the capture time of its first
  frame instead of from when the encoder started; until now a camera whose
  first frame came seconds after the encoder started had its video stamped
  that much early, and receivers played audio that much late.
- The audio `publish()` sends keeps its capture timestamps after a gap in the
  microphone's timestamps; until now each one was off by the gap from then on.
- `moq-wasm`: `init({ wasmUrl, onLog, logLevel })` loads the wasm module and
  hands its logs to `onLog` as `LogRecord`s at `logLevel` (default `'warn'`)
  or above.
- `moq-wasm/media` exports the types `LivePlayer` takes and returns
  (`BufferPolicy`, `CatchUp`, `LivePictureKind`, `LiveStats`,
  `DeliveryObserver`, `Playhead`, `StreamKind`), `formatLiveStats`, and
  `monotonicUnixMicros`, the clock of the capture timestamps.
- `publish()` accepts a SUBSCRIBE for the `video` and `audio` of the stream it
  is given before their first frame; `MediaBroadcast.declareTracks` does the
  same for any track.
- `LivePlayerOptions.source` plays one source of a broadcast, named by its
  video and audio tracks (`LiveSource`), such as a shared screen next to a
  camera; its audio keeps playing while its video is absent.
- `LiveStats.videoDroppedFrames` and `LiveStats.videoLateFrames` count,
  since playback started, the video frames never shown and the frames shown
  more than a frame period late; they replace `videoDrops`, which gave both
  in one string.

## 0.1.0

- `moq-wasm`: `MoqSession` connects to a relay over WebTransport, falling back
  to WebSocket when WebTransport does not connect, and sends SUBSCRIBE, FETCH, TRACK_STATUS,
  SUBSCRIBE_NAMESPACE and PUBLISH_NAMESPACE (draft-ietf-moq-transport-14).
  `publishTrack` returns a `TrackWriter` that numbers, caches and sends objects
  and answers the track's requests.
- `moq-wasm/media`: `publish()` sends a `MediaStream` as an MSF broadcast with
  LOC tracks; `LivePlayer` and `PlayerControls` play one back. Chrome, Edge and
  Safari. This entry point may change in any minor version.

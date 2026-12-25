# Live Player Architecture

## Status
Implemented. Update alongside any change to layering, module boundaries, public API, or invariants.

## Scope
`LivePlayer` is the MoQT browser player (`sdk/js/src/media/player`, used by `examples/browser`). It follows an MSF catalog, plays live video/audio (LOC or CMAF), rewinds into the relay's FETCH cache (DVR review), and plays non-live broadcasts (`isLive: false`, e.g., recorder replays) as VOD via FETCH alone.

**Jump to:** [Layering](#layering) · [Public API](#public-api-l1) · [Modules](#modules-l1) · [Conventions & Invariants](#stream-conventions--invariants) · [Playback](#playback-behaviour) · [Consumers](#consumers--test-ids)

## Layering

```mermaid
flowchart TB
    L3["L3 Page (live-viewer, onvif, meeting, ...)<br/>forms, MP4 publisher, PTZ, StreamMonitor, charts"] -->|"public API & callbacks"| L2["L2 Controls (sdk/js/src/media/controls)<br/>PlayerControls: seek bar, play/pause, LIVE, volume, speed, quality, fullscreen"]
    L3 -->|"public API & callbacks"| L1["L1 LivePlayer (sdk/js/src/media/player)<br/>catalog, subscriptions, live pipelines, seek timeline, review, PlaybackGroup"]
    L2 -->|"commands & LivePlayer.state"| L1
    L1 --> L0["L0 Transport & Codecs (MoqSession, decoder workers, MseSink)"]
```

### Layer Rules
- **DOM boundary (L1)**: Creates only hidden/pooled picture elements at the front of `container` (styled by `livePlayer.css`), leaving page overlays on top; never reads forms or writes status text.
- **Session ownership**: L1 never connects or closes sessions; `start` accepts a connected `MoqSession` so pages share one session across players/publishers. GOAWAY and reconnect stay in `moqt::Session` ([`moqt/session-migration.md`](../moqt/session-migration.md)).
- **MoQT handles**: Uses `MoqSubscription` (`groups()` for media, object-by-object for text), `MoqFetch` (review windows), `trackStatus` (live edge), and `subscribeCurrentGroup` (catalog). Keys `DeliveryObserver` with player-local IDs (hiding wire aliases/request IDs).
- **Stateless controls (L2)**: `PlayerControls` renders `LivePlayer.state` on `onStateChange`, keeping only transient UI gesture state (drag, pointer idle). Appends `playerControls.css` after pictures/overlays; global arrow keys assume one `PlayerControls` per page.
- **Dependency direction**: SDK imports nothing from `examples/`; diagnostics (`StreamMonitor`) stay in L3 via `DeliveryObserver`.

## Public API (L1)

### `LivePlayer` & `LocLive`
```ts
type LivePlayerOptions = {
  container: HTMLElement
  callbacks?: LivePlayerCallbacks // onStateChange?, onLiveFrame?, onLog?, onAudioLevel?
  deliveryObserver?: DeliveryObserver
  livePicture?: LivePictureKind
  keepLiveWhileReviewing?: boolean
  deliveryTimeoutMs?: number | null   // default 2000; null disables
  groupOrder?: 'ascending' | 'descending'
  keyframesOnly?: boolean
  source?: LiveSource
  audioContext?: AudioContext
  latencyTolerance?: LatencyTolerance
}

class LivePlayer {
  start(session: MoqSession, namespace: string[], tracks?: LiveTracks | BroadcastCatalog): Promise<void>
  stop(): Promise<void>
  dispose(): Promise<void>
  selectVideoTrack(name: string): Promise<void>
  selectAudioTrack(name: string): Promise<void>
  setAdaptiveVideo(enabled: boolean): void
  setLatencyTolerance(tolerance: LatencyTolerance): void
  setDeliveryTimeout(deliveryTimeoutMs: number | null): Promise<void>  // resubscribes selected video/audio
  setKeyframesOnly(enabled: boolean): Promise<void>  // resubscribes the video
  addAudioTrack(name: string, listener?: AddedAudioTrackListener): Promise<AddedAudioTrack>
  addTextTrack(name: string, listener: AddedTextTrackListener): Promise<AddedTextTrack>
  setVideoEnabled(enabled: boolean): Promise<void>
  setVideoPriority(priority: number): void
  setPackaging(packaging: Packaging): Promise<void>
  seek(captureMicros: number): void
  skip(seconds: number): void
  stepFrame(direction: 1 | -1): void
  goLive(): void
  setPaused(paused: boolean): void
  setVolume(volume: number, timeConstantSeconds?: number): void
  setPlaybackRate(rate: number): void
  setBufferPolicy(policy: BufferPolicy): void
  setCatchUp(catchUp: CatchUp): void
  setLateSamples(lateSamples: LateSamples): void
  setAudioVideoSync(audioVideoSync: AudioVideoSync): void
  readonly state: LivePlayerState
  stats(): LivePlayerStats
  playingAudioLevel(): AudioLevel | undefined
  elapsedMsAt(captureMicros: number): number | undefined
}
```

**`start(..., tracks)` forms:** omitted (creates/closes own catalog subscription); `LiveTracks` `{ video?, audio? }` (skips catalog); `BroadcastCatalog` (shared across players on the same session per draft-18 §5.1, left open on `stop`).

- **Lifecycle**: `start`/`stop` preserve user settings (packaging, volume, buffer policy, catch-up). Call `dispose` when discarding a per-broadcast player to close decoder workers, `AudioContext`s, and picture elements.
- **`LocLive`**: Standalone live LOC pipeline (`configureTrack`, `push`, `setBufferPolicy`, `reset`, `dispose`, `stats`, exposing `playout` and `picture`) for pages managing their own subscriptions.
- **`PlaybackGroup`**: Coordinates multiple players on one capture-time position (`add`, `remove`, `play`, `pause`, `seek`, `skip`, `goLive`, `state: { mode, positionMicros, paused, ended }`).
- **State & stats**: `LivePlayerState` exposes tracks, selection, `mode` (`live`/`review`), `isLive`, `ended`, `inRange`, `paused`, `stalled`, playback rate, statuses (`catalogStatus`, `mediaTimelineStatus`, `playbackStatus`, `rewindStatus`), seek range, and observer aliases. `LivePlayerStats` = `LiveStats` (frame size, viewer delay, buffer/target, output latency, arrival spread, bitrates, A/V offset, audio breaks, video drops/late, shed) + object count.

## Modules (L1)

Each player creates 2 decoder workers.

### Core, Catalog & Subscriptions
| Module | Responsibility |
| --- | --- |
| `livePlayer` | Facade: owns modules/state, dispatches commands, branches by packaging |
| `trackContext`, `deliveryObserver` | Request context and delivery telemetry hook |
| `broadcastCatalog`, `textTrack` | Shared catalog (SUBSCRIBE + FETCH, newest group wins, 2 s retry on absent publisher) and whole-object text tracks |
| `trackSubscriptions`, `trackPriority` | Per-kind subscriptions, ordered Forward updates, retire hand-over; Subscriber Priorities: catalog `0`, text `16`, audio `32`, video `128` |
| `playableVideoTracks` | Filters browser-decodable video tracks; picks lowest bitrate per resolution within an `altGroup` |

### Live Playback & Adaptive Switching
| Module | Responsibility |
| --- | --- |
| `locLive`, `cmafLive` | Live LOC (workers + `LivePlayout` + picture sink + pre-decode hold) and live CMAF (`MseSink`, waits for group start on reopen) |
| `adaptiveBitrate`, `renditionSplice`, `videoSwitcher` | ABR ladder over `altGroup` and gapless live LOC rendition switching |
| `addedTrack`, `addedAudioTrack`, `audioLane`, `addedTextTrack` | Secondary audio/text tracks synced to `LivePlayout` clock (e.g., live translation & captions) |
| `pictureStage`, `pictureElements`, `stallWatch` | Single visible picture, first-frame handover, MSE element pool, auto-resume after DOM move, 500 ms stall spinner |

### Timeline, Review (DVR) & Multi-Player Sync
| Module | Responsibility |
| --- | --- |
| `seekTimeline`, `rewind`, `audioGroups`, `arrivalLag`, `streamConventions` | Combines `GroupTimeline`, `MediaTimeline`, and `AudioGroups` across the 60 s cache TTL; the monotonic live edge follows the wall clock through silence while observed and listed groups age out at one horizon |
| `reviewSession`, `reviewFetch`, `reviewGroupStore` | Per-seek bounded FETCH windows, closed-group waits, TRACK_STATUS live edge, eviction recovery, shared single-group cache |
| `locReview`, `cmafReview`, `reviewClock` | Review playback via `ReviewPlayout` or review `MseSink` on a capture-time clock |
| `playbackGroup`, `groupMember` | Multi-player position alignment, range gating, and shared commands |

## Stream Conventions & Invariants

### Publisher Conventions
| Convention | `ingest-gateway` / MP4 publisher | ONVIF bridge |
| --- | --- | --- |
| Shared wall-clock LOC capture timestamps | Yes | Yes |
| CMAF sibling `<track>_cmaf` | `ingest-gateway` only | No |
| MSF media timeline track per source | Yes | Yes (per camera profile) |
| Audio groups aligned to video keyframe IDs | Yes | **No** (rotates every 2 s with own IDs) |
| Codec present in initial catalog | Yes | Added once stream starts |
| Relay cache TTL 60 s; join group may lack keyframe | Yes | Yes |

When audio groups are unaligned (not covered by the media timeline and starts diverge > 500 ms from video group IDs), `AudioGroups` fetches closed audio groups covering the window's capture span (deduplicating overlap across 2 s groups).

### Invariants

**Subscriptions & review**
- **Single active review**: Only one review runs at a time; a new seek, `goLive`, live video track change, or `stop` cancels the prior review (single-group FETCHes populating `reviewGroupStore` may finish).
- **VOD is FETCH-only**: Non-live broadcasts open no media `SUBSCRIBE` and send no `TRACK_STATUS`.
- **Closed-group review boundary**: A review FETCH never reaches into the open live-edge group, since such a FETCH does not end until the publisher closes that group. A group whose live subscription delivered an End of Group status object is closed even while it is the newest; it becomes reviewable and the live seek boundary moves to the live edge.
- **Ordered Forward updates**: `SUBSCRIBE_UPDATE` Forward toggles apply strictly in issue order.
- **Immediate `PUBLISH_DONE` drop**: Drops ended subscriptions immediately rather than reading late objects during `moqt`'s draft-18 §10.11 grace period. A recording's media timeline waits for its standalone FETCH first, since PUBLISH_DONE does not end that request.

**Recovery, rendering & sync**
- **Publisher return detection**: Catalog end (or video end for `LiveTracks`) clears tracks and retries `SUBSCRIBE` every 2 s (relays answer `TRACK_DOES_NOT_EXIST` when no live publisher exists). Given tracks refused with `TRACK_DOES_NOT_EXIST` wait for the publisher the same way: all requested kinds absent clears tracks, while a partly present broadcast keeps the playing kind subscribed and retries only the absent kind.
- **No blank frames**: A replacement picture is shown only after presenting its first frame.
- **`PlaybackGroup` authority**: Members review strictly on the group clock and delegate `seek`/`skip`/`goLive`/`setPaused` to the group.
- **Worker/main split**: Pre-decode hold and superseded-group drops stay in the video worker; playout budgeting stays on the main thread.

## Playback Behaviour

### Live vs. Review (DVR) & VOD Flow

```mermaid
stateDiagram-v2
    [*] --> Live: start() with isLive=true
    [*] --> VOD: start() with isLive=false (FETCH-only)
    Live --> Review: seek() / skip() (live SUBs → Forward 0 unless keepLiveWhileReviewing)
    Review --> Live: goLive() / CMAF fast-forward catches live edge (Forward 1 + NEW_GROUP_REQUEST)
    Review --> Review: seek() / skip() / next 5-group FETCH window
    VOD --> Ended: last frame due (state.ended = true)
    Ended --> VOD: play() (restarts from group 0) / seek()
```

### Review (Rewind) & Eviction

**Fetching & live edge**
- **Windowing**: First window fetches only the target closed keyframe group (reused from `reviewGroupStore` if cached), decoding pre-target frames unpaced; subsequent windows fetch up to 5 groups ahead. While paused, prefetches 2 adjacent groups in the step direction into `reviewGroupStore`.
- **Live-edge tracking**: Sets live video/audio `SUBSCRIBE` to Forward `0` (unless `keepLiveWhileReviewing` is enabled or relay lacks `TRACK_STATUS`) and polls `TRACK_STATUS` every 500 ms to advance the live edge. The live edge is the capture clock at the current wall time adjusted by the fastest observed capture-to-arrival lag of live objects (cached joining FETCH frames and media-time objects are excluded; late or out-of-order objects do not lower it) and does not move backwards as jitter varies, so it advances through silence while no groups arrive. A single timestamp outlier is ignored; a shift more than 10 s from the minimum lag that lasts 5 s re-baselines the lag and live edge, moves the live edge with the new clock and drops marks ahead of it, so a publisher clock step recovers. `goLive()` restores Forward `1` and sends `NEW_GROUP_REQUEST` (starts new group if open group ≥ 2 s or ≥ 60 objects; otherwise waits up to 1 GOP).
- **Replayable window**: Observed marks and groups listed by the media timeline share one capture-time horizon 60 s behind the live edge, matching the relay cache TTL; listed groups aged out are pruned permanently. `SeekAxis` reports only this retained window: `liveEdgeSeconds` advances with the wall clock through silence while `replayableSeconds` can shrink to 0. A live seek at or past the live edge, or at or past the start of the newest open group, goes live (a newest group ended by End of Group is reviewable until the live edge); a live seek before the oldest retained group is unavailable. A live skip back goes back from the live edge and stops at the oldest retained group; when the target is past the newest group's start and no live object has arrived past it (silence after an idle newest group), it lands at the newest closed group's start so the last buffered audio plays and repeated skips keep moving back, while a skip inside the data an active open newest group has received keeps normal skip semantics. VOD still clamps a position before its first group to the first group.
- **Catching up to live**: A review that plays all closed groups while the newest group ended (no open group) waits for the last window to finish, then returns to live by itself; while the newest group is open it waits for its End of Group.
- **Eviction recovery**: FETCH failing with `INTERNAL_ERROR`, `TIMEOUT`, `INVALID_RANGE`, `NO_OBJECTS`, `UNKNOWN_STATUS_IN_RANGE`, reset `INTERNAL_ERROR`, empty response, or missing first object drops the failed group from the timeline and resumes from the next group in the timeline (or returns to live). Other errors display and hold position.

**Audio, pausing & speed**
- **Review audio**: Waits until the audio track advances past the group (audio trails video slightly in interleaved streams) to avoid MSE holes. LOC decodes slightly ahead on `ReviewClock`; CMAF appends by `tfdt`.
- **Seeking while paused**: Shows and holds the frame at the new position with audio suspended (enables 1 s monitoring scrubs; frame-by-frame stepping not implemented). A seek or skip keeps the pause, including a seekbar drag to the live edge and a `PlaybackGroup` seek or skip that goes live; an explicit `goLive()` or the LIVE button resumes.
- **Playback speed**: `0.5x`–`2x` (with `preservesPitch`) enabled in CMAF review only; > 1x auto-returns to live upon reaching the live edge and resets to `1x`.

### VOD (`isLive: false`)
- Reads the media timeline with `SUBSCRIBE` and a standalone FETCH (all groups closed, including newest); plays from group 0 via review FETCH windows without `TRACK_STATUS` or media `SUBSCRIBE`. A timeline that cannot be received (SUBSCRIBE or FETCH failure, a track without content, a malformed document or one without a playable group, or a catalog without one) is reported in `state.mediaTimelineStatus`; stopping and starting the player tries again, and `PlaybackGroup` no longer waits for its range.
- Seek bar spans timeline start to `trackDuration` (§5.2.36); `goLive` is a no-op and `LIVE` button is hidden; finishing sets `state.ended` (resuming restarts from group 0).

### Playback Group (`PlaybackGroup`)
- Aligns players **only during review/VOD** using one shared `ReviewClock` + `AudioContext` (drifted by the first scheduled sound; late chunks on other players drop). Live players run independently at their own live edges.
- Checks every 250 ms whether the group position falls inside each player's replayable/VOD range: out-of-range players hold (`state.inRange = false`, Forward `0`, no FETCH) until reached. A live player's range ends at its live seek boundary (the newest group start, or the live edge with no group) so the group goes live there rather than fetching an open group. CMAF players align at seek time but pace on their own media element clock.
- `add`/`remove` work dynamically; adding a VOD player (or receiving its first timeline) starts the group at the earliest known start. A seek or skip keeps the group pause, including when it goes live; an explicit `goLive()` resumes. All VOD players finishing pauses the group and sets `state.ended`; a player whose media timeline failed (`rangeFailed`) is ignored for that check, while one still loading keeps the group from ending.

### Catalog, Packaging, Rendition Switch & ABR
- **Catalog**: Subscribed + joining FETCH of `SUBSCRIBE_OK`'s largest group (skipped if no content exists). Newest group wins regardless of arrival order; redefining a track reconfigures its decoder. Invalid/missing `initRef` logs a warning. Tracks specifying `namespace` (§5.2.2) subscribe under that namespace (e.g., `live-translate`).
- **Packaging**: Gear menu switches `LOC` (WebCodecs → `MediaStream`/canvas) ↔ `CMAF` (`_cmaf` → pooled `<video>` `MseSink`, seek axis from media timeline).
- **Gapless LOC rendition switch (`videoSwitcher`, `renditionSplice`)**: Subscribes incoming `altGroup` track (`NextGroupStart`), splices at the group after outgoing's newest started group (keeping timeline intact), and sends `SUBSCRIBE_UPDATE` (`endBeforeGroup`) to outgoing (waiting for `PUBLISH_DONE`; falls back to `UNSUBSCRIBE` on send error or overrun). Unaligned group IDs (> 1 apart), non-`altGroup`, CMAF, or review switches hard-resubscribe.

**Automatic quality (`AdaptiveBitrate`, live LOC only)**
- Runs over `altGroup` tracks with bitrates, capped at the smallest rendition ≥ container height in CSS pixels (waits for non-zero container height under `Auto`).
- Steps down when 1 s min capture-to-arrival lag exceeds baseline min lag by > `latencyTolerance` (400 ms default, 2 s `'high'`; ignores idle gaps and 3 s post-switch settling) to highest rendition ≤ 80% of 2 s throughput.
- Trials step-up after 10 s calm; failing within 20 s doubles cooldown up to 120 s (halved per calm minute).

### Keyframes only (live LOC thumbnails)
`keyframesOnly` / `setKeyframesOnly` receive Object 0 of each video group through a draft-23 §3.3.2 Range Filter; audio and review FETCHes are unfiltered.
- **Subscribed again, not updated**: turning the filter off with `updateRangeFilters` mid-group would deliver frames whose references were left out, so the video is subscribed again (from a group start when full).
- **No new group**: the video joins with `subscribeCurrentGroup`, and Forward resume, a cut group and a rendition switch send no `NEW_GROUP_REQUEST`, so a thumbnail never makes the publisher encode a keyframe. A rendition switch resubscribes instead of splicing.
- **Sparse frames**: automatic quality does not run (one keyframe a group says nothing about the path), and `stalled` stays off (the group length is unknown). The starting rendition still follows the container height. `maxArrivalGapMs.video` is the group length, and `viewerDelayMs` without audio is reported only for 1 s after each frame.
- **Failure**: without filters the video SUBSCRIBE fails with `NOT_SUPPORTED` and no full video replaces it.
- **One subscription per track**: a session cannot subscribe to a track twice, so a thumbnail and a full view of one track need one player that switches, or two sessions.
- CMAF is refused both ways; VOD (FETCH only) ignores the option.

### Audio / Video Synchronisation (LOC)
- **Adaptive jitter buffer**: Target = audio and video capture-to-arrival jitter over last 10 s (peak-to-peak, or 95th percentile via `arrivalQuantile` in meeting) + `AudioContext` output latency + 20 ms concealment margin, clamped to `[Min buffer, Max buffer]`. When the audio track is sent in datagrams (`datagram: true`), video arrivals are still recorded for the arrival-delay stat but do not shape the target while audio plays, so video delayed by QUIC retransmission neither raises the target nor holds the sound back; a late frame is shown at now without moving the clock. Video arrivals pace the buffer when `lateSamples: 'drop'` and again once no audio plays. While audio plays, a `Max buffer` too small for it gives way to the least the output plays without running out: how far the fastest audio arrives behind the fastest sample + output latency + 20 ms + one audio chunk (a lower target makes every chunk miss its time, so the sound is concealed and shed in turns).
- **Warm-up & master clock**: Holds samples until `AudioContext` reports output latency (up to 400 ms without audio), then anchors on the newest sample. Audio is clock master (chunks append contiguously at a write head; write-head drift steers the clock; secondary `addAudioTrack` lanes follow without steering). Video holds frames until due. Audio-only playouts that can catch up open with at least a 150 ms arrival spread to cover early jitter, and shed that excess by speeding up once the jitter buffer has settled.
- **Video ahead (`setAudioVideoSync('video-ahead')`, default `'synced'`)**: For games and remote control. A frame's time is the clock's minus what the audio is scheduled ahead of being heard (output latency + 20 ms), so the picture waits for the arrival spread only and the sound follows it by that lead. The lead holds while no audio plays, and waiting frames move with it when it changes (setting, or the output reporting its latency as audio joins).
- **Decoder worker ordering**: Both workers tag outputs with input chunk capture timestamps (surviving gaps/loops). Audio worker reorders interleaved groups (releasing 50 ms before due, or 100 ms unanchored); video worker immediately jumps to any newer group's keyframe and drops older partial groups.
- **Playing audio level (`playingAudioLevel()`, `SourceView.playingAudioLevel()`)**: Returns the LOC Audio Level (draft-ietf-moq-loc-04 §2.3.3.2) of the audio object at the current playout position, live (`LocLive` audio objects) or in review (`ReviewFrame.audioLevel` from fetched objects), for a volume meter that follows the sound rather than the arrival (`onAudioLevel` is unchanged). Each playout keeps levels by capture time, including objects without a level, over one 60 s relay retention window; it returns `undefined` when paused, when no audio plays, when the object has no level, or when the position is more than 100 ms past the capture time of the object it falls in. The level is what the publisher measured: the player's output volume does not change it.

**Concealment & catch-up** (within 20 ms of underrun: NetEq expand repeating last pitch period, fading out over 300 ms; after 10 s settle, shrinks excess buffer):
- **`Skip (trim + crossfade)`** (default): Drops excess chunks and crossfades at best waveform match within 10 ms.
- **`Speed up (WSOLA)`**: 10% pitch-preserving speedup when > 20 ms over (falls back to skip > 400 ms over).
- **`Off`**: Never shrinks; `lateSamples: 'drop'` discards late samples for fixed-delay use cases.

### Controls, Seek Bar & MP4 Publisher
- **Controls**: Auto-hide overlay (and cursor in fullscreen); 500 ms stall spinner; play/pause (pausing review freezes; resuming live re-anchors/jumps to edge); volume slider; `LIVE` status/return button; fullscreen.
- **Seek bar & elapsed time**: Spans replayable 60 s window (`Home` oldest, `End` live/VOD end); dragging to or pressing `End` at the right end is a seek to live even when the frozen seekbar max is behind a newer group's boundary and keeps the pause, while the LIVE button resumes. Thumb stays at seek anchor while fill/readouts step 1 s at a time to avoid burst jitter. Live broadcasts have no elapsed-from-start (`elapsedMsAt` = `undefined`); VOD shows `position / broadcast` from MSF media timeline.
- **MP4 publisher (`Mp4Broadcast`)**: Streams local H.264 + AAC/MP3 files opened with `moq-wasm/media`'s `openMp4` (`mp4::parse_atom_header` through wasm interprets ordinary, 64-bit and end-of-file atom sizes with bounds checks; `Mp4File` owns the `mediapack::mp4::Mp4Index` and reads samples through `Blob.slice`) on its own session, pacing in decode order + reorder delay, with WebCodecs local preview (`viewer delay`), `Publish Streams` ledger, and 60 s FETCH cache.

## Consumers & Test IDs
Test IDs: `live-viewer-*` (page), `live-player-*` (player & controls).

| Consumer | Integration |
| --- | --- |
| `examples/live-viewer` | `LivePlayer`, `PlayerControls`, diagnostics (`StreamMonitor`, delivery grid, `PlaybackCharts`), `Mp4Broadcast` |
| `examples/onvif` | `<moq-player controls>` (`moq-wasm/element`) sharing session with PTZ commands |
| `examples/meeting` | Per-member camera + screen-share `LivePlayer`s sharing `BroadcastCatalog`; video enabled only on stage; disposed on leave |
| `examples/media/subscriber` | `<moq-player>` with explicit `LiveTracks` |
| `examples/remote-monitoring` | `watchBroadcasts` + `RemoteBroadcast` with `keepLiveWhileReviewing`, stage/strip reparenting, pause-and-step review |
| `examples/live-translate/viewer` | Fixed-delay (`catchUp: 'off'`, `lateSamples: 'drop'`), `addAudioTrack` crossfade on `onFirstScheduled`, `addTextTrack` captions |

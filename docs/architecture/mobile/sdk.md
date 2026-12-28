# Design: the iOS and Android SDKs (`mobile`)

## Status
Accepted (2026-12-28)

## Scope
Swift and Kotlin SDKs that watch, publish and hold calls over MoQT. The Flutter plugin is not built yet, but every public API here must be usable from one ("Flutter" below).

Supported: iOS 16+, Android 10+ (`minSdk` 29, the first version with a platform Opus encoder). Media: LOC H.264 and Opus.

## Decision

The protocol, the player's decisions and the audio buffer are Rust, shared by both platforms. Capture, codecs, audio devices and drawing are Swift and Kotlin.

```mermaid
flowchart TB
    flutter["Flutter plugin (later)"] -.-> swift & kotlin
    swift["Swift SDK (sdk/swift)<br/>AVFoundation, VideoToolbox"]
    kotlin["Kotlin SDK (sdk/kotlin)<br/>CameraX, MediaCodec, AudioTrack"]
    swift & kotlin -->|"UniFFI bindings"| ffi["mobile (sdk/mobile)<br/>sessions, broadcasts, PlayerEngine"]
    ffi --> playout["playout (crates/playout)<br/>jitter buffer, A/V clock, audio buffer, bitrate choice"]
    ffi --> rust["moq-wasm (sdk/rust)"]
    rust --> moqt["moqt, broadcast, msf, mediapack"]
```

| Path | Owns | Must not |
| --- | --- | --- |
| `crates/playout` | When a sample plays, whether it is dropped, which rendition to take | Do I/O, spawn, or read a clock: time is an argument |
| `sdk/mobile` | UniFFI types, subscriptions, catalog following, rendition switching | Decode, encode or draw |
| `sdk/swift`, `sdk/kotlin` | Capture, encode, decode, audio session, drawing, lifecycle | Decide timing, buffering or bitrate |

### Rejected: bindings only, one player per platform
Each platform would own its jitter buffer, clock and bitrate choice. The FFI is thinner, but the hardest logic is written and debugged twice, and a third time for any later platform.

### Rejected: Dart on Rust directly
`uniffi-dart` is experimental, and capture, codecs and textures need native code anyway.

### Not changed: the browser player
It stays in TypeScript. `crates/playout` starts from its constants and tests, but pulls audio instead of scheduling it.

## `playout`

```rust
/// The publisher's clock: the LOC Timestamp, in microseconds.
pub struct CaptureTime(i64);
/// The viewer's monotonic clock, in microseconds.
pub struct LocalTime(i64);

pub enum MediaKind { Audio, Video }
pub struct BufferPolicy { pub minimum: Duration, pub maximum: Duration }
/// Interleaved f32 PCM. `silent` marks the source silent from this capture
/// time until the next chunk (Opus DTX).
pub struct AudioChunk {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
    pub channels: u16,
    pub silent: bool,
}
pub struct AudioFormat { pub sample_rate: u32, pub channels: u16 }
pub struct PlayoutStats {
    pub buffer: Option<Duration>,
    pub target_buffer: Duration,
    pub av_offset: Option<i64>,
    pub audio_breaks: u32,
    pub concealed: Duration,
    pub late_video: u32,
    pub dropped_video: u32,
    pub shed: Duration,
}

pub enum VideoDue {
    At(LocalTime),
    /// Decode it, do not show it: its time passed and a newer frame was shown,
    /// or playback is paused.
    Late,
    /// No clock yet: ask again once `warm_at` passed.
    WarmingUp { warm_at: LocalTime },
}

impl LivePlayout {
    pub fn new(policy: BufferPolicy) -> Self;
    /// The device's output latency, used when the audio target is computed.
    pub fn set_output_latency(&mut self, latency: Duration);
    /// The sample rate and channel count `render_audio` must use.
    pub fn audio_format(&self) -> Option<AudioFormat>;
    pub fn video_arrived(&mut self, capture: CaptureTime, now: LocalTime);
    pub fn push_audio(&mut self, capture: CaptureTime, chunk: AudioChunk, now: LocalTime);
    /// Fills all of `out` (interleaved) at `audio_format()`. `heard_at` is when
    /// its first sample reaches the speaker.
    pub fn render_audio(&mut self, out: &mut [f32], heard_at: LocalTime);
    pub fn video_due(&mut self, capture: CaptureTime, now: LocalTime) -> VideoDue;
    pub fn set_paused(&mut self, paused: bool);
    pub fn reset(&mut self);
    pub fn stats(&self) -> PlayoutStats;
}
```

`AdaptiveBitrate`,
`bitrate_ladder`, `cap_ladder_to_height`, and `rendition_above_height` are exported
beside these types.

- **One clock.** The state is one offset, `LocalTime - CaptureTime`. Audio is the master while it plays. Video follows the offset.
- **Audio is pulled.** `push_audio` alone records an audio arrival for the jitter buffer; `video_arrived` records video only. The device callback calls `render_audio`, so Rust always knows which sample is heard. It never blocks, neither allocates nor frees inside the callback, and fills what it lacks with concealment and then silence.
- **Catch-up.** Above the target the audio plays up to 10 % faster, below it 10 % slower. More than 400 ms drops the oldest queued audio, moves the clock back by exactly what was dropped, and crossfades from what was playing into what follows; the newest audio is kept.
- `AdaptiveBitrate` chooses a rendition from arrival lag and throughput, as `adaptiveBitrate.ts` does.

## `mobile`

- UniFFI proc macros, no UDL. ADR: [`uniffi.md`](../decisions/uniffi.md).
- The API mirrors the Python SDK (`connect`, `Session`, `create_broadcast`, `MediaSource`, `watch_broadcasts`, `RemoteBroadcast`).
- `MediaSource::keyframe_request` and `demand_change` fail with `MediaStopped` once the session ended, so the loops reading them end with it.
- `LocalBroadcast::close` runs as a task of the session's runtime, so a cancelled caller (a Kotlin coroutine) does not leave the namespace announced.
- **Streams are pulled**: `async fn next() -> Option<T>`, `None` at the end. `BroadcastWatch::next` alone can fail (`Result<Option<T>, MoqError>`): it returns why the watch failed once, then `None`; a session that ended or `close` is `None`. Dropping the object unsubscribes. `close()` ends one from outside, so a pending `next` returns `None`: UniFFI's Swift bindings cannot cancel a pending call. The only foreign callback is `TokenRefresher`.
- **Log records carry their session's token**: every async export that uses a session, the pulled streams, the player's actor, readers and tasks, and the calls that start tasks run in the session's telemetry scope (`SessionContext` in `runtime.rs`).
- **Errors** are one rich `MoqError` enum with a variant per failure a caller handles. Every variant carries `reason` for people, and `RequestRejected` also carries `request` (the message name, such as `SUBSCRIBE`) and its `code`. The numbers are draft-14's whatever draft the session speaks, except DUPLICATE_SUBSCRIPTION (draft-18's), and depend on `request`. A request that failed because the session closed or could not send is `SessionClosed`, not a rejection; one this side withdrew is `Other`. `connect` fails with `Unauthorized` when the relay refuses the token, which it then refuses again, and with `Connect` otherwise. `TokenRefresher::refresh` returns `Result<String, TokenRefreshError>` with `Failed { reason }`: the callback fails one way, so it has its own error, and `connect` treats it as a failed refresh.
- **`PlayerEngine`** (the FFI object behind the SDKs' `LivePlayer` class) follows a broadcast's MSF catalog, subscribes its LOC H.264/Opus tracks, chooses renditions at group boundaries under `max_video_height`, and hands the platform what to decode; `playout` decides timing. One actor task owns the state, `mpsc` commands and a `JoinHandle`; dropping the engine stops it and unsubscribes. `next_video`, `next_audio` and `next_state` are pulled streams, `None` at the end; `next_state` skips intermediate states for a slow reader. `PlayerState` is flat (`status` `Waiting`/`Playing`/`Ended`, video and audio track names, video size, `error`); `PlayerStats` is flat (playout statistics in ms, received video and audio kbps, undecoded frames).

```rust
pub enum VideoStep {
    Configure { codec: String, width: Option<u32>, height: Option<u32> },
    /// One H.264 Annex B access unit with 4-byte start codes; a keyframe carries SPS/PPS.
    Decode { data: Vec<u8>, capture_micros: i64, keyframe: bool },
    /// Drop what is queued: the next `Decode` is a keyframe.
    Flush,
}

pub enum AudioStep {
    Configure { codec: String, sample_rate: u32, channels: u16 },
    Decode { data: Vec<u8>, capture_micros: i64 },
    Flush,
}

pub enum VideoDue {
    At { local_micros: i64 },
    Late,
    WarmingUp { warm_at_micros: i64 },
}

pub struct PlayerOptions {
    pub video: Option<String>,
    pub audio: Option<String>,
    pub minimum_buffer_ms: u32, // at most 10_000
    pub maximum_buffer_ms: u32,
    pub max_video_height: Option<u32>,
    pub keys: Option<Arc<KeyRing>>,
}

impl PlayerEngine {
    pub fn open(session: Arc<Session>, namespace: Vec<String>, options: PlayerOptions, local_now_micros: i64) -> Result<Arc<Self>, MoqError>;
    pub async fn next_video(&self) -> Option<VideoStep>;
    pub async fn next_audio(&self) -> Option<AudioStep>;
    pub async fn next_state(&self) -> Option<PlayerState>;
    pub fn push_audio(&self, capture_micros: i64, pcm: Vec<f32>, sample_rate: u32, channels: u16);
    pub fn audio_format(&self) -> Option<AudioFormat>;
    pub fn render_audio(&self, frames: u32, heard_at_micros: i64) -> Vec<f32>;
    pub fn set_output_latency(&self, latency_ms: u32);
    pub fn video_due(&self, capture_micros: i64) -> VideoDue;
    pub fn set_paused(&self, paused: bool);
    pub fn set_video_enabled(&self, enabled: bool);
    pub fn set_max_video_height(&self, height: Option<u32>);
    pub fn stats(&self) -> PlayerStats;
    pub async fn close(&self);
}
```

- **End-to-end encryption** (MoQT draft-18): `KeyRing` holds the keys, which never come back out, and `rotation_watch()` pulls `KeyRotationNeeded` (a key to rotate, or `Lagged` when a slow reader lost signals). It goes to `Session::create_broadcast(namespace, keys)`, `RemoteBroadcast::with_keys(keys)` and `PlayerOptions::keys`; `moq-wasm` does the encryption, and undecryptable objects are discarded (the player counts a video one in `undecoded_frames`), except that the player keeps the newest undecryptable catalog, reports it in its state and tries it again when `add_key` adds a key. A session on another draft fails at once. Raw `subscribe` and `publish_track` of a session are not encrypted: they need their own decryption and writer wrapper, not one more argument.
- Only LOC tracks with `avc1`/`avc3` video and `opus` audio are playable. Subscriber priority is catalog 0, audio 32, video 128; media subscribes carry DELIVERY TIMEOUT 2,000 ms. Video joins from the current group start (60-object limit, as the browser player) and cached frames of the joined group neither feed the playout clock nor count toward the video queue limit. Decoding starts at a keyframe; a gap or a full queue drops to the next keyframe without a `Flush`, so the frames that arrived before it are still shown; `Flush` (pause, switch, capture-clock restart) discards them. A reset subgroup makes a keyframe wanted only when its group is the one last seen (a group not seen yet is covered by the keyframe every new group needs), and a hand-over ignores the new rendition's resets of groups before the splice start. A gap is a missing group or object ID, never a capture time that goes back: with B-frames, objects arrive in decode order with presentation times. A publisher restart, when the capture clock moves differently from arrival by more than 10 s, resets playout and flushes both decoders. When the video or audio subscription that plays ends with a reason, such as a refusal, `PlayerState::error` shows it as `video: …` or `audio: …` until a subscription of that kind starts; a rendition a switch still waits for is not reported. A named `video` or `audio` track is waited for when the catalog lacks it; video may switch to a rendition of its switching set and never falls back to another source. Renditions switch at a group boundary like the browser player's `renditionSplice`, keeping the old subscription until the new one plays its keyframe, and a rendition whose subscription fails abandons the switch with the playing track still selected.
- Audio objects pass through the browser player's order gates: a newer group waits up to 100 ms for the open group on subgroup streams, a datagram object waits up to 20 ms for its missing predecessor, a datagram arriving after its place was given up is dropped, and an object of an older group on a stream is played late, as in the browser. The audio step queue holds about 2 s; the oldest decoded packets are dropped when the platform reads more slowly. Opus DTX packets (1 or 2 bytes) are remembered by capture time and their pushed PCM is marked `AudioChunk::silent`, so the silence is not concealed or counted as a break.
- `render_audio` and `video_due` lock the one `std::sync::Mutex` holding `LivePlayout` and return: no await and no channel send, safe for the platform's feeder thread. `set_paused(true)` freezes output; resuming goes on live.
- Only compressed video and PCM audio cross the FFI. Pictures never do.
- `LocalTime` is the platform's own monotonic clock: `mach_absolute_time` on iOS, `System.nanoTime` on Android, the clocks their audio and display APIs report. `PlayerEngine::open` takes its current value once and pairs it with a Rust `Instant`; neither counts sleep.
- **TLS**: `moqt` checks certificates with the OS on iOS and Android. Android needs one call with the application context before the first connection; the Kotlin SDK makes it through the JNI function `Java_com_nttcom_moqwasm_internal_NativeInit_init` (`com.nttcom.moqwasm.internal.NativeInit.init(context)`), which calls `rustls_platform_verifier::android::init_with_env` and is harmless to call twice. `connect` with `System` verification before that call returns `MoqError::InvalidArgument` naming the call.

## Swift and Kotlin SDKs

| | Swift | Kotlin |
| --- | --- | --- |
| Watch | `LivePlayer`, `PlayerView` | `LivePlayer`, `PlayerView` |
| Publish | `CameraSource`, `MicrophoneSource` | the same names |
| Call | `Call` audio mode: voice processing I/O | `Call` audio mode: `VOICE_COMMUNICATION`, `AcousticEchoCanceler` |
| Async | `async` / `AsyncSequence` | `suspend` / `Flow` |

- Types and behaviour carry the same names on both platforms.
- The supported FFI types are the ones apps use: in Kotlin those with a type alias in `com.nttcom.moqwasm`. `PlayerEngine`, `VideoStep`, `AudioStep`, `AudioFormat` and `VideoDue` are public only because the bindings are generated; they belong to `LivePlayer` and may change in any release.
- Leaving the foreground stops the camera and video decoding. Audio continues only when the app declares background audio.
- A network change keeps the session: QUIC migrates, and `moqt` reconnects for up to 60 s when it cannot.

### Kotlin SDK
- `sdk/kotlin`: a Gradle 8.14.3 wrapper, one library module `moqwasm` (namespace `com.nttcom.moqwasm`, `minSdk` 29, `compileSdk` 36, ABIs `arm64-v8a`, `armeabi-v7a`, `x86_64`) and a minified `testapp` module. Versions are pinned in `gradle/libs.versions.toml` (AGP 8.13.2, Kotlin 2.2.21, JNA 5.19.1, kotlinx-coroutines 1.11.0, CameraX 1.6.2).
- Generated UniFFI bindings live in `src/main/generated`. The module's build task copies them to `build/generated-sources/uniffi` without the `AutoCloseable.close` member UniFFI 0.33 adds to objects that also export `close` (such as Session and Subscription). Their exported `close` remains and `destroy()` still drops the object.
- Apps import the FFI types from `com.nttcom.moqwasm` through type aliases; `connect` and `setLogSink` have wrappers there, and `asFlow()` helpers on `BroadcastWatch`, `CatalogStream`, `FollowedTrack`, `Subscription`, `LogStream`, `KeyRotationWatch` and `RemoteEventTimeline` destroy the pulled object on cancellation. Exception variants stay under `com.nttcom.moqwasm.ffi.MoqException` because Kotlin type aliases do not expose nested classes.
- Initialisation: `MoqInitProvider` in the library manifest loads `libmoq_wasm_mobile.so`, calls `NativeInit.init(applicationContext)` for the OS certificate verifier and stores the application context for permission checks and CameraX. `org.rustls.platformverifier.CertificateVerifier` is a copy of the source of rustls-platform-verifier 0.7.1 in the AAR; `consumer-rules.pro` keeps JNA, the FFI package, `NativeInit` and the verifier.
- `VideoPublisher` owns a MediaCodec AVC Surface-input encoder and a drain thread; `VideoRenderer` is its EGL/GL step on a thread of its own. Frames drawn into `inputSurface`, from any origin, are redrawn into the encoder's Surface and, for a camera, the preview. Output is 4-byte Annex B with SPS/PPS on every keyframe and `avc1.PPCCLL` from the SPS; `MediaSource::keyframe_request` forces a sync frame. An encoder that gives no output for 5 s after a picture was drawn fails the publisher. A preview that cannot be drawn is detached and publishing goes on.
- Upright pictures: the camera's `SurfaceTexture` transform turns them for the device's natural orientation and mirrors a front camera. `CameraSource` adds the display rotation; the renderer letterboxes into the encoder's size and undoes the mirroring for the published pictures only.
- `LivePlayer` drives one `PlayerEngine` with two decoder threads (`DecoderThread`), each fed through a queue of four steps so a busy decoder holds the engine's bounded queues back. A decoder that throws is released and the next keyframe starts a new one; for video, the first failure subscribes it again, so that keyframe comes at once. The state carries an error only after three failures in a row. From then on a new audio decoder is tried once a second; a new video decoder at each keyframe.
- Video: `VideoSchedule` asks `video_due` when a frame arrives and holds it compressed until 100 ms before that time, as the Swift `VideoPresenter` does (at most 1,200 frames; the oldest beyond that is decoded and not shown). While something due waits for the decoder no further step is taken, so a slow decoder fills the engine's queue. When the engine moves its clock ahead, a waiting frame captured earlier but due later than a newer one is not shown. A decoder without adaptive playback is sent the end of the stream before a new configuration, and is released once its pictures were shown. A picture that is shown is released with `releaseOutputBuffer(index, renderTimestampNs)` 40 ms before its time, so a `SurfaceView` shows it on time. Without a `VideoOutput` the decoder draws into a placeholder `Surface` and renders nothing. `PlayerView` is a `VideoOutput` around a `SurfaceView` it sizes to fit or fill, from `VideoOutput.videoSizeChanged`; a filling one is larger than the view and draws outside it (the codec's scaling mode is not used to crop: Android 10-14 ignore it for `c2.android.*` decoders). It reports the Surface's life through `SurfaceHolder.Callback`, and `surfaceDestroyed` waits (at most 200 ms) until the decoders moved off it.
- Audio: Opus is decoded with no pre-skip trimming, and each packet's capture time moves back by the encoder's 6.5 ms look-ahead. A DTX packet (1 or 2 bytes) is not decoded: after the sound of the packets before it, 960 silent frames go to the engine with the packet's own capture time, by which the engine marks them silent. All players share `PlayerAudioOutput`: one urgent-priority thread renders each with the time the first sample will be heard (`AudioTrack.getTimestamp`), passes that latency to `set_output_latency`, mixes them, and writes 10 ms blocks into a buffer that starts at 20 ms and grows on underrun. It reopens the track on a route change, a dead track, a change of audio mode, after a transient audio-focus loss and after a render that threw. After a permanent focus loss or a refused request it stays silent and each player's state carries an error until `LivePlayer.resume()` gets the focus again.
- Call mode: `AudioMode` is in a call while a `MicrophoneMode.Call` `MicrophoneSource` runs. It sets `MODE_IN_COMMUNICATION`, and playback switches to `USAGE_VOICE_COMMUNICATION` so the platform's echo canceller hears it. Android chooses the route.
- Lifecycle: `AppForeground` counts started Activities; once the last one stops, players call `set_video_enabled(false)`. Audio goes on for as long as Android runs the process.
- `AudioPublisher` frames PCM into 20 ms Opus packets, drops input past a bounded queue, and stamps each packet with its own frame's capture time: the platform encoder counts samples from its first timestamp and would lose every gap, such as a mute.
- `CaptureClock` holds one monotonic-to-Unix offset for the process, shared by audio and video, and moves boot-clock camera timestamps to the monotonic clock. The monotonic clock stops in deep sleep, so the offset is taken again when a publisher starts while no other one runs, and only grows: timestamps never go back when the wall clock does.
- `CameraSource` binds a CameraX `Preview` to the renderer with a private `LifecycleOwner`; its state is confined to the main thread. Android itself disconnects the camera of a backgrounded app without a camera foreground service; the source is then `Failed` and starts again in the foreground. CameraX follows its last error with a `CLOSED` without one, which may be all that is observed, so a camera still closed 1 s later counts as ended (in the background as disabled by Android). It follows its publisher: a restarted one is drawn into again, a failed one fails the source. `MicrophoneSource` reads `AudioRecord` at 48 kHz PCM16 and takes timestamps from `AudioRecord.getTimestamp`; `AudioMode` holds `VOICE_COMMUNICATION` with echo, noise and gain effects in call mode and `CAMCORDER` in media mode. A missing permission or a device that cannot start is a `MoqException` from `start`; later failures show in `state`.
- Tests: JVM unit tests (`testDebugUnitTest`) cover the logic that needs no device, such as the H.264 level, decoder failures, audio focus and the capture clock. `connectedAndroidTest` reads the relay URL from the `relayUrl` instrumentation argument and skips relay tests without it; it covers connect and close, wrong-port `Connect`, `System` certificate refusal with `Disabled` connecting, generated video and audio decoded by the platform decoders, keyframe request latency, camera and microphone capture, Flow cancellation unsubscribing, and the player (`PlayerRelayTest`: start-up, A/V offset, decoder delay, steady audio, publisher restart, pause, a two-session call, 20 players in a row, changing outputs, and `PlayerView` with backgrounding). The `testapp` release APK is R8-minified and its probe activity connects with both verifications.

### Swift SDK

- `Package.swift` at the repository root is the SwiftPM package (`MoqWasm`, iOS 16+, Swift 6 language mode, no third-party packages). The target `MoqWasm` lives in `sdk/swift/Sources/MoqWasm`; its `Generated` bindings and `sdk/swift/build/MoqWasmFFI.xcframework` come from `sdk/mobile/build-xcframework.sh` and stay git-ignored. The XCFramework headers carry a `module.modulemap` so SwiftPM discovers the Clang module `moq_wasm_mobileFFI`, in a directory of its own so that it does not collide with that of another XCFramework in the app.
- The generated UniFFI types stay the API. On top, `BroadcastWatch.events`, `CatalogStream.catalogs`, `FollowedTrack.objects`, `Subscription.objects`, `LogStream.records`, `KeyRotationWatch.signals` and `RemoteEventTimeline.records` expose the pulled objects as one `PulledSequence` type (`BroadcastWatch.events` as `PulledThrowingSequence`, which it is built on): cancelling the consumer closes the object, which ends the pending `next`, and the end of iteration releases it, which unsubscribes.
- `VideoPublisher` encodes with VideoToolbox (H.264 constrained baseline or main, no frame reordering, low-latency rate control when the encoder offers it). It converts access units to Annex B, puts SPS/PPS on every keyframe, takes `avc1.PPCCLL` from the SPS, keeps at most 24 frames in the encoder and drops input beyond that, and turns `MediaSource::keyframe_request` into a forced keyframe (publishers of one source share one pending request, which UniFFI cannot cancel). A lost or malfunctioning encoder session is made again, at most once in 0.5 s with the frames in between dropped, until 5 s pass without an encoded picture. When the pictures' orientation changes, it swaps width and height in a new encoder, which starts with a keyframe. A failure becomes `MediaState.failed(reason:)` and later `push` calls throw.
- `AudioPublisher` encodes Opus with `AVAudioConverter` at 48 kHz in 20 ms frames, resampling and mixing input PCM, with LOC Audio Level per frame and the drift rule of the Rust SDK's `AudioFramer`. `CaptureClock` holds one host-time-to-Unix-microsecond offset for the process, so audio and video share a clock; because host time stops in sleep, it is taken again, and only ever raised, when a publisher is made while no other one lives.
- `CameraSource` and `MicrophoneSource` each order `start`, `stop`, restarts and failures on one serial queue; a `stop` during the permission prompt wins. `CameraSource` turns pictures upright with `AVCaptureDevice.RotationCoordinator` (iOS 17+) or the device orientation. `MicrophoneSource` bounds its queued buffers and sends nothing while muted. Capture restarts after interruptions and media-services resets (the camera fails after three restarts without a picture); permission and setup errors come from `start`, later failures become a failed state.
- `AudioSession` is the one owner of `AVAudioSession` and of the one `AVAudioEngine` that capture and playback share, because voice-processing I/O cancels only what its own engine plays. It counts captures and players: `.playback` with players only, `.playAndRecord` while a microphone runs (`.videoChat` in call mode, which plays from the loudspeaker unless a headset is connected), inactive without users. During an interruption only a new user tries to activate, and a refused activation waits for the next event instead of failing the captures. Any other failure of a restart is tried again after 1 s, and the third in a row fails the users. A route change to other ports rebuilds the engine. A configuration change restarts the same engine: a new one would enable voice processing again, which can change the configuration again, without end. A thread of its own mixes every player's `render_audio` with the time the chunk is heard and keeps the player node's queue short.
- `LivePlayer` drives one `PlayerEngine` with three tasks (state, video, audio). `VideoPresenter` asks `video_due` when a frame arrives and holds the frame compressed until 100 ms before that time (the engine's step queue holds only 60 frames, less than the longest buffer), taking one step at a time from the engine so that a slow decoder fills that queue and late video is dropped; then, on a queue of its own, `VideoDecoder` (VideoToolbox) decodes it synchronously and the picture waits among the others by time, because VideoToolbox returns B-frame streams in decoding order (`MediaCodec` reorders them itself). A picture is never shown after one captured later: the engine can move its clock ahead while older pictures wait, so a picture drops those captured before it and due after it, and a B-frame that comes after its reference was shown is not drawn (one more than 1 s older is a capture clock that started again). `OpusDecoder` decodes to float PCM, moving each packet's time back by the encoder's 6.5 ms look-ahead. A decoder error recreates the decoder and subscribes video again; it reaches the state only after three failures in a row. Entering the background turns video off, as does making a player while the app is in it. An output that goes away outside a call mutes the player, which `mutedStates` shows.
- `VideoOutput` is a `Sendable` `CVPixelBuffer` receiver protocol with no UI framework in it. `PlayerView` is an `AVSampleBufferDisplayLayer` view and `LivePlayerView` its SwiftUI wrapper.

### Flutter
Rules that keep a plugin a thin wrapper:
- The player draws to a `VideoOutput`, not to a view it owns: a `CVPixelBuffer` receiver on iOS, a `Surface` on Android. `PlayerView` is one such output; a Flutter texture is another.
- Public options, states and stats are flat values, so Pigeon can carry them.
- No API needs a `UIViewController`, an `Activity` or a UI framework.

## Release
One repository, one version for both SDKs, tag `mobile-sdk-vX.Y.Z`, files on GitHub Releases.
- **Build**: `sdk/mobile/build-xcframework.sh` builds both iOS targets in one `cargo build --profile mobile` and writes the Swift bindings and XCFramework (including the `module.modulemap` SwiftPM needs). `sdk/mobile/build-android.sh` builds `libmoq_wasm_mobile.so` with the same profile for `arm64-v8a`, `armeabi-v7a` and `x86_64` at API 29, fails unless every 64-bit LOAD segment is aligned to 0x4000, writes the libraries to `sdk/kotlin/moqwasm/src/main/jniLibs/` and generates the Kotlin bindings in package `com.nttcom.moqwasm.ffi` (`sdk/mobile/uniffi.toml`) into `sdk/kotlin/moqwasm/src/main/generated/`. `profile.mobile` inherits release and adds the phone libraries' strip, LTO and single codegen unit; it keeps unwinding so UniFFI can turn a panic into an error.
- **Swift**: SwiftPM needs `Package.swift` at the repository root and a plain `X.Y.Z` tag, which no other SDK uses. The release's `publish` job writes the XCFramework zip's URL and checksum into `Package.swift` (`sdk/mobile/pin-xcframework.mjs`) on a commit, holding the generated bindings, that only the `X.Y.Z` tag points to; `master` keeps the local `path:`.
- **Kotlin**: `:moqwasm:releaseAssets` (version: `sdk/mobile/Cargo.toml`; the build fails without all three ABIs) writes the AAR, sources, `.module` and POM. Apps resolve them through an `ivy` repository over the release URL with `gradleMetadata()`: assets are flat per tag, which a Maven repository layout cannot express.
- **Order**: `mobile-sdk-release.yml` builds both halves, then `publish` creates a draft release with both, pushes the `X.Y.Z` tag and publishes the draft, so no release holds only one half. CI: `mobile.yml`.

## Tests
- `playout`: unit and property tests on simulated time.
- `mobile`: `cargo test` against an in-process relay.
- Swift and Kotlin: a simulator or emulator test that connects to a real relay, publishes, and watches.

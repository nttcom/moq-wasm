# MoqWasm (Swift / iOS)

Swift SDK for Media over QUIC Transport (MoQT) relays on iOS 16+. It wraps the shared `sdk/mobile` UniFFI library and adds sessions, stream helpers, a live player, H.264/Opus publishing and camera/microphone capture for iOS. Uses Swift 6 language mode and needs Xcode 26 or later.

## Install

The repository root is a SwiftPM package with the library product `MoqWasm`. In Xcode use **File → Add Package Dependencies…** with `https://github.com/nttcom/moq-wasm`, or in `Package.swift`:

```swift
dependencies: [
    .package(url: "https://github.com/nttcom/moq-wasm", from: "0.1.0"),
],
targets: [
    .target(name: "App", dependencies: [.product(name: "MoqWasm", package: "moq-wasm")]),
]
```

The XCFramework is downloaded from the GitHub Release. Its simulator slice is arm64 only: a build for "Any iOS Simulator Device" needs `EXCLUDED_ARCHS[sdk=iphonesimulator*] = x86_64`.

For a local checkout, build the XCFramework first (`sdk/mobile/build-xcframework.sh`, which needs Rust with the iOS targets) and add the checkout as a local package in Xcode (**File → Add Package Dependencies → Add Local…**) or in `Package.swift`:

```swift
.package(path: "../moq-wasm")
```

The package links AVFoundation, AVFAudio, AudioToolbox, CoreMedia, CoreVideo, Security, SwiftUI, UIKit and VideoToolbox.

### Permissions

`CameraSource` and `MicrophoneSource` ask for permission at `start()`. Add both descriptions to the app's `Info.plist`; an app that only publishes generated pictures and PCM does not need them.

```xml
<key>NSCameraUsageDescription</key>
<string>Publish the camera to the relay.</string>
<key>NSMicrophoneUsageDescription</key>
<string>Publish the microphone to the relay.</string>
```

For audio in the background, enable the **Audio, AirPlay, and Picture in Picture** background mode.

## Publish example

Connect, announce a namespace with a media source, then publish the camera and microphone:

```swift
import Foundation
import MoqWasm

func publish(relayURL: URL) async throws {
    let session = try await MoqWasm.connect(
        url: relayURL.absoluteString,
        options: ConnectOptions(),
        tokenRefresher: nil
    )
    let broadcast = try await session.createBroadcast(namespace: ["anon", "live"]).announce()
    let source = try broadcast.addMediaSource(options: MediaSourceOptions(
        label: "camera",
        videoBitrate: 1_500_000,
        videoFramerate: 30
    ))

    let video = try VideoPublisher(source: source)
    let audio = try AudioPublisher(source: source)

    let camera = CameraSource(options: CameraSourceOptions(
        position: .back, width: 1280, height: 720, frameRate: 30
    ))
    let microphone = MicrophoneSource(options: MicrophoneSourceOptions(mode: .call))
    try await camera.start(publisher: video)
    try await microphone.start(publisher: audio)

    // Later, stop both sources and the session.
    await camera.stop()
    await microphone.stop()
    try await broadcast.close()
    await session.close()
}
```

`VideoPublisher.push(_:hostTime:)` and `AudioPublisher.push(_:sampleRate:channels:hostTime:)` take frames from any origin (generated pictures, screen capture or an app's own pictures and PCM); `hostTime` is the capture clock in `mach_absolute_time` ticks. A keyframe request from the source makes the next video frame a keyframe, and sources and publishers expose their `state`. Pictures whose orientation differs from the options' (a phone held upright with 1280x720) are encoded with width and height swapped. A publisher encodes until it is released.

The pulled UniFFI objects are also `AsyncSequence`s: `watch.events`, `catalogStream.catalogs`, `track.objects`, `subscription.objects` and `logStream.records`. Cancelling the consumer ends the sequence and closes the object; releasing the sequence then unsubscribes. `watch.events` alone throws (`for try await`): a watch that fails, such as one the relay refuses, throws the reason once.

## Watch and call

A `LivePlayer` plays one broadcast. Give it a `VideoOutput` for the pictures (a `Sendable` class, called from a queue of the source or player); `PlayerView` is one, and `LivePlayerView(player:)` wraps it for SwiftUI.

```swift
let player = try LivePlayer(session: session, namespace: ["anon", "live"])
let view = PlayerView(frame: .zero)
view.scaleMode = .fill
player.output = view

for await state in player.states {
    print(state.status)
}

await player.close()
```

`pause`/`resume`, `volume`, `isMuted`, `setMaxVideoHeight` and `stats()` control and observe it. `mutedStates` follows `isMuted`, which the player sets itself when headphones go away. In the background the player receives no video; audio goes on with the audio background mode.

A call is a session, a broadcast with camera and microphone, and one `LivePlayer` per remote broadcast. Start the microphone with `MicrophoneSourceOptions(mode: .call)` for echo cancellation of what the players play. The SDK owns the `AVAudioSession` while a player or microphone is active (`.playback` without a microphone, `.playAndRecord` with one) and plays from the loudspeaker unless a headset is connected.

`PlayerEngine`, `VideoStep`, `AudioStep`, `AudioFormat` and `VideoDue` are what `LivePlayer` is built on: they are public only because the bindings are generated, and may change in any release.

## Errors

Calls throw `MoqError`. Show people `error.reason`: `localizedDescription` is UniFFI's debug form of the case and its fields.

`connect` throws `.Unauthorized` when the relay refuses the token: it refuses the same token again, so get a new one first. A request that failed because the session closed or could not send throws `.SessionClosed`: connect again. The `code` of `.RequestRejected` depends on its `request` and is draft-14's number on every draft, except DUPLICATE_SUBSCRIPTION (draft-18's).

## Tests

The test target lives in `sdk/swift/Tests/MoqWasmTests`. Relay tests connect to a relay on `127.0.0.1` with a self-signed certificate and skip unless `TEST_RUNNER_MOQ_RELAY_URL` is set, for example:

```sh
TEST_RUNNER_MOQ_RELAY_URL=moqt://127.0.0.1:4433 xcodebuild test \
  -scheme MoqWasm \
  -destination 'platform=iOS Simulator,name=iPhone 16'
```

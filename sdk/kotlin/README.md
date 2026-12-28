# MoQT Android SDK (`moqwasm`)

Kotlin SDK for MoQT: sessions, broadcasts and the live player's timing from the shared Rust core (`sdk/mobile`) through UniFFI, plus Android capture, codecs, audio playback and drawing (MediaCodec, CameraX, AudioRecord, AudioTrack).

## Install

The SDK is downloaded from this repository's GitHub Releases (tag `mobile-sdk-v<version>`), without a login. Add the repository to `settings.gradle.kts`:

```kotlin
dependencyResolutionManagement {
    repositories {
        google()
        mavenCentral()
        exclusiveContent {
            forRepository {
                ivy {
                    url = uri("https://github.com/nttcom/moq-wasm/releases/download")
                    patternLayout { artifact("mobile-sdk-v[revision]/[artifact]-[revision](-[classifier]).[ext]") }
                    metadataSources { gradleMetadata() }
                }
            }
            filter { includeGroup("com.nttcom.moqwasm") }
        }
    }
}
```

and the dependency to the app module:

```kotlin
dependencies {
    implementation("com.nttcom.moqwasm:moqwasm:0.1.0")
}
```

Gradle reads the release's `.module` file, so JNA, coroutines and CameraX come with the SDK. `gradleMetadata()` is required: a release is not a Maven repository, so the `.pom` among its files is never read.

The AAR carries the native libraries (`arm64-v8a`, `armeabi-v7a`, `x86_64`), the generated UniFFI bindings and the OS certificate verifier.

`minSdk` is 29, `compileSdk` 36. The library's manifest registers a `ContentProvider` that initialises the native library and the Android certificate verifier before app code, so an app does not call anything for TLS. Import the FFI types from `com.nttcom.moqwasm`; exception variants are `com.nttcom.moqwasm.ffi.MoqException` (for example `MoqException.Connect`). The FFI types with a name in `com.nttcom.moqwasm` are the supported ones. `PlayerEngine`, `VideoStep`, `AudioStep`, `AudioFormat` and `VideoDue` are what `LivePlayer` is built on: they are public only because the bindings are generated, and may change in any release.

## Permissions

- `android.permission.INTERNET` for relay connections.
- `android.permission.CAMERA` for `CameraSource`; request it at runtime before `start`.
- `android.permission.RECORD_AUDIO` for `MicrophoneSource`; request it at runtime before `start`.

A missing permission makes `start` throw a `MoqException`.

## Publish example

```kotlin
import com.nttcom.moqwasm.AudioPublisher
import com.nttcom.moqwasm.AudioPublisherOptions
import com.nttcom.moqwasm.CameraPosition
import com.nttcom.moqwasm.CameraSource
import com.nttcom.moqwasm.CameraSourceOptions
import com.nttcom.moqwasm.ConnectOptions
import com.nttcom.moqwasm.MediaSourceOptions
import com.nttcom.moqwasm.MicrophoneMode
import com.nttcom.moqwasm.MicrophoneSource
import com.nttcom.moqwasm.MicrophoneSourceOptions
import com.nttcom.moqwasm.VideoPublisher
import com.nttcom.moqwasm.VideoPublisherOptions
import com.nttcom.moqwasm.connect

suspend fun publish(url: String) {
    val session = connect(
        url,
        ConnectOptions(),
    )
    val broadcast = session.createBroadcast(listOf("live", "camera")).announce()
    val source = broadcast.addMediaSource(
        MediaSourceOptions(
            label = "camera",
            videoBitrate = 1_500_000uL,
            videoFramerate = 30u,
        ),
    )

    val video = VideoPublisher(source, VideoPublisherOptions(width = 1280, height = 720))
    val audio = AudioPublisher(source, AudioPublisherOptions(channels = 1, bitrate = 32_000))
    video.start()
    audio.start()

    val camera = CameraSource(CameraSourceOptions(position = CameraPosition.Back, width = 1280, height = 720))
    camera.start(video)
    val microphone = MicrophoneSource(MicrophoneSourceOptions(mode = MicrophoneMode.Media))
    microphone.start(audio)

    // Stop in reverse order when done.
    microphone.stop()
    camera.stop()
    audio.stop()
    video.stop()
    broadcast.close()
    session.close()
}
```

`CameraSource` keeps pictures upright as the device is held and letterboxes them into the publisher's size: for a phone held upright, a 720x1280 `VideoPublisher` leaves no bars. A front camera's preview is mirrored; the published pictures are not. Stop the camera before the publisher.

Android closes the camera of an app that has been in the background for about a minute: `CameraSource.state` is then `Failed`, and the camera starts again by itself once the app is in the foreground, unless you called `stop`.

`VideoPublisher.inputSurface` also accepts frames from other origins (a GL renderer, an app's canvas or an `ImageReader`), and `VideoPublisher`/`AudioPublisher` can be driven directly without `CameraSource`/`MicrophoneSource`.

## Watch and call

```kotlin
import com.nttcom.moqwasm.LivePlayer
import com.nttcom.moqwasm.PlayerView

val playerView = PlayerView(context) // add it to your layout
val player = LivePlayer(session, listOf("live", "camera"))
player.output = playerView

// `states` never completes, so collect it in a coroutine of its own.
val watching = scope.launch {
    player.states.collect { state -> /* WAITING, PLAYING, ENDED, error */ }
}

// when done
player.close()
watching.cancel()
```

`playerView.scaleMode = ScaleMode.Fill` covers the whole view and crops the picture. It does so with a `SurfaceView` larger than the view, which draws outside the view's bounds, so views beside it that are `SurfaceView`s too can be covered.

Options are the `PlayerOptions` record: `PlayerOptions(maxVideoHeight = 360u)`. `output` accepts any `VideoOutput`, and may change or be null while playing. All players share one audio device; each has `volume`, `isMuted`, `pause`, `resume` and `stats`.

A call is a session, a broadcast with camera and microphone, and one `LivePlayer` per remote broadcast. Use `MicrophoneSource(MicrophoneSourceOptions(MicrophoneMode.Call))`: while it runs, capture and every player use the platform's voice-communication path with echo cancellation. Android routes a call to the earpiece unless a headset is connected; use `AudioManager.setCommunicationDevice` (Android 12+) for the speaker.

A phone call or another app that takes the audio focus for a while mutes the players, and the sound comes back by itself. One that takes it for good mutes them too, and each player's `states` carries the error "another app took the audio focus; call resume() to get the sound back": call `resume()` on any player, for example from a button, to ask for the focus again. The error goes away once it is granted. A player started while the focus is refused, such as during a phone call, begins in this state. Android 15 and later may also refuse it to an app in the background, which is then silent until `resume()`.

While no Activity of the app is started, players stop receiving video. Audio goes on as long as Android keeps the process running, so an app that plays in the background needs a foreground service of its own.

## Errors

Calls throw `MoqException`. Show people its `reason`, not `message`, which UniFFI writes as `reason=...`:

```kotlin
import com.nttcom.moqwasm.MoqException
import com.nttcom.moqwasm.reason

val text = (error as? MoqException)?.reason
```

A `BroadcastWatch` that fails, such as one the relay refuses, throws from `next` (and from its `asFlow()`) once, then ends.

`connect` throws `MoqException.Unauthorized` when the relay refuses the token: it refuses the same token again, so get a new one first. A request that failed because the session closed or could not send throws `MoqException.SessionClosed`: connect again. The `code` of `MoqException.RequestRejected` depends on its `request` and is draft-14's number on every draft, except DUPLICATE_SUBSCRIPTION (draft-18's).

## Build from source

```sh
sdk/mobile/build-android.sh
cd sdk/kotlin
./gradlew :moqwasm:releaseAssets
```

`build-android.sh` needs the Android NDK and the Rust targets; `releaseAssets` writes the files of a release to `moqwasm/build/release-assets`. A module in this build depends on `implementation(project(":moqwasm"))`.

## Tests

Run on an emulator or device with the relay URL as an instrumentation argument; without it the relay tests are skipped:

```sh
./gradlew :moqwasm:connectedDebugAndroidTest \
  -Pandroid.testInstrumentationRunnerArguments.relayUrl=moqt://10.0.2.2:4763
```

On the Android 10 (API 29) emulator, run `adb shell setprop debug.stagefright.c2inputsurface -1` first: that image's software H.264 encoder cannot size its input Surface, so it encodes nothing without it.

The `testapp` module is an R8-minified release app that connects to the relay: build it with `./gradlew :testapp:assembleRelease`, install it, start `.ProbeActivity` with the string extra `relayUrl`, and read the `MoqProbe` log line.

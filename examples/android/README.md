# Android example

Watch, Publish and Call with the [Kotlin SDK](../../sdk/kotlin/README.md) of this checkout (Android 10+).

## Run

```sh
export ANDROID_HOME=~/Library/Android/sdk
sdk/mobile/build-android.sh   # from the repository root; the NDK and Rust Android targets
cd examples/android
./gradlew :app:assembleRelease
adb install -r app/build/outputs/apk/release/app-release.apk
```

Then enter a relay URL in the app. With a debug build (`:app:assembleDebug`), a script can fill the form and open a screen:

```sh
adb shell am start -S -n com.nttcom.moqwasm.example/.MainActivity --es screen watch \
  --es url moqt://10.0.2.2:4433 --es namespace anon/live --ez insecure true
```

`screen` is `watch`, `publish` or `call`; the other extras are `url`, `namespace`, `room`, `token` and `insecure`.

A call publishes `<room>/<own id>` and plays every other `<room>/<id>`. The [browser meeting](../browser/examples/meeting/README.md) room `x` of a public relay is `anon/x`.

## On a real phone

- Signing: the release build is signed with the debug key, so `adb install` works with USB debugging on. Use your own key to distribute it.
- LAN relay: start a relay on a computer in the same network (`make relay` at the repository root), enter `moqt://<its LAN address>:4433` and check "Allow self-signed certificate".
- By hand, during a call between the phone and another participant:
  - Echo: with the loudspeaker on, the other side does not hear itself.
  - Headset: plugging one in moves the sound to it, unplugging brings it back to the loudspeaker.
  - Incoming phone call: the sound returns after you hang up.
  - Screen lock: the app keeps the screen on; lock it with the button, unlock, and check picture and sound.
  - Mute mic and Switch camera.

# iOS example

A SwiftUI app with three screens on [sdk/swift](../../sdk/swift/README.md): **Watch**, **Publish** and **Call**.

## Run

1. `sdk/mobile/build-xcframework.sh` (Rust with the iOS targets).
2. Open `examples/ios/MoqExample.xcodeproj` and run the `MoqExample` scheme.
3. Run `make relay`, enter `moqt://127.0.0.1:4433` and turn on **Allow self-signed certificate**.

Script it: `xcrun simctl launch <udid> com.nttcom.moqwasm.example -screen watch -relay moqt://127.0.0.1:4433 -namespace anon/live -allowSelfSigned YES` (also `-screen publish|call`, `-room`, `-token`). The simulator has no camera.

A call uses the [browser meeting](../browser/examples/meeting/README.md)'s layout, `anon/<room>/<id>`, so browsers can join the same room. With a token whose namespace root is not `anon`, enter `<root>/<room>` as the room.

## On a real iPhone

- Signing: select the target, **Signing & Capabilities**, choose your team and a bundle identifier of your own.
- LAN relay: put the phone on the Mac's network, enter `moqt://<Mac's IP>:4433`, turn on **Allow self-signed certificate** and allow local network access.
- Check by hand in a call: no echo on the loudspeaker; plug and unplug a headset; take an incoming phone call and return; lock and unlock the screen.
- Check camera and microphone: permission prompts and refusals, both cameras, portrait and landscape, mute.

The app declares no background audio, so sound stops in the background.

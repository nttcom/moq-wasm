# `obs-moqt` Architecture

## Status
Living document. Update alongside any change to the libobs boundary, the stream lifecycle, or the service settings.

## Scope
`crates/obs-moqt` is an OBS Studio plugin (`cdylib`) that hands the packets of OBS's own H.264 and AAC encoders to `crates/broadcast` (track layout in [`broadcast/architecture.md`](../broadcast/architecture.md)). OBS keeps the capture, encoding, **Start Streaming** button, status bar, and reconnect policy; the plugin adds only a destination.

```mermaid
flowchart LR
    Frontend["OBS frontend (Start Streaming)"] --> Service["moqt_service (settings, protocol MoQT)"]
    Frontend --> Output["moqt_output"]
    Encoders["OBS encoders (H.264, AAC)"] -- "encoded_packet" --> Output
    Output --> Input["MediaInput"]
    Input -- "MediaEvent" --> Writer["broadcast::BroadcastWriter"]
    Writer --> Relay["MoQT Relay"]
```

## Modules

| Module | Role |
| --- | --- |
| `libobs` | Hand-written declarations of the libobs C ABI in use (structs, constants, functions) |
| `service` | Registers `moqt_service`: stateless, names the `MoQT` protocol, defaults the keyframe interval |
| `output` | The stream lifecycle, relay session, and statistics every output shares, over a `Publish` implementation per output kind |
| `output::encoded` | Registers `moqt_output`: encoder packets into a `BroadcastWriter` |
| `output::htj2k` | Registers `moqt_htj2k_output` (`htj2k` feature): raw frames into HTJ2K full and proxy tracks |
| `media_input` | Encoder packets → `mediapack::MediaEvent` (parameter sets, one clock) |
| `publish_settings` | Service settings → `broadcast::MoqtTarget` and namespace |
| `raw_video_input` | Raw I422 planes → `mediapack::raw_video::RawVideoFrame` (row padding, one clock) |
| `dock.cpp` | The **MoQT** dock (Qt): edits the service settings and makes `moqt_service` the stream destination |

`media_input`, `publish_settings`, and `raw_video_input` hold no libobs calls and are the only modules built for unit tests, because libobs symbols exist only inside OBS.

## libobs Boundary
- **No build-time dependency on OBS**: `libobs.rs` declares only the structs and functions the plugin uses, following the OBS Studio 32.0 headers; `build.rs` lets the macOS linker leave them undefined until OBS loads the plugin. `obs_module_ver` reports 32.0, the oldest libobs that loads it (tested with 32.0.2).
- **Struct sizes**: `obs_register_output_s` and `obs_register_service_s` take the struct size, so a newer libobs with longer structs still accepts these.
- **Panics**: A panic leaving an `extern "C"` callback aborts OBS and any recording in progress, so `start`, `stop`, `encoded_packet`, `raw_video`, and `destroy` catch it and report failure instead.

## Service Selection
The frontend picks the output by protocol: `moqt_service` returns `MoQT`, and `moqt_output` is the only output registered for it. The output reads `server`, `namespace`, `bearer_token`, `bearer_token_file`, and `insecure_skip_tls_verify` from the service's settings at each start, so the service holds no state. The URL, the namespace, and exactly one of the token and the token file are required: the plugin has no tokenless (`anon/**`) mode. A relay admits a token only into the namespaces of its app, so the output puts the token's `appId` claim in front of the namespace unless the namespace starts with it already.

OBS's **Settings → Stream** page lists only its built-in services, so the plugin's dock sets the service: **Use for streaming** creates a `moqt_service` from the dock's fields, hands it to the frontend (`obs_frontend_set_streaming_service`), and saves it in the profile. The profile's `service.json` or obs-websocket's `SetStreamServiceSettings` does the same without the dock.

## Dock
- **One C++ file**: A dock is a `QWidget`, so `dock.cpp` is the plugin's only C++. It declares the libobs and obs-frontend-api functions it calls by hand, as `libobs.rs` does, and has no signals or slots of its own, so the build needs Qt's headers but neither OBS sources nor `moc`.
- **Optional at build time**: `build.rs` compiles it with `cc` ([cc.md](cc.md)) only when `OBS_MOQT_QT_CFLAGS` gives the flags that find Qt 6, and then sets `cfg(dock)` so that `obs_module_load` adds the dock. A plain `cargo build` (CI included) builds the plugin without it.
- **Qt version**: Qt's symbols are resolved against the Qt that OBS has loaded, so the headers must not be newer than that Qt (6.8 in OBS 32.0).
- **Lifecycle**: The dock reads the profile's service when the frontend finishes loading and when the profile changes. It refuses to change the destination while a stream runs, because OBS keeps the service of a running stream.
- **Input**: The dock removes whitespace from the URL, the namespace, and the token (pasted values carry line breaks) and refuses the input `PublishSettings::new` would refuse, naming the field, so the mistake shows where it is made instead of at **Start Streaming**.
- **Setting names and rules**: `dock.cpp` names the same five settings as `output.rs` and repeats the required-field rules of `publish_settings.rs`; a change to one is made to the other.
- **HTJ2K output** (`OBS_MOQT_HTJ2K`, defined by `build.rs` with the `htj2k` feature): **Start HTJ2K** creates `moqt_htj2k_output` on first use with the dock's settings and its own namespace field, then updates and restarts the same output, so the last error stays readable. The output connects after `obs_output_start` returns, so the dock follows its `start` and `stop` signals, which libobs raises on its own threads, by queuing the label change onto the UI thread. The frontend's `EXIT` event stops and releases the output, because libobs shuts down before Qt destroys the dock.

## Stream Lifecycle
One tokio runtime per output instance runs the relay session.

| OBS call | Plugin behavior |
| --- | --- |
| `start` (frontend thread) | Reads the settings and initializes the encoders, then returns; a task connects and announces the namespace, and only then begins the data capture. A failed connect ends with `OBS_OUTPUT_CONNECT_FAILED` and the error text |
| `encoded_packet` (encoder threads) | Converts and queues the packet without waiting for the relay. An error ends the session with `OBS_OUTPUT_DISCONNECTED`, which OBS answers with its reconnect settings by calling `start` again |
| `stop` | Joins the connect task, ends the data capture, and closes the session (waiting at most 2 s for the relay) |

- **Stop during connect**: The connect task has no await point between storing the session and beginning the data capture, so after `stop` aborts and joins it, either both happened or neither.
- **Token expiry**: The relay closes the session at the token's `exp`. A `bearer_token` is sent once, in `CLIENT_SETUP`, so OBS's reconnects fail until the settings hold a new one. A `bearer_token_file` is read at each `start` (a missing or empty file fails the start) and, while the session is up, by a `broadcast::TokenRefreshTask` that refreshes the session's token with the file's content whenever it changes.
- **Relay loss**: `BroadcastWriter::push` fails only once the publish task stops, which follows the transport's idle timeout (about 30 s on QUIC); until then packets queue as for any `broadcast` publisher.

## Media Conversion
- **Parameter sets**: x264 in OBS puts SPS/PPS only in the encoder's extra data, so the first video packet seeds `mediapack`'s `ParameterSetTracker` with it and every keyframe is completed in band.
- **Clock**: Packet timestamps are converted from the encoder timebase to microseconds and shifted so the first video packet's DTS is zero (B-frame reordering makes it negative). Audio uses the same shift; audio before the first video packet is left out.
- **Keyframe interval**: `moqt_service` sets `keyint_sec` to 2 when the encoder settings leave it at 0, because OBS's simple output mode has no such setting and x264's default is 250 frames.
- **Codecs**: `moqt_output` declares `h264` and `aac`.

## Uncompressed Video (`htj2k` feature)
`moqt_htj2k_output` publishes OBS's picture the way `ingest-gateway` publishes an RFC 4175 camera, so the HTJ2K editor and `clip-export` take OBS as one more camera.

```mermaid
flowchart LR
    Video["OBS video thread"] -- "raw_video (I422)" --> Queue["frame queue (2)"]
    Queue --> Pipeline["transcode::htj2k::EncodePipeline"]
    Pipeline -- "full" --> Writer["BroadcastWriter"]
    Pipeline -- "proxy" --> Proxy["RenditionTrack"]
    Writer --> Relay["MoQT Relay"]
    Proxy --> Relay
```

- **Raw output**: A libobs output takes either raw media or encoder packets for all of its media, so the HTJ2K output is a second output with `OBS_OUTPUT_VIDEO` and no encoder, rather than a mode of `moqt_output`. It has no audio, like the RFC 4175 path.
- **Conversion**: `start` asks libobs (`obs_output_set_video_conversion`) for planar 8-bit 4:2:2 (`VIDEO_FORMAT_I422`), BT.709 limited range, at the output size, which is what `RawVideoFrame` holds and what the editor and `clip-export` assume. `raw_video` copies the three planes without their row padding.
- **Settings and start**: It is not tied to **Start Streaming**: the output is created with the five `moqt_service` settings as its own and is started and stopped on its own, as OBS's virtual camera is. Streaming H.264 and HTJ2K at once needs two namespaces.
- **Threads**: `raw_video` runs on OBS's video thread and never waits: it queues the frame on a two-frame queue, and a frame that finds it full counts as a dropped frame. A publish task feeds `EncodePipeline` (three encoder threads, see [`transcode/architecture.md`](../transcode/architecture.md)) and writes each frame to `full` and to the `proxy` `RenditionTrack`; a broadcast error stops the output with `OBS_OUTPUT_DISCONNECTED`.
- **Clock**: The first frame's OBS timestamp is zero; every frame is a keyframe of its own codestream, and a group starts every second.
- **Size**: The output size must scale down by 4 to an even width (1920x1080 and 1280x720 do); another size fails the start with the reason.

## Testing
- Unit and property tests cover `media_input` and `publish_settings` ([proptest.md](proptest.md)); unit tests cover `raw_video_input`.
- The libobs callbacks are checked by running OBS itself: an isolated OBS (`CFFIXED_USER_HOME` on macOS) with a prepared profile, `--startstreaming`, obs-websocket for stop and start, and `moq-cli subscribe` decoding the received video.

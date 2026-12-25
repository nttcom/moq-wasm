# moq-wasm (Rust)

Async Rust SDK for Media over QUIC Transport (MoQT) relays, matching the [JavaScript](https://github.com/nttcom/moq-wasm/blob/master/sdk/js/README.md) and [Python](https://github.com/nttcom/moq-wasm/blob/master/sdk/python/README.md) SDKs. Clients offer draft-18 first, then draft-14.

## What's included

| Module               | Use for                                                                               |
| -------------------- | ------------------------------------------------------------------------------------- |
| `moq_wasm::*`        | `connect`, `Session` (derefs to `moqt::client::Session`), raw tracks, token refresh   |
| `moq_wasm::e2ee`     | End-to-end encryption keys, key rotation signal, and `E2eeError`                      |
| `moq_wasm::media`    | MSF broadcasts (`create_broadcast`, `watch_broadcasts`), `MediaSource`, `EventTimeline` |
| `moq_wasm::robotics` | Robot-room arbiter and action/state tracks (`run_robot`, `offer_actions`)             |
| `moq_wasm::telemetry` | A `tracing` layer and stats hooks that send logs, spans and metrics to telemetry      |

## Install

```toml
[dependencies]
moq-wasm = { git = "https://github.com/nttcom/moq-wasm", tag = "rust-sdk-v0.3.1" }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
anyhow = "1"
serde_json = "1" # needed for the media broadcast example
```

Requires `tokio` and a C compiler (for `aws-lc-sys`; cross-compilation requires a target C toolchain). Tested on Linux x86_64/aarch64 and macOS arm64 with Rust 1.100.

## Quickstart: Send and receive a message

Start a local relay with `make relay`, then run this example passing `services/relay/keys/cert.pem` — it prints `hello` (subscribe before writing because live subscriptions receive objects published afterwards):

```rust,no_run
use moq_wasm::{CertificateVerification, ConnectOptions};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cert = std::env::args_os().nth(1).expect("pass the relay certificate path");
    let options = ConnectOptions {
        certificate_verification: CertificateVerification::TrustedCertificates(cert.into()),
        ..Default::default()
    };
    let url = "moqt://127.0.0.1:4433";
    let publisher = moq_wasm::connect(url, options.clone()).await?;
    let subscriber = moq_wasm::connect(url, options).await?;
    let namespace = ["anon", "room"];

    let writer = publisher.publish_track(&namespace, "chat", Default::default()).await?;
    publisher.announce(&namespace).await?;
    let messages = subscriber.subscribe(&namespace, "chat", Default::default()).await?;
    writer.write_group("hello".into()).await?;
    let message = messages.next().await?.expect("track ended before the message");
    println!("{}", std::str::from_utf8(&message.payload)?);

    subscriber.close().await;
    publisher.close().await;
    Ok(())
}
```

Use `moqt://` for raw QUIC or `https://` for WebTransport.

## Publish a media broadcast

Register any static tracks or event timelines on the `BroadcastBuilder`, call `announce()`, then add a `MediaSource` and push pre-encoded frames (H.264, H.265, VP8, VP9, AV1, AAC, Opus). The SDK publishes LOC tracks and an MSF catalog readable by the browser and Python SDKs (it does not encode or decode):

```rust,no_run
use moq_wasm::{Retention, media::{self, MediaSourceOptions}};
use serde_json::json;
use std::time::Duration;

# async fn run(session: &moq_wasm::Session, access_unit: Vec<u8>, timestamp_micros: u64) -> anyhow::Result<()> {
let builder = media::create_broadcast(session, &["anon", "room", "robot-1"]);
let events = builder
    .event_timeline("events", Retention::For(Duration::from_secs(3600)))
    .await?;
let broadcast = builder.announce().await?;

let camera = broadcast.add_media_source(MediaSourceOptions::new("camera"));
camera.configure_video("avc1.42e01f")?;
camera.push_video(access_unit, timestamp_micros)?; // one Annex B access unit; keyframes open a new group
events.append(&json!({"T": 0, "data": "started"})).await?;

broadcast.close().await?;
# Ok(())
# }
```

To publish an H.264/H.265 Annex B byte stream (e.g. an encoder's stdout), cut it into access units with `media::AnnexBSplitter` (`push` each chunk read, `finish` at the end).

To suppress background noise in a microphone before your Opus encoder, run each channel of 48 kHz PCM through its own `media::NoiseSuppressor` (RNNoise). `process` replaces the samples, in `-1.0..=1.0`, with the denoised ones 10 ms behind:

```rust
use moq_wasm::media::NoiseSuppressor;

let mut suppressor = NoiseSuppressor::new();
let mut samples = vec![0.0_f32; 960]; // 20 ms of one channel at NoiseSuppressor::SAMPLE_RATE
suppressor.process(&mut samples);
```

## Frame microphone audio

To feed microphone PCM to your Opus encoder, push each captured block with its capture time to `media::AudioFramer`. It returns fixed-length frames with their capture time and LOC audio level, and keeps the time right after samples are lost. Do not count frames for the timestamp: every loss would leave the audio further behind the video. The SDK does not encode or decode:

```rust,no_run
use moq_wasm::media::{self, AudioFormat, AudioFramer, MediaSourceOptions};
use std::time::Duration;

# async fn run(session: &moq_wasm::Session, captured: &[(u64, Vec<f32>)]) -> anyhow::Result<()> {
let broadcast = media::create_broadcast(session, &["anon", "room"]).announce().await?;
let audio = broadcast.add_media_source(MediaSourceOptions::new("microphone"));
audio.configure_audio("opus", 48_000, 1, None)?;
let mut framer = AudioFramer::new(
    AudioFormat { sample_rate: 48_000, channels: 1 },
    Duration::from_millis(20),
);
let encode = |pcm: &[f32]| -> Vec<u8> { vec![0; pcm.len() / 12] }; // your Opus encoder

for (capture_micros, samples) in captured {
    for frame in framer.push(*capture_micros, samples) {
        audio.push_audio(encode(&frame.samples), frame.timestamp_micros, Some(frame.level))?;
    }
}
# Ok(())
# }
```

## Watch and follow broadcasts

`media::watch_broadcasts` spawns a handler for each remote broadcast under a prefix (skipping this session's own) and aborts it on withdrawal; a republished namespace starts its next handler only after the old handler has ended. `RemoteBroadcast` reads the MSF catalog, follows tracks across restarts, and reads retained event timelines:

```rust,no_run
use moq_wasm::media::{self, EventTimelineOptions, FollowOptions, TrackQuery, WatchOptions};

# async fn run(session: &moq_wasm::Session) -> anyhow::Result<()> {
media::watch_broadcasts(session, &["anon", "room"], WatchOptions::default(), |remote| async move {
    let mut catalogs = remote.catalogs().await?;
    if let Some(catalog) = catalogs.next().await? {
        let audio = catalog.select(&TrackQuery { role: Some("audio"), ..Default::default() });
        println!("{:?} offers {:?}", remote.namespace(), audio.map(|track| &track.name));
    }
    let mut events = remote.event_timeline("events", EventTimelineOptions::default())?;
    let mut status = remote.follow("status", FollowOptions::default())?; // optional track if the publisher adds one
    loop {
        tokio::select! {
            record = events.next() => println!("event {record}"),
            object = status.next() => println!("status {} bytes", object.payload.len()),
        }
    }
})
.await?;
# Ok(())
# }
```

See [`examples/rust/moq-broadcast`](https://github.com/nttcom/moq-wasm/blob/master/examples/rust/moq-broadcast/README.md) for a complete runnable publisher and watcher.

## Receive only some objects (Range Filters)

On draft-23 (`ConnectOptions::versions`) the relay sends a subscriber only the objects that pass `SubscribeOptions::range_filters` (also `GroupStartOptions::range_filters` and `Session::fetch_filtered`). Filters with one SetID must all pass; an object is sent when one set passes.

```rust
use moq_wasm::{FilterTarget, RangeFilter, RangeFilters};

# fn filters() -> anyhow::Result<()> {
// A thumbnail: only keyframes, which are Object 0 of their group.
let keyframes = RangeFilters::new(vec![RangeFilter::new(0, FilterTarget::ObjectId, vec![0..=0])?])?;
// Only audio at -40 dBov or louder: LOC AUDIO_LEVEL (0x0C) is -dBov in the low 7 bits and 0x80 for voice.
let loud = RangeFilter::new(0, FilterTarget::ObjectProperty(0x0C), vec![0..=40, 0x80..=0x80 + 40])?;
# Ok(())
# }
```

`Subscription::update_range_filters` takes the whole list to be in force. A relay cannot see AUDIO_LEVEL on an end-to-end encrypted track. Without draft-23, or against a relay that allows no filters, the request fails with `RequestFailure::RangeFiltersUnsupported`; nothing is received unfiltered instead.

## End-to-end encryption

Attach `NamespaceKeys` to a broadcast to encrypt every object, and to a `RemoteBroadcast` to decrypt one. Both require MoQT draft-18. Rotate by adding the new key on every endpoint before switching the sender's active send key:

```rust,no_run
use moq_wasm::{
    e2ee::{CipherSuite, KeyId, NamespaceKeys, TrackBaseKey},
    media::{self, MediaSourceOptions},
};
use tokio::sync::broadcast::error::RecvError;

# async fn run(publisher: &moq_wasm::Session) -> anyhow::Result<()> {
let suite = CipherSuite::Aes128GcmSha256_128;
let keys = NamespaceKeys::new(KeyId::new(1), TrackBaseKey::from_bytes(suite, &[1; 16])?);
keys.add_key(KeyId::new(2), TrackBaseKey::from_bytes(suite, &[2; 16])?);
keys.set_send_key(KeyId::new(2))?;

let mut rotations = keys.key_rotation_needed();
tokio::spawn(async move {
    loop {
        match rotations.recv().await {
            Ok(event) => eprintln!(
                "rotate key {} for {}/{}",
                event.key_id.get(),
                event.track.namespace(),
                event.track.track_name()
            ),
            Err(RecvError::Lagged(_)) => continue,
            Err(RecvError::Closed) => break,
        }
    }
});

let builder = media::create_broadcast(publisher, &["anon", "room"]).with_keys(keys.clone())?;
let broadcast = builder.announce().await?;
let camera = broadcast.add_media_source(MediaSourceOptions::new("camera"));
camera.configure_video("vp8")?;
# let _ = (broadcast, camera);
# Ok(())
# }
```

`Lagged` means signals were dropped, so the handler should rotate the current send key rather than rely on having seen every track. On the subscriber, `remote.with_keys(keys)` decrypts `catalogs()`, `follow()` and `event_timeline()`; undecryptable objects are dropped.

## A robot

`robotics::run_robot` runs the robot side of a [robot room](https://github.com/nttcom/moq-wasm/blob/master/docs/architecture/robotics/architecture.md) on `<room>/robot`: it publishes `state`, `control`, and `episode`, reads `action` from operators (`<room>/operators/<id>`) and policy (`<room>/bots/policy`), and yields one command at a time (holding when nobody drives, actions stop, or the session ends):

```rust,no_run
use moq_wasm::{media, robotics::{self, ArbiterConfig, Command}};

# fn apply(_: u64, _: &[f64]) {}
# fn hold() {}
# async fn run(session: &moq_wasm::Session) -> anyhow::Result<()> {
let broadcast = media::create_broadcast(session, &["anon", "lab", "robot"])
    .announce()
    .await?;
let mut robot = robotics::run_robot(session, &broadcast, ArbiterConfig::default()).await?;
let episode = robot.start_episode("put the cup on the tray".to_string(), false).await?;
while let Some(command) = robot.next_command().await {
    match command {
        Command::Apply { at_ms, values, .. } => apply(at_ms, &values),
        Command::Hold(_) => hold(),
    }
}
# let _ = episode;
# Ok(())
# }
```

## Authentication & session lifecycle

Pass a JWT in `ConnectOptions::token`. With `refresh_token`, the SDK requests a fresh token 5 minutes before `exp`, or halfway through a shorter lifetime, and gives each request 30 s. A failed request, a token of another app or one that does not expire later, or a token the relay refuses is retried every 30 s (sooner near `exp`) until the token expires:

```rust,no_run
use moq_wasm::{ConnectOptions, RefreshToken, SessionEnd};

async fn later_token(current: String) -> anyhow::Result<String> {
    // Request a fresh JWT with a later `exp` for the same app from your app server.
    // Returning the unchanged token or Err counts as a failed refresh.
    let _ = current;
    anyhow::bail!("replace with a call to your token endpoint")
}

# async fn work(_: &moq_wasm::Session) -> anyhow::Result<()> { Ok(()) }
# async fn run(jwt: String) -> anyhow::Result<()> {
let session = moq_wasm::connect(
    "https://relay.example:4433",
    ConnectOptions {
        token: Some(jwt),
        refresh_token: Some(RefreshToken::new(later_token)),
        ..Default::default()
    },
)
.await?;

tokio::select! {
    result = work(&session) => result?,
    end = session.closed() => match end {
        SessionEnd::ConnectionLost(close) => eprintln!("relay lost: {close}"),
        SessionEnd::TokenExpired => eprintln!("token expired"),
        _ => {}
    },
}
# Ok(())
# }
```

The session follows `GOAWAY` and reconnects for up to 60 s automatically, restoring its namespaces and subscriptions. `session.closed()` resolves on unrecoverable connection loss, token expiry, or `session.close()`.

## Logging & client telemetry

The SDK logs through [`tracing`](https://docs.rs/tracing); install your own subscriber (e.g. `tracing-subscriber`). To send the logs and spans to an observability server's `/api/client-telemetry`, as the JavaScript and Python SDKs' `telemetry` option does, add `moq_wasm::telemetry::layer` to it before connecting. Records under a session (its own tasks, and futures passed to `session.scoped`) carry the session's latest token, so the server files them under its app; records outside any session are sent without a token:

```rust,no_run
use moq_wasm::telemetry::{self, TelemetryOptions};
use tracing_subscriber::{Layer, filter::LevelFilter, layer::SubscriberExt, util::SubscriberInitExt};

# async fn work(_: &moq_wasm::Session) -> anyhow::Result<()> { Ok(()) }
# async fn run(options: moq_wasm::ConnectOptions) -> anyhow::Result<()> {
let (telemetry_layer, telemetry) = telemetry::layer(TelemetryOptions {
    url: "https://observability.example".to_string(),
    page: "my-robot".to_string(),
});
tracing_subscriber::registry()
    .with(telemetry_layer.with_filter(LevelFilter::INFO))
    .init();

let session = moq_wasm::connect("https://relay.example:4433", options).await?;
let result = session.scoped(work(&session)).await;
telemetry.flush().await; // reports go every 10 s; send the rest before exiting
result
# }
```

To send player or audio publisher stats too, as the JavaScript SDK does for its own players and publishers, register a closure that samples them; each report calls it once under the session's latest token, so no timer is needed. `track_namespace` is joined with `/`, and dropping the returned handle stops the samples. A panicking closure is logged and stops being sampled without affecting other registrations:

```rust,no_run
use moq_wasm::telemetry::{
    self, AudioInputStatValues, AudioPublisherStatValues, PerMediaKind, PlayerStatValues,
    TelemetryOptions,
};
use tracing_subscriber::{Layer, filter::LevelFilter, layer::SubscriberExt, util::SubscriberInitExt};

# async fn run(session: moq_wasm::Session) -> anyhow::Result<()> {
let (telemetry_layer, telemetry) = telemetry::layer(TelemetryOptions {
    url: "https://observability.example".to_string(),
    page: "my-robot".to_string(),
});
tracing_subscriber::registry()
    .with(telemetry_layer.with_filter(LevelFilter::INFO))
    .init();

let _player = telemetry.report_player_stats(
    &session,
    &["anon".to_string(), "room".to_string()],
    "camera",
    || PlayerStatValues {
        viewer_delay_ms: Some(120.0),
        received_kbps: PerMediaKind {
            video: Some(1500.0),
            audio: None,
        },
        ..Default::default()
    },
);
let _publisher = telemetry.report_publisher_stats(
    &session,
    &["anon".to_string(), "room".to_string()],
    "mic",
    || AudioPublisherStatValues {
        encoded_kbps: Some(64.0),
        input: AudioInputStatValues {
            frames_per_second: Some(100.0),
            sample_rate: Some(48_000.0),
            number_of_channels: Some(1.0),
            ..Default::default()
        },
    },
);
telemetry.flush().await;
# Ok(())
# }
```

## Design

- Architecture & internals: [docs/architecture/moq-wasm/sdk.md](https://github.com/nttcom/moq-wasm/blob/master/docs/architecture/moq-wasm/sdk.md).

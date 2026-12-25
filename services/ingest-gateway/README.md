# ingest-gateway

Bridges external media into a MoQT relay as MSF broadcasts ([`crates/broadcast`](../../crates/broadcast/README.md)). Design: [architecture.md](../../docs/architecture/ingest-gateway/architecture.md).

| Subcommand | Source |
| --- | --- |
| `listen` | Listens for RTMP, RTMPS, SRT, and RTP pushes (one broadcast per stream) |
| `pull` | Pulls an RTSP stream or an ONVIF camera's profiles (and executes subscribed PTZ commands for ONVIF) |

Both subcommands share `--moqt-url`, `--auth-token` (`MOQT_AUTH_TOKEN`), `--temporary-apps-url` (`TEMPORARY_APPS_URL`), and `--insecure-skip-tls-verify`. With `--temporary-apps-url`, a temporary app's token (`temp-…` root) is renewed at that [`temporary-apps`](../temporary-apps) service before it expires, so a stream or camera keeps publishing past the token's hour.

## `listen`

Run each command in its own terminal from the repository root, then watch `anon/live/test` in [Live Viewer](../../examples/browser/examples/live-viewer/README.md):

```shell
make relay
make ingest-gateway
make ffmpeg-srt
```

Each input is enabled only when its flag is passed (at least one required); `make ingest-gateway` enables RTMP (`0.0.0.0:1935`) and SRT (`0.0.0.0:9000`).

| Input | Flag | Namespace |
| --- | --- | --- |
| RTMP | `--rtmp-addr` | URL app name: `rtmp://host:1935/anon/live/test/<key>` |
| RTMPS | `--rtmps-addr` with `--tls-cert` and `--tls-key` (PEM files) | URL app name: `rtmps://host/anon/live/test/<key>` |
| SRT | `--srt-addr` | Stream ID (`anon/live/test` or `#!::r=anon/live/test,m=publish`); default `anon/srt/live` |
| RTP | `--rtp-sdp` (`make ingest-gateway-rtp`) | `--rtp-namespace` (CLI default `anon/rtp/live`; `make ingest-gateway-rtp` passes `anon/live/test`) |

The container image runs as uid 65532, so the files a `docker run` mounts (`--tls-cert`, `--tls-key`, the registry file) must be readable by that user.

`--max-connections` (default 256, at least 1) is how many connections RTMP and RTMPS serve at once together, and SRT on its own. Past it, RTMP and RTMPS close the new connection and SRT rejects the caller as overloaded. An RTMP or RTMPS connection is closed 10 s after it connects unless it is publishing, and publishes at most 4 streams: a further `publish` is answered with `NetStream.Publish.Denied`. It is also closed at its 1,025th `createStream` (one is sent per stream an encoder starts) and at its 65th RTMP chunk stream. An SRT caller that sends no data for 10 s, once its relay session is open, is dropped.

Publishers without a token can only use `anon/**`. A stream publishes under another root, such as a temporary app's, by carrying a token that replaces `--auth-token`:

| Input | Token | Example |
| --- | --- | --- |
| RTMP, RTMPS | The stream key, when it is a JWT | OBS server `rtmps://host/temp-…/live/test`, key `<token>` |
| SRT | The `s` key of the access control stream ID | `srt://host:9000?mode=caller&streamid=%23!::r=temp-…/live/test,m=publish,s=<token>` |

The token never appears in logs. Plaintext RTMP sends the stream key and its token unencrypted, so publish with a token over RTMPS or SRT.

### Stream keys

Encoders such as OBS and ffmpeg can publish with a stream key the console issues (`streamKeys` in the [app registry](../../docs/architecture/app-registry/architecture.md)) instead of a token. The gateway looks the key up in the registry named by `INGEST_GATEWAY_REGISTRY_FILE`, or by `INGEST_GATEWAY_REGISTRY_BUCKET` and `INGEST_GATEWAY_REGISTRY_OBJECT` (default `registry.json`) on Cloud Storage; without a registry it refuses every stream key.

| Input | Encoder settings |
| --- | --- |
| RTMPS | Server `rtmps://host/live` (the app name is ignored), stream key `<keyId>.<secret>` |
| SRT | `srt://host:9000?streamid=%23!::u=<keyId>,m=publish&passphrase=<secret>`, any `pbkeylen` |

- **Where it publishes**: to `<appId>/<namespace>` of the key, with a 10-minute token the gateway signs with the app secret (`publish` limited to the key's namespace) and signs again from the registry 5 minutes before it expires.
- **Secret on the wire**: only inside TLS over RTMPS; SRT encrypts with it as the passphrase and never sends it. Plaintext RTMP refuses stream keys.
- **Refusals**: a wrong secret, an unknown or malformed key, or a missing registry refuses the publish (RTMP answers `NetStream.Publish.Denied` and closes the connection; SRT rejects the caller). The gateway reads the registry at most once every 5 seconds, so a new key works and a deleted one is refused within 5 seconds. A deleted key that is publishing stops within 10 minutes and 5 seconds, when the relay ends the session at its token's expiry and the gateway closes the RTMP connection or drops the SRT caller.

| Variant | Effect |
| --- | --- |
| `INGEST_GATEWAY_MOQT_URL=https://relay.example.com:443 make ingest-gateway` | Target another relay |
| `make ingest-gateway-transcode` | Add `video_720p`/`480p`/`360p` renditions (requires GStreamer; see [`crates/transcode`](../../crates/transcode/README.md)) |
| `make ingest-gateway-stats` | Print QUIC stats every second |
| `make ingest-gateway-rtp` | Also ingest the RTP SDP at `INGEST_GATEWAY_RTP_SDP` (default `assets/rtp.sdp`) |
| `make ingest-gateway-rtmps` | Also listen for RTMPS on `0.0.0.0:1936` with the certificate `make relay` writes to `services/relay/keys` |

### Test streams

All commands publish to `anon/live/test`:

| Command | Source |
| --- | --- |
| `make ffmpeg-rtmp` | Test pattern + 1 kHz tone over RTMP |
| `make ffmpeg-rtmps` | The same over RTMPS to `localhost:1936`, trusting the local relay's certificate |
| `make ffmpeg-rtp` | Test pattern + tone over RTP (writes `assets/rtp.sdp`; start before `make ingest-gateway-rtp`) |
| `make ffmpeg-srt-bbb-local` | Looped Big Buck Bunny to `localhost:9000` |
| `make ffmpeg-srt-bbb-remote` | Big Buck Bunny to `ingest.moqt.research.skyway.io:9000` (no local relay needed) |

Big Buck Bunny (263 MiB) downloads to `assets/bbb/` on first use ((c) 2008 Blender Foundation | www.bigbuckbunny.org, [CC BY 3.0](https://creativecommons.org/licenses/by/3.0/)).

### RTP ports and sender reports

Open each SDP `m=` section's RTP port and its RTCP port. The RTCP port is the RTP port with `a=rtcp-mux`, the port named by `a=rtcp:<port>` when present, and RTP port + 1 otherwise (for `make ffmpeg-rtp`: RTP 5004/5006 and RTCP 5005/5007). RTCP sender reports align audio and video of one sender; a sender that sends no reports starts each stream up to 1 s later and its streams are not aligned.

### Behaviour

- On MPEG-TS or RTP packet loss, frames drop until the next keyframe (logged at `WARN`).
- An RTP stream ends after 5 s without an RTP datagram or on SSRC change; RTCP datagrams neither start nor keep a stream alive.
- When the relay refuses the RTP stream's token or namespace, the gateway drops its datagrams for 5 s before it tries the relay again (one `WARN` per refusal); when a relay session fails to open, or fails within 5 s of opening, it drops them for 250 ms, doubling with each further failure up to 5 s.
- `RUST_LOG=info,broadcast::delivery=debug make ingest-gateway` logs one line per sample as it enters the publisher and as it is sent to the relay, which Live Viewer's delivery check compares.

For all CLI flags, run `cargo run -p ingest-gateway -- listen --help`.

## `pull`

Pulls a direct RTSP URL (`--rtsp-url`) or an ONVIF camera's profiles (`--onvif-ip`, enabling PTZ control). At least one is required; passing both publishes `--rtsp-url` as profile 1 while keeping ONVIF PTZ active. Run on a network that can reach the camera.

### Setup

Requires GStreamer with `-good` and `-bad` plugins (`brew install gstreamer` on macOS; `pkg-config`, `libgstreamer1.0-dev`, `libgstreamer-plugins-base1.0-dev`, `gstreamer1.0-plugins-good`, `gstreamer1.0-plugins-bad` on Debian/Ubuntu):

```shell
cp .env.example .env    # set ONVIF_IP, ONVIF_USERNAME, ONVIF_PASSWORD, MOQT_URL
make onvif
```

Each profile starts its RTSP pull lazily when the first viewer subscribes to `catalog` or a track. Override the relay URL with `ONVIF_MOQT_URL`.

### Tracks

Published as one MSF broadcast ([`crates/broadcast`](../../crates/broadcast/README.md)):

| Role | Namespace | Track |
| --- | --- | --- |
| Catalog | `anon/onvif/client` | `catalog` |
| Video (profile N) | `anon/onvif/client` | `video/profile_N` (LOC), `video/profile_N_cmaf` (CMAF) |
| Audio (profile N) | `anon/onvif/client` | `audio/profile_N` (LOC: G.711 A-law, AAC, Opus), `audio/profile_N_cmaf` (CMAF: AAC only) |
| PTZ commands (subscribed, `--onvif-ip` only) | `anon/onvif/viewer` | `command` (one JSON object per subgroup stream) |

Profile indices start at `1` in ONVIF profile order (`--rtsp-url` is profile 1). Customize names with `--publish-namespace`, `--command-namespace`, `--video-track`, `--audio-track`, and `--command-track`.

### CLI

```shell
# Direct RTSP stream (no PTZ)
cargo run -p ingest-gateway -- pull \
  --rtsp-url rtsp://user:secret@192.168.11.45:554/stream1 \
  --moqt-url https://127.0.0.1:4433 --insecure-skip-tls-verify

# ONVIF camera (media profiles + PTZ)
cargo run -p ingest-gateway -- pull \
  --onvif-ip 192.168.11.45 --onvif-username admin --onvif-password secret \
  --moqt-url https://127.0.0.1:4433 --insecure-skip-tls-verify
```

| Option | Meaning |
| --- | --- |
| `--rtsp-url` | Publish a direct RTSP URL as profile 1 instead of querying ONVIF profiles |
| `--onvif-ip`, `--onvif-username`, `--onvif-password` | ONVIF camera address and credentials (enables PTZ) |
| `--moqt-url` | MoQT relay URL |
| `--auth-token` | Token presented to the relay; a temporary app's is renewed with `--temporary-apps-url` (`make onvif` passes `ONVIF_AUTH_TOKEN` and `ONVIF_TEMPORARY_APPS_URL`) |
| `--insecure-skip-tls-verify` | Skip TLS verification (local dev only) |
| `--dump-keyframe[=PATH]` | Dump profile 1's first keyframe payload for `ffprobe` |

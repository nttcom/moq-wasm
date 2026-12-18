# `ingest-gateway` Architecture

## Status
Living document. Update alongside any change to ingest flow or packet-loss handling.

## Scope
`services/ingest-gateway` ingests external media protocols and publishes them to a MoQT relay via `crates/broadcast` (track layout in [`broadcast/architecture.md`](../broadcast/architecture.md)).

Subcommands split by connection direction (not protocol), matching deployment placement:

| Subcommand | Module | Role & deployment |
| --- | --- | --- |
| `listen` | `listen` | Server: accepts pushed RTMP, RTMPS, SRT, and RTP streams; opens one `Broadcast` per stream. Deployed where publishers can reach its ports. |
| `pull` | `pull` | Client: pulls one RTSP stream or ONVIF camera's profiles into one `Broadcast`. Deployed next to the camera. |

`main` initializes telemetry under service name `ingest-gateway` and flattens shared `RelayArgs` (`--moqt-url`, `--auth-token`, `--temporary-apps-url`, `--insecure-skip-tls-verify`) into both subcommands.

```mermaid
flowchart LR
    subgraph listen["listen (push server)"]
        RTMP["RTMP / RTMPS (FLV)"] --> Demux["mediapack demuxers"]
        SRT["SRT (MPEG-TS)"] --> Demux
        RTP["RTP (SDP)"] --> Demux
        Demux --> IP["IngestPublisher"]
        IP --> Transcode["crates/transcode (blocking thread)"]
    end
    subgraph pull["pull (camera client)"]
        ONVIF["ONVIF (profiles + PTZ)"] --> RTSP["GStreamer RTSP + ArrivalClamp"]
    end
    IP --> Broadcast["crates/broadcast"]
    Transcode --> Broadcast
    RTSP --> Broadcast
    Broadcast --> Relay["MoQT Relay"]
```

## `listen`

Each input runs only when its CLI flag (`--rtmp-addr`, `--rtmps-addr`, `--srt-addr`, `--rtp-sdp`) is provided. Each owns its transport and feeds `mediapack::MediaEvent`s into `IngestPublisher` (supporting RTMP/FLV, SRT/MPEG-TS, and plain RTP for H.264, AAC, Opus, and G.711 A-law via SDP).

- **Non-blocking startup**: Nothing on the input task may block before the first sample push because `broadcast` anchors the capture origin at that push unless the sample carries its arrival time. Blocking delays the origin and stamps queued backlog into the future. So each stream's relay session opens before its media is read: an SRT caller is accepted and an RTMP publish answered only once the session is up (an unreachable relay leaves the SRT caller unanswered and rejects the RTMP publish with `NetStream.Publish.Failed`); an RTP stream stamps each datagram on receipt, keeps the datagram that started it, and publishes the backlog that queued while its session opened with those arrival times.
- **RTMPS**: `--rtmps-addr` wraps each accepted TCP stream in TLS (a `tokio-rustls` `TlsAcceptor` over the PEM files of `--tls-cert` and `--tls-key`, see [tokio-rustls.md](../decisions/tokio-rustls.md)) and then runs the same RTMP code, which is generic over the byte stream. The TLS handshake gets its own idle timeout, as the RTMP handshake does, so a silent client cannot hold a task. A peer that closes before sending a byte is a TCP health check, not a failure. `--rtmp-addr` keeps plaintext RTMP, which exposes stream keys and their tokens ("Stream Tokens"); either or both run.
- **Transcoding**: Built on a blocking thread with a bounded input queue that drops excess video samples. `IngestPublisher` writes each source sample before handing it to the transcoder, ensuring the source keyframe's group ID exists when renditions look it up (see "Group alignment" in [`broadcast/architecture.md`](../broadcast/architecture.md)).

### SRT & MPEG-TS Loss Handling
- **4 MiB UDP receive buffer**: Keyframes arrive as multi-hundred-kilobyte bursts within milliseconds; `srt-tokio`'s 64 KiB default overflows whenever scheduling stalls.
- **Keyframe recovery**: The MPEG-TS demuxer tracks continuity counters. On loss, it drops the damaged frame and all dependent frames until the next keyframe rather than publishing corrupt frames. Each loss logs a `WARN`; SRT stats log at stream end.

### RTP Sessions
- **Sockets & demuxer**: One RTP UDP socket per SDP `m=` section (joining multicast if `c=` is multicast), each with a 4 MiB receive buffer ([socket2.md](../decisions/socket2.md)), all feeding one `rtp::Demuxer` keyed by payload type. Out-of-band SDP parameter sets seed the demuxer so the first keyframe decodes immediately. RTCP is received on the RTP port when the section has `a=rtcp-mux` (RFC 5761; datagrams are told apart by the second octet per §4), on `a=rtcp:<port>` (RFC 3605) when present, otherwise on the RTP port + 1 (RFC 3550 §11), with the same multicast joins as RTP. If an RTCP port is another stream's RTP port or cannot be bound, the listener logs one `WARN` and continues without sender reports.
- **Sender report alignment**: Every RTP and RTCP datagram carries its receipt time into the demuxer. Each stream waits up to 1 s from its own first packet for a matching RTCP sender report; the first released stream fixes the timeline and later streams with reports are offset by their captured wall-clock difference (details in [`mediapack/architecture.md`](../mediapack/architecture.md)). A sender that sends no reports starts each stream up to 1 s later and its streams are not aligned.
- **Stream lifecycle**: Starts on the first RTP datagram and ends after 5 s without an RTP datagram or when an RTP datagram arrives with a new SSRC (a restarted sender picks new sequence numbers and timestamps). RTCP datagrams never start a broadcast, reset the idle timeout, or count as a restart. Either condition closes the current `Broadcast` and opens a fresh one under the same namespace.
- **Reordering & loss**: Reorders packets per stream and declares a gap after 200 ms of newer packets. Damaged frames drop until the next keyframe (logged at `WARN`).

### Namespaces
All defaults stay under `anon/**` because relays admit tokenless publishers only there:

| Protocol | Namespace source | Default |
| --- | --- | --- |
| SRT | Stream ID `r=` resource (`#!::r=anon/live/test,m=publish`) or plain path | `anon/srt/live` |
| RTMP | URL app name + all `/`-separated stream key segments except the last | — |
| RTP | `--rtp-namespace` | `anon/rtp/live` |

### Stream Tokens
A stream may carry a token that replaces `--auth-token`, so it publishes under that token's root (such as a temporary app's `temp-…`, which the examples' temporary mode uses):

| Protocol | Token source | Why |
| --- | --- | --- |
| SRT | `s` key of the access control stream ID (`#!::r=temp-…/live,m=publish,s=<jwt>`) | The SRT access control syntax's session key, also used for credentials by other SRT servers; a ~200-byte JWT fits the 512-byte stream ID. |
| RTMP | Last stream key segment (the stream name) when it decodes as a JWT | The stream key is RTMP's secret by convention and is never part of the namespace; any other name keeps the tokenless behavior. |

- **One session per stream**: Each RTMP stream (not each TCP connection) and each SRT caller opens its own relay session (`RelayTarget::connect`) with its token, so streams of different apps on one RTMP connection stay apart.
- **Never logged**: Logs carry the namespace only, never the stream ID or stream key.

## `pull`

One process serves one source: `--rtsp-url`, `--onvif-ip`, or both (RTSP overrides camera profiles while ONVIF handles PTZ only). `onvif` encapsulates `GetProfiles`, `GetStreamUri`, and PTZ; the rest of `pull` knows only RTSP URLs.

- **Lazy pull**: Declares a video and audio track per profile in one `Broadcast`, but opens GStreamer RTSP sessions ([gstreamer.md](../decisions/gstreamer.md#ingest-gateway)) only on the first `SUBSCRIBE` to the catalog or any profile track.
- **Reconnects**: Ended RTSP sessions reconnect with 1–30 s backoff, creating a fresh `BroadcastWriter` so restarted timestamps get a new capture origin.
- **Timestamp clamping**: `ArrivalClamp` shifts camera-origin RTSP timestamps so no capture time lies in the future relative to sample arrival ([proptest.md](../decisions/proptest.md#ingest-gateway)).
- **ONVIF PTZ**: `CommandSubscriber` subscribes to `--command-namespace` on the same relay session and forwards commands serially to a PTZ worker thread.
- **Exit**: Process exits when the relay ends all profile tracks or the command subscription closes.

## Token Renewal
`RelayTarget` renews the token in force when it is an unexpired temporary app token and `--temporary-apps-url` is set, via `auth_token::renew_temporary_app_token` (renews within 5 min of expiry, as `recorder` does). Other tokens are presented unchanged until they expire.

`RelayTarget::connect` opens every relay session, one per `listen` stream and the one `pull` shares between its broadcast and PTZ command subscription, and keeps its token, a stream token or `--auth-token`, fresh with `client::Session::keep_token_fresh` when it is renewable; a reconnect after GOAWAY presents the renewed token.

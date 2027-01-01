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
    Registry["App registry (stream keys)"] -.-> listen
    IP --> Broadcast["crates/broadcast"]
    Transcode --> Broadcast
    RTSP --> Broadcast
    Broadcast --> Relay["MoQT Relay"]
```

## `listen`

Each input runs only when its CLI flag (`--rtmp-addr`, `--rtmps-addr`, `--srt-addr`, `--rtp-sdp`) is provided. Each owns its transport and feeds `mediapack::MediaEvent`s into `IngestPublisher` (supporting RTMP/FLV, SRT/MPEG-TS, and plain RTP for H.264, AAC, Opus, and G.711 A-law via SDP).

- **Non-blocking startup**: Nothing on the input task may block before the first sample push because `broadcast` anchors the capture origin at that push unless the sample carries its arrival time. Blocking delays the origin and stamps queued backlog into the future. So an RTMP publish is answered only once its relay session is up and its namespace announced (an unreachable relay rejects it with `NetStream.Publish.Failed`; a token or namespace the relay refuses gets `NetStream.Publish.Denied` and closes the connection), and an RTP stream and an SRT caller (accepted before its relay session opens, see "SRT order") stamp each packet on receipt and publish the backlog that queued while the session opened with those arrival times. An SRT caller's backlog holds at most 1,024 packets (RTP's queue size, about 1.8 s of a 6 Mbps stream) and its relay session gets 10 s to open; past either, the stream ends. Dropping the oldest packets instead would lose the media the caller opened with, and pausing reads would stall srt-tokio's listener for every caller.
- **RTMPS**: `--rtmps-addr` wraps each accepted TCP stream in TLS (a `tokio-rustls` `TlsAcceptor` over the PEM files of `--tls-cert` and `--tls-key`, see [tokio-rustls.md](../decisions/tokio-rustls.md); `moqt::server::ReloadingCertificate` picks up replaced files without a restart) and then runs the same RTMP code, which is generic over the byte stream. The TLS handshake counts toward the publish deadline ("RTMP publish deadline" below), so a silent client cannot hold a task. A peer that closes before sending a byte is a TCP health check, not a failure. `--rtmp-addr` keeps plaintext RTMP, which exposes stream keys and their tokens ("Stream Tokens") and so refuses console stream keys ("Stream Keys"); either or both run.
- **RTMP limits before credentials**: `rml_rtmp` parses every message before the peer has presented a key and bounds neither its size nor its nesting, so `listen::rtmp::chunk_guard::GuardedSession`, which owns the `ServerSession`, follows the chunk headers of every input before parsing it and ends the connection on a message started inside an incomplete one, on a message over 64 KiB (audio and video of an accepted publish excepted), on one with more than 128 AMF0 container marker bytes (which bounds the parser's recursion), and on a Set Chunk Size of 0 or with the top bit set. It also ends the connection at its 1,025th `createStream` and at its 65th chunk stream, since `rml_rtmp` keeps an entry for each one, even before `connect`.
- **Connection limits**: One semaphore of `--max-connections` permits (default 256) covers RTMP and RTMPS, and another SRT, each permit held for the life of the connection. RTMP takes it right after the TCP accept and drops the socket without one; SRT takes it before the credential check and rejects with `Overload` (2402). An SRT caller gives it back when it does not finish the handshake in 10 s, or sends no data for 10 s once its relay session is open.
- **RTMP publish deadline**: So that silent or trickling peers cannot keep the permits, an RTMP connection without a published stream is closed 10 s after it was accepted (the TLS and RTMP handshakes count) or after its last stream was unpublished. Only reads and writes of the connection are bounded by it: a publish that passed its credential check waits for the relay under `moqt`'s own connect and response timeouts.
- **RTMP streams per connection**: Each stream opens its own relay session, so a `publish` on a connection that already has 4 streams is denied before its credential is checked, and the others go on. `rml_rtmp`'s events carry no message stream ID: publishing a new stream key on a stream ID that already publishes leaves the earlier stream (never reported finished) until the connection ends, and it counts toward the 4.
- **Transcoding**: Built on a blocking thread with a bounded input queue that drops excess video samples. `IngestPublisher` writes each source sample before handing it to the transcoder, ensuring the source keyframe's group ID exists when renditions look it up (see "Group alignment" in [`broadcast/architecture.md`](../broadcast/architecture.md)).

### SRT & MPEG-TS Loss Handling
- **4 MiB UDP receive buffer**: Keyframes arrive as multi-hundred-kilobyte bursts within milliseconds; `srt-tokio`'s 64 KiB default overflows whenever scheduling stalls.
- **Listener exit**: If srt-tokio's listener task ends, `run_srt_listener` fails, so the process exits and restarts instead of staying up without SRT.
- **Keyframe recovery**: The MPEG-TS demuxer tracks continuity counters. On loss, it drops the damaged frame and all dependent frames until the next keyframe rather than publishing corrupt frames. Each loss logs a `WARN`; SRT stats log at stream end.

### RTP Sessions
- **Sockets & demuxer**: One RTP UDP socket per SDP `m=` section (joining multicast if `c=` is multicast), each with a 4 MiB receive buffer, all feeding one `rtp::Demuxer` keyed by payload type. Out-of-band SDP parameter sets seed the demuxer so the first keyframe decodes immediately. RTCP is received on the RTP port when the section has `a=rtcp-mux` (RFC 5761; datagrams are told apart by the second octet per §4), on `a=rtcp:<port>` (RFC 3605) when present, otherwise on the RTP port + 1 (RFC 3550 §11), with the same multicast joins as RTP. If an RTCP port is another stream's RTP port or cannot be bound, the listener logs one `WARN` and continues without sender reports. `socket2` sets the buffer size, because Tokio's `UdpSocket` cannot. RTP has no retransmission, so every datagram the kernel drops loses a frame.
- **Sender report alignment**: Every RTP and RTCP datagram carries its receipt time into the demuxer. Each stream waits up to 1 s from its own first packet for a matching RTCP sender report; the first released stream fixes the timeline and later streams with reports are offset by their captured wall-clock difference (details in [`mediapack/architecture.md`](../mediapack/architecture.md)). A sender that sends no reports starts each stream up to 1 s later and its streams are not aligned.
- **Stream lifecycle**: Starts on the first RTP datagram and ends after 5 s without an RTP datagram or when an RTP datagram arrives with a new SSRC (a restarted sender picks new sequence numbers and timestamps). RTCP datagrams never start a broadcast, reset the idle timeout, or count as a restart. Either condition closes the current `Broadcast` and opens a fresh one under the same namespace.
- **Relay refusal**: The listener publishes one stream, under `--rtp-namespace` with `--auth-token`, so a refusal holds the listener and needs no key. When the relay refuses that token or namespace (`relay_target::PublishError::Refused`, the same refusals as in "SRT order"), the listener drops the datagrams that queued during the attempt and every datagram for the next 5 s (`REFUSAL_HOLD`, shared with SRT), and the first RTP datagram after that opens the next relay session: one relay session per 5 s instead of one per datagram. A relay session that fails to open for any other reason (an unreachable relay, `INTERNAL_ERROR`, `TIMEOUT`) drops datagrams the same way for 250 ms, doubling with each further failure up to 5 s, so a relay that is down costs a few relay sessions, not one per datagram. A relay session that fails within 5 s of opening counts as such a failure (as RTSP pull counts a short run), and one that ends cleanly or after longer resets the delay and holds nothing, so after a relay restart the next RTP datagram tries again at once and loses at most 5 s more than the outage.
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

### Stream Keys
A console-issued stream key (`StreamKey` in [`app-registry`](../app-registry/architecture.md)) lets an encoder publish without a JWT. The gateway reads the registry named by `INGEST_GATEWAY_REGISTRY_FILE` or `_BUCKET`/`_OBJECT`, as `sip-gateway` does; without one, every stream key is refused.

| Protocol | Selected by | Secret proven by |
| --- | --- | --- |
| RTMPS | Stream name `<keyId>.<secret>` (`keyId` is `sk_` and 32 lowercase hex digits); app name and other segments ignored | Constant-time comparison with the registry's secret; plaintext RTMP refuses the key, whose secret it would expose |
| SRT | `u=<keyId>` of the access control stream ID; other `u` values are ignored | The SRT handshake: the caller must encrypt with the secret as its passphrase |

- **One credential shape**: Each protocol parses its stream key or stream ID into `Credential` (none, JWT, stream key, malformed stream key) and calls `Credential::admit` once. It returns an `Admission`: the namespace, the `SessionToken` `RelayTarget::connect` presents (`--auth-token`, the carried JWT, or a gateway-signed token with its refresh), and the SRT passphrase. Refusals (`Refusal`) are logged with `stream_key_id`, never the secret. A name or `u` that starts with `sk_` but holds no well-formed key ID is a malformed stream key, refused without its text: a mistyped key (`<keyId>-<secret>`, an RTMP key pasted into `u`) may carry its secret, so `stream_key_id` only ever holds a well-formed public ID.
- **Signed token**: `Claims::issued(appId, publish = key namespace)` signed with the app secret, valid 10 minutes; the broadcast namespace is `<appId>/<namespace>`.
- **Registry cache**: `StreamKeys` reads the registry (a Cloud Storage GET in production) at most once per 5 s; concurrent lookups wait for that one read. Refused attempts and token refreshes share the snapshot.
- **SRT order**: Every caller, with or without a stream key, is accepted before its relay session opens, so a caller retrying a handshake the listener refuses (a wrong passphrase, or encryption on a stream without a stream key; libsrt retries every few tens of milliseconds) opens no relay session. A relay session that fails or does not open in time drops the accepted caller instead of leaving it unanswered, and libsrt reconnects at once. So when the relay refuses the stream's credential, closing at `CLIENT_SETUP` or answering `PUBLISH_NAMESPACE` (which `IngestOptions::publisher` sends before it returns) with `UNAUTHORIZED` or `EXPIRED_AUTH_TOKEN`, the listener holds the caller's stream ID for 5 s and rejects a caller with it before `accept`: a caller retrying one attempt after another costs one relay session per 5 s instead of one per retry, and a fix that keeps the stream ID (a namespace granted in the registry) waits at most as long as the registry cache. Callers that were already opening a relay session when the hold began can still be refused during it; their refusals keep the hold's end. Any other failure holds nothing, so callers return as soon as the relay recovers: an unreachable relay, one that does not answer in time, `INTERNAL_ERROR` (the relay could not verify the token or register the namespace route), or a `TIMEOUT` answer. `moqt::client::ConnectError` and `broadcast::AnnounceError` carry the code to `relay_target::PublishError::Refused`; the hold keeps only stream IDs and their ends. At most 1,024 stream IDs are held; a refusal past that is not. The order cannot depend on whether the caller encrypts: before `accept`, srt-tokio's `ConnectionRequest::key_size` is `Unspecified` for libsrt's default `pbkeylen`. The listener leaves its key size `Unspecified` and adopts the one in the caller's key material, so any `pbkeylen` connects.
- **Revocation**: `TokenKeeper` refreshes 5 minutes before expiry by re-reading the registry and signing with the current app secret, so a rotated secret takes over at the next refresh. A deleted key fails every refresh, and the relay closes the session at the token's `exp` (`EXPIRED_AUTH_TOKEN`), so a deleted key publishes for at most 10 minutes plus the 5 s registry cache. Once the relay session ends, the next sample fails to publish: SRT drops the caller and RTMP closes the connection, so a client cannot hold the gateway connection open past revocation.
- **RTMP after a refusal**: A refused publish closes the connection once its `NetStream.Publish.Denied` is sent; commands that arrived in the same read are not handled, so a refused key cannot be followed by another publish or more registry reads.

## `pull`

One process serves one source: `--rtsp-url`, `--onvif-ip`, or both (RTSP overrides camera profiles while ONVIF handles PTZ only). `onvif` encapsulates `GetProfiles`, `GetStreamUri`, and PTZ; the rest of `pull` knows only RTSP URLs.

- **Lazy pull**: Declares a video and audio track per profile in one `Broadcast`, but opens GStreamer RTSP sessions ([gstreamer.md](../decisions/gstreamer.md#ingest-gateway)) only on the first `SUBSCRIBE` to the catalog or any profile track.
- **Reconnects**: Ended RTSP sessions reconnect with 1–30 s backoff, creating a fresh `BroadcastWriter` so restarted timestamps get a new capture origin.
- **Timestamp clamping**: `ArrivalClamp` shifts camera-origin RTSP timestamps so no capture time lies in the future relative to sample arrival ([proptest.md](../decisions/proptest.md#ingest-gateway)).
- **ONVIF PTZ**: `CommandSubscriber` subscribes to `--command-namespace` on the same relay session and forwards commands serially to a PTZ worker thread.
- **Exit**: Process exits when the relay ends all profile tracks or the command subscription closes.

## Token Renewal
`RelayTarget` renews the token in force when it is an unexpired temporary app token and `--temporary-apps-url` is set, via `auth_token::renew_temporary_app_token` (renews within 5 min of expiry, as `recorder` does). Other tokens are presented unchanged until they expire.

`RelayTarget::connect` opens every relay session, one per `listen` stream and the one `pull` shares between its broadcast and PTZ command subscription, and keeps its token, a stream token or `--auth-token`, fresh with `client::Session::keep_token_fresh` when it is renewable; a reconnect after GOAWAY presents the renewed token. A stream key's token brings its own refresh, which signs the next token from the registry ("Stream Keys").

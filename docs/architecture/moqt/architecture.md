# `moqt` Architecture

## Status
Living document. Update alongside any change to design intent, module boundaries, runtime flow, or invariants.

## Scope
Core Media over QUIC Transport implementation (`draft-ietf-moq-transport-14`, plus `draft-ietf-moq-transport-18` and `-23` in `modules/moqt/version/draft18`). Every workspace crate depends on `moqt`: `relay` builds a server on it, `sdk/js` runs its client on `wasm32`, and bridges/examples/SDKs use its client API natively.

**Jump to:** [Layering](#layering--public-modules) · [Transport](#transport-layer-modulestransport) · [Version Adapter](#version-adapter-modulesmoqtversion) · [Domains](#session-establishment--runtime-modulesmoqtdomains) · [Control Plane](#control-plane-modulesmoqtcontrol_plane) · [Data Plane](#data-plane--dispatch-modulesmoqtdata_plane-runtimedispatch) · [Invariants](#key-invariants--performance-invariants) · [Testing](#testing-conventions)

## Layering & Public Modules

```mermaid
flowchart TB
    Pub["Public re-exports (lib.rs, subscribe, publish, fetch, namespace, object, server, client, wire)"] --> Client["modules/client (Session, Routes, EventHandler)"]
    Pub --> Domains["modules/moqt/domains (Endpoint, Session, Publisher, Subscriber, OriginalPublisher)"]
    Client --> Domains
    Domains --> Runtime["modules/moqt/runtime (ConnectionTasks, incoming dispatch)"]
    Domains --> Control["modules/moqt/control_plane (messages, handlers, TrackProperties, error codes)"]
    Control --> Version["modules/moqt/version (draft14 / draft18 and 23 adapter)"]
    Runtime --> Data["modules/moqt/data_plane (Object, codecs, ObjectLedger, streams)"]
    Version --> Transport["modules/transport (QUIC, WebTransport, QMux/WebSocket, Browser)"]
    Data --> Transport
    Runtime --> Exec["modules/executor (Tokio native / wasm-bindgen-futures wasm32)"]
```

| Public module | Exports |
| --- | --- |
| `moqt::` | `Endpoint`, `Session`, `SessionEvent`, `Publisher`, `Subscriber`, `Subscription`, `TrackWriter`, `TrackReader`, `TokenKeeper`, `RefreshToken`, `TokenClaims`, `TokenClaimsReader`, `TrackNamespace`, `TrackName`, transport markers, GOAWAY/session handlers, general errors |
| `moqt::subscribe` | `SUBSCRIBE`, `SUBSCRIBE_UPDATE`, `UNSUBSCRIBE`, `TRACK_STATUS` options, `FilterType`, handlers |
| `moqt::publish` | `PUBLISH`, `PUBLISH_DONE` (`PublishOption`, handlers), `OriginalPublisher`, `OutgoingObject`, `GroupBoundary`, `WriteOutcome`, `Retention`, `PublishTrackError` |
| `moqt::fetch` | `FETCH`, `FETCH_CANCEL` (`FetchParams`, options, handlers, fetch stream sender/receiver) |
| `moqt::namespace` | `PUBLISH_NAMESPACE*`, `SUBSCRIBE_NAMESPACE` (draft-18 `SUBSCRIBE_TRACKS`), `UNSUBSCRIBE_NAMESPACE`, `PendingPublishNamespace`, `NamespaceInterest`, handlers |
| `moqt::object` | Draft-independent `Object`, `ForwardingPreference`, `SubgroupStart`, `Location`, `GroupOrder`, `ExtensionHeaders`, `ObjectStatus`, subgroup/datagram senders & receivers |
| `moqt::server` | `Accepting`, `Handshake`, `ServerConfig`, `TransportAddresses`, `ReloadingCertificate`; `self-signed-cert` feature: `CertificateFiles`, `write_self_signed_cert` |
| `moqt::executor` | `spawn`/`JoinHandle` (`abort_on_drop()` → `AbortOnDrop`), `sleep`, monotonic `now`, wall `system_time` (for wasm32-compatible callers) |
| `moqt::client` | High-level client `Session`, `Subscription`, `Group`, `Fetch`, `NamespaceWatch`, `Announcement`, `TrackWriter`, `EventHandler`, `RequestError` |
| `moqt::wire` | Draft-14 numeric request error codes (`RequestKind`, `request_error_code_to_wire`) for the SDK bindings, plus `TrackStatusOk`/`SubscribeOk`. Control framing is crate-private. |
| `moqt::test_support` | `test-support` feature, for the tests of crates built on moqt: `in_memory_draft18_sessions` (a session pair over in-memory QMux, usable on tokio's paused clock) |

Implementation files under `modules/` are organized by layer; top-level modules only re-export. Everything builds on `wasm32` (`QUIC`/`NATIVE` are `#[cfg(not(target_arch = "wasm32"))]`; `BROWSER` is wasm32-only).

## Transport Layer (`modules/transport`)

`TransportProtocol` defines one associated `TransportConnectionCreator`, which produces type-erased `Box<dyn TransportConnection>` (`BoxedSendStream`, `BoxedReceiveStream`). Only `Endpoint<T>` and `SessionCreator<T>` are generic over `T`; all session/stream types are concrete so one process can mix transports in a single collection.

### Transport Markers
| Marker | Stack | Notes |
| --- | --- | --- |
| `QUIC` | `quinn` (MoQT ALPNs) | Raw QUIC only; inter-relay links and native clients. Rejects non-`moqt://` URLs. No WebSocket fallback. |
| `NATIVE` | `quinn` (ALPN dispatch) + TCP listener | Server accepts `h3` (WebTransport) + MoQT ALPNs on one UDP port, plus QMux over `wss://` on the same TCP port. Client selects transport by URL scheme (`moqt://` 4433, `https://` 443, `wss://` 443; prefers IPv4 matching its IPv4 socket). |
| `BROWSER` | `web-sys` `WebTransport` (`--cfg web_sys_unstable_apis`) + `WebSocket` QMux | `wasm32` client only (`https://`, `wss://`, `NativeRoots` only; `accept`/`server` fail). `stats()` counts browser-accepted bytes and returns the cached `smoothedRtt` from a `WebTransport.getStats()` refresh it starts, at most one in flight, leaving the RTT as it was when `getStats` is absent or fails. Maps priority → `sendOrder`, resets/stops → `WebTransportError.streamErrorCode`; a stream the peer stopped that the browser rejects with a `NetworkError` `DOMException` without a code (and without the error's `source`) becomes `Stopped { code: None }` while a session error keeps `source` `session`. `close()` fires `writer.close()` without awaiting peer FIN ACK. Losing raced WebTransports are closed explicitly, and dropping a `BrowserConnection` closes its WebTransport. WebSocket backpressures at `bufferedAmount > 1 MiB`; uses `QX_PING` keepalive. |

- **Stream primitives**: `TransportReceiveStream::stop` sends `STOP_SENDING`; `TransportSendStream::poll_stopped` stores its wait inside the stream so `StreamSender::stopped` waits without holding the stream, and `is_stopped` checks without replacing that wait's waker (`UnacknowledgedStreams::hold` prunes with it while another task waits); `try_open_bi` opens only if peer stream credit is immediately available (QUIC polls once; WebTransport retains a pending open across calls; `BROWSER` falls back to `open_bi`).
- **Happy Eyeballs WebSocket fallback (`SessionCreator::open_transport`)**: Races `moqt://` or `https://` against `wss://` on the same host/port (`moqt://` uses path `/`). Resolves DNS once up front; primary gets a head start (`NATIVE`: 200 ms, `BROWSER`: 500 ms; immediate fallback on early failure). Winner is not cached; WebSocket win logs `WARN` (`url`, `fallback_url`). `BROWSER` also hedges a second `WebTransport` dial at 500 ms against initial packet loss. Only transport open falls back (failed `SETUP` returns as-is).
- **Native connect timing (`connect_timing.rs`)**: Each `ConnectTiming` emits one event when the operation ends; the browser emits none of its own timing events. The client opens the transport outside the connect span to avoid keeping the span alive in quinn's connection driver.
  - A successful client connect logs one INFO `transport connected` with `transport`, `remote_address`, and the timing fields of the winning attempt (`connect_attempt_id`, `start_offset_ms`, and each phase). The winning attempt logs no event of its own. With WebSocket fallback, the overall event reports shared `dns_ms`; otherwise the winning attempt reports it.
  - A failed or cancelled dial attempt logs one INFO `transport attempt finished`, with `error` when it failed and `start_offset_ms` from the start of the overall operation. Use `connect_id` to find them. A failed or cancelled overall connect logs `transport connect finished` at DEBUG; `session connect failed` stays the WARN line.
  - Server accepts log one INFO `transport accept finished` with `remote_address`, and `error` when they failed. An accept that did not succeed while its TCP TLS handshake was pending logs at DEBUG instead. Match each attempt to an accept by `connect_attempt_id`. QUIC and WebTransport use the initial destination connection ID, available before the handshake finishes. WebSocket sends the ID in the `moqt-connect-attempt-id` upgrade header. Attempts that end before the server receives the ID cannot be matched.
  - `elapsed_ms` measures the local operation. Each completed phase has its own duration. If the operation fails (`failed`) or the caller drops it (`cancelled`, including the losing dial), `pending_phase` and `pending_phase_ms` show where it stopped and how long it waited there.
- **Bidirectional stream limit**: `ClientConfig::max_concurrent_bidi_streams` / `ServerConfig::max_concurrent_bidi_streams` (default `DEFAULT_MAX_CONCURRENT_BIDI_STREAMS` = 1,000) bounds the bidirectional streams the peer may keep open at once; draft-18 uses one per request in flight. quinn allocates state for every allowed remote stream on each connection, so only inter-relay connections raise it (the relay inner port and inter-relay client use 10,000); the client-facing port keeps the default. The field reaches QUIC and WebTransport transport configs; WebSocket/QMux keeps the default.
- **TLS & dual-stack bind**: `client_crypto.rs` builds rustls config once per `Endpoint` (reused across GOAWAY/reconnect). Native servers bind `[::]:port` via `dual_stack_bind.rs` (on Apple/XNU, holds `0.0.0.0:port` during bind and retries ephemeral port 0 up to `EPHEMERAL_PORT_ATTEMPTS`). Each server holds one `ReloadingCertificate` for its QUIC, WebTransport and WebSocket handshakes. Once a minute it reads the PEM files again; if they changed and form a pair, later handshakes get the new certificate, otherwise the current one stays.
- **Protocol negotiation (`application_protocol.rs`)**: Creators are draft-agnostic and negotiate `ApplicationProtocols` (QUIC ALPN, WebTransport `WT-Available-Protocols`/`WT-Protocol` via `js_sys::Reflect` in browser, WebSocket `Sec-WebSocket-Protocol` `qmux-02.<alpn>` then `qmux-02`, returning 400 on mismatch).

### QMux over WebSocket (`modules/transport/qmux`, `modules/transport/websocket`)
Implements QMux (`draft-ietf-quic-qmux-02`) over WebSocket (`draft-lcurley-qmux-websocket-00`, one binary message = one record without `Size` prefix) for UDP-blocked networks and browsers without WebTransport:
- **Codecs (`frame.rs`, `transport_parameters.rs`)**: First frame must be `QX_TRANSPORT_PARAMETERS` (max record size 16,382 B, never raised). Invalid/duplicate/prohibited frames or params fail with draft QUIC error codes.
- **Limits (`qmux_connection.rs`)**: Matches the QUIC transport config—1 MiB per-stream window, `MAX_CONCURRENT_UNI_STREAMS` and `DEFAULT_MAX_CONCURRENT_BIDI_STREAMS` (QMux does not take `max_concurrent_bidi_streams`), 16 MiB connection window, 30 s idle timeout, 1 MiB drop-oldest datagram queue.
- **Tasks**: `qmux_send_task.rs` packs records in order: control frames → datagrams → streams by `set_priority` (round-robin ties) with a 64 KiB per-stream `SendQuota` (high-priority streams never block behind low-priority) and single-pass `SessionState::wake`; sends `QX_PING` every 5 s for keepalive and RTT. `qmux_receive_task.rs` never blocks on the app (buffers within advertised window, raises `MAX_STREAM_DATA`/`MAX_DATA` at 50% consumed, returns `MAX_STREAMS` only after app drops handle and peer data ends).
- **Close & lifecycle**: `close` sends `CONNECTION_CLOSE 0x1d` + WebSocket Close; dropping unfinished send/recv streams sends reset 0 / `STOP_SENDING 0`. `websocket_listener.rs` enforces a 10 s TLS/upgrade timeout, answers `503` while refusing connections, and tracks active tasks (`TransportEnded`) for clean `wait_idle`. `websocket_client.rs` enforces a 30 s total dial timeout (matching quinn). `Session::url_scheme` returns `wss` so GOAWAY preserves WebSocket.

## Version adapter (`modules/moqt/version`)

Everything above `version` operates on draft-independent intents; `version/<draft>` maps them to wire framing. `ClientConfig::versions` / `ServerConfig::versions` default to `DEFAULT_VERSIONS` (`draft-18`, then `draft-14`; `draft-23` is offered only when asked for). Adding a draft touches only `version/<draft>` and wire codecs (never adds draft-specific runtime tasks).

`ControlChannel` is a closed enum (exhaustive matching, no `Send`/object-safety issues on `wasm32`) exposing `reserve_request_id`, `send_request`, `send_subscribe_update`, `respond`, and `notify`, using draft-14 control structs as the shared internal model. Data plane uses `SubgroupEncoder`/`FetchEncoder`, `Version::accept_uni_stream`, `SubgroupReader`/`FetchReader`, and `Version::encode_datagram`/`decode_datagram`.

- **Layout**: `version/draft14/` holds draft-14's control-stream decoder (`control_message_decoder.rs` → `ReceivedMessage`), setup, and receive task. `version/draft18.rs` keeps `ControlChannel`'s Request IDs and routing; each state it owns lives in its own `draft18/` file (`served_fetch`, `namespace_subscriptions`, `announced_namespaces`, `publish_blocked`, `request_updates`, `sent_requests`), and the request stream tasks in `draft18/request_streams/{incoming,outgoing,updates}.rs`.
- **Negotiation**: Server order wins (`moq-00` or WebTransport without subprotocol = draft-14; `moqt-18` = draft-18; `moqt-23` = draft-23). `server_application_protocols` omits subprotocols after draft-14. Unlisted drafts fail the session.
- **Varint range**: Draft-14 caps at `< 2^62` (draft-18 and draft-23 use `vi64`); exceeding it fails with `UnencodableObject` naming the field so callers know whether to skip an object (extension header) or abort a group (Group/Object ID). The draft-14 status `DoesNotExist`, which draft-18 does not define, fails the same way on draft-18; only that object is skipped.
- **A SUBSCRIBE and a PUBLISH of a track never share a role** (draft-18 §5.1, applied to draft-14 too): `TrackSubscriptions` (`version/track_subscriptions.rs`) records each connection's SUBSCRIBEs and PUBLISHes by track, by this side's role, and by the kind of request holding that role. A request this side would send into a role the other kind holds fails unsent with `RequestFailure::DuplicateSubscription`; such a request from the peer is refused with `DUPLICATE_SUBSCRIPTION` (draft-14: `INTERNAL_ERROR`) before any event. The peer's PUBLISH of a track whose SUBSCRIBEs from this side all await `SUBSCRIBE_OK` withdraws them (draft-18 resets their streams, draft-14 sends `UNSUBSCRIBE`; their callers get `RequestFailure::Withdrawn`, also when the peer's answer is read after the withdrawal) before the `Publish` event, so before any `PUBLISH_OK`: of a crossing PUBLISH and SUBSCRIBE, the PUBLISH survives. On draft-18, a received second SUBSCRIBE or PUBLISH into a role its own kind holds is not refused at once: its request task waits, woken when a subscription ends and without blocking other requests, for the role to become free for at most 1 s (`DUPLICATE_SUBSCRIPTION_WAIT`), re-evaluates the full admission rule on wake, then is admitted or refused with `DUPLICATE_SUBSCRIPTION`; a request the peer withdraws while waiting never enters the registry. This lets a re-SUBSCRIBE overtake the reset of its predecessor's stream, and one release admits at most one waiter. Draft-14 still accepts a second request of the same kind. `TrackSubscriptions::sent` still lets a second request of the same kind out on both drafts: the caller's previous subscription may still be unsubscribing, and the peer decides. An error answer (on draft-18 as soon as the request stream reads it, so a PUBLISH after it withdraws nothing), `UNSUBSCRIBE`, `PUBLISH_DONE`, the end of a draft-18 request stream, or a dropped caller ends a subscription, and the role is free once its last one ends.
- **Subscription responses**: Both drafts call `TrackSubscriptions::subscribe_answered` when they read a SUBSCRIBE response. A refusal releases the role immediately. A late response cannot restore a replaced request. Draft-18 removes the request stream and releases its role under the same lock. It remembers a peer withdrawal when this side may still send PUBLISH_DONE.
- **Draft-specific app rules & optional fields**: Exposed via handlers/options (`FetchHandler::check_joining`: draft-14 LargestObject-only session close vs. draft-18 Forward=1 `INVALID_RANGE`; `SubscribeUpdateHandler::may_widen`: draft-14 forbidden vs. draft-18 allowed; `FetchOption::fill_timeout`: draft-18 §10.2.5 `FILL_TIMEOUT`, `None` on draft-14).

### Draft-14 vs. Draft-18 Mapping

| Aspect | `draft14` | `draft18` (`draft-ietf-moq-transport-18.txt`) |
| --- | --- | --- |
| Control streams | Single bi stream; Request IDs `0,2,…` (client) / `1,3,…` (server); `inflight_requests` + `LateResponseAction` withdrawals + 10 s timeout; a message that holds the stream is written by its own task, so a dropped caller never leaves it partial or skips its Request ID | One uni control stream per side (`SETUP`, `GOAWAY`) + one bi stream per request (no ID pairing or late responses). Drop/cancel resets stream and stops peer half with `STOP_SENDING CANCELLED` (§5.2); cancelling a peer's answered request (UNSUBSCRIBE of a PUBLISH, PUBLISH_NAMESPACE_CANCEL) ends this half with FIN instead, so the response is not discarded (§3.3.2). |
| `FETCH` lifetime | Ends with response stream | Request stream stays open until both `FETCH_OK` and response FIN/reset (`attach_fetch_response`); peer reset or `STOP_SENDING` resets both and raises `FetchCancel`; a `REQUEST_ERROR` resets a response stream still open. |
| `TrackProperties` | Mapped to/from draft-14 parameters & Group Order | Preserves raw received wire bytes (including non-minimal varints and Immutable Properties §12.7) unless overwritten via setters; rejects malformed Immutable Properties (`MALFORMED_TRACK`) and Mandatory Properties (`UNSUPPORTED_EXTENSION`, §2.5.1). |
| `PUBLISH_NAMESPACE` / `SUBSCRIBE_TRACKS` | Single `SUBSCRIBE_NAMESPACE` for any `NamespaceInterest` | Splits into parallel `SUBSCRIBE_NAMESPACE` (`Namespaces`, yielding `NAMESPACE`/`NAMESPACE_DONE` with synthetic countdown IDs from `u64::MAX`; `Subscriber::unsubscribe_namespace` returns the Request IDs of the `PublishNamespaceDone` events its end raises) and `SUBSCRIBE_TRACKS` (`Tracks`, with `try_open_bi` + `PUBLISH_BLOCKED` tracking across prefix updates per §6.1 / §10.9.2). |
| `REQUEST_UPDATE` | `SUBSCRIBE_UPDATE` has no response (§9.10) | Delta-applied (§10.9); answers sent strictly in arrival order (10 s timeout → `REQUEST_ERROR TIMEOUT`, returning `UpdateAnswer::Failed` so app sends `PUBLISH_DONE UPDATE_FAILED`). Outbound `update_forward`/`update_priority`/`end_before_group` await `REQUEST_OK` (`send_forward_update` and `NEW_GROUP_REQUEST` do not wait); a started outbound write is finished by its own task even if the caller drops, so answer waiters stay in wire order. Once a subscription ended on a connection (`PUBLISH_DONE` received or `UNSUBSCRIBE` sent), updates, `NEW_GROUP_REQUEST` and `UNSUBSCRIBE` send nothing for it there and return `Ok`. Prefix updates raise `SubscribeNamespaceUpdate` under `namespace_writes` lock (§10.9.2). |
| `REDIRECT` | None: a handler's `redirect` sends `INTERNAL_ERROR` | `REQUEST_ERROR` carries the `Redirect` structure (§10.6.1, Retry Interval 1); a handler's `error(Redirect)` has no target and sends `INTERNAL_ERROR`. A received one fails the request with `RequestFailure::Redirected`. A Connect URI a server receives, or a Track Name answering `PUBLISH_NAMESPACE`/`SUBSCRIBE_NAMESPACE`, closes with `PROTOCOL_VIOLATION`; `ResponseGuard::redirect` answers such a Redirect, or one too long to encode, with `INTERNAL_ERROR` and returns `Unencodable`. |
| Data plane | Separate `SubgroupHeader` / `ObjectDatagram` / `FetchObject` | Delta-encoded FETCH objects; omitted subgroup/datagram priority inherits `DEFAULT PUBLISHER PRIORITY` (§12.4, default 128). |

### draft-23 (`draft-ietf-moq-transport-23.txt`)

draft-18 and draft-23 share the request stream runtime in `version/draft18*`; the `Copy` enum `Revision` selects the codec (`ControlChannel`, decoders and encoders hold one). Every `Draft18` column above applies unless listed here.

| Aspect | draft-23 |
| --- | --- |
| Framing and codes | Control message length is a `vi64` (at most 65535 sent or accepted). Session close codes follow §12.2 (`codec::CloseCode`); request, PUBLISH_DONE and reset codes have their own tables. |
| `PUBLISH_OK` | An empty `REQUEST_OK`; settings that differ from the `PUBLISH` and the defaults follow in a `REQUEST_UPDATE`, so the publisher's `publish()` returns the defaults and sees a `SubscribeUpdate`. |
| `FETCH` | The range is a `LOCATION_FILTER`. The answer is a `REQUEST_OK`; the End Location is derived from `LARGEST_OBJECT` or the requested end. There is no Joining `FETCH`: `fetch_relative_joining`, `subscribe_current_group` and `subscribe_group_start` send a Standalone `FETCH` of the same objects, from the joined group's first object to the Largest Object of `SUBSCRIBE_OK`, after that message arrives. |
| Limits | The peer's `MAX_REQUEST_UPDATES` is awaited before an update is written; this side advertises no `MAX_REQUEST_UPDATES`, and `MAX_FILTER_RANGES` only as `ClientConfig` / `ServerConfig::max_filter_ranges` sets it (default 0). Range Filters over that limit, counted over the filters in force, are refused with `INVALID_FILTER`, and asking for more than the peer's limit fails locally with `RequestFailure::RangeFiltersUnsupported`. They are surfaced to the application but not applied: `OriginalPublisher` and the relay send every Object. |
| Not served | Fill fetch streams (`FILL_PARAMETERS` is logged), `SUBSCRIBE_TRACKS_ID`, `INCLUDE_PROPERTIES`, `PUBLISH_STATE_NOTIFY`, concurrent subscriptions (a duplicate is refused with `NOT_SUPPORTED`), relative start groups other than the next one. |

## Session Establishment & Runtime (`modules/moqt/domains`)

- **Client**: `Endpoint::connect(url)` → `Connecting` → `version::connect` (30 s `SERVER_SETUP_TIMEOUT`, or 10 s `MIGRATION_TIMEOUT` on GOAWAY) → `Session`. `ClientConfig.authorization_token` (`AuthorizationTokenSource`: a token, an async provider called before every `CLIENT_SETUP`, or a `shared` `std::sync::Mutex<String>` the caller also reads) sends `USE_VALUE` token type `0`.
- **Token refresh**: `Session::refresh_token(token, read_claims)` stores the token in the session's `AuthorizationTokenSource` (refused or not) and sends it in a `TRACK_STATUS` on `[appId]/update_auth_token` (relay "Token refresh" convention). Later connections present the stored token for a shared or given token; a provider is still called before every `CLIENT_SETUP`, so a refreshed token applies to the provider session's current connection, once the relay accepts it, until the next one asks the provider. `TokenKeeper` (`domains/token_keeper.rs`, entered through `client::Session::keep_token_fresh`) is the one refresh policy: `exp − min(5 min, lifetime/2)`, one 30 s deadline (capped at `exp`) over the `RefreshToken` call plus the relay's answer, same `appId` and later `exp`, retries every `min(30 s, left/2)` (at least 1 s) until `exp`, then `expired()` resolves. Both read `appId` and `exp` through the caller-supplied `TokenClaimsReader`, so `moqt` does not depend on the workspace JWT schema; `TokenKeeper` sleeps on `moqt::executor` and builds for `wasm32`. The SDKs and services pass `auth_token::token_claims_reader()` from `auth-token`'s optional `moqt` feature.
- **Server**: `Endpoint::accept()` returns non-blocking `Accepting` (`AcceptError::EndpointClosing` when closed; `refuse_new_connections()` fails new dials at transport level without touching existing sessions). `Accepting` runs transport handshake (10 s `TRANSPORT_HANDSHAKE_TIMEOUT`) + `version::accept` (10 s `CLIENT_SETUP_TIMEOUT`) → `Handshake` (exposes `authorization_tokens()`, `trace_context()`, `accept(session_span)`, `reject(code, reason)`).
- **PATH / AUTHORITY (`version::setup_uri`)**: A `moqt://` client sends the URI's authority and path-abempty + query in its setup, percent-encoding what RFC 3986 disallows (draft-14 §9.3.2.1–2, draft-18 §10.3.1.1–2). The server serves every authority and path (the token picks the app), so it checks only their use: over WebTransport → `INVALID_AUTHORITY` / `INVALID_PATH`; over native QUIC or QMux, bad syntax → `MALFORMED_AUTHORITY` / `MALFORMED_PATH`; absent is accepted. A client closes on either in the server's setup with `INVALID_*`.

### `Session` Background Tasks (`ConnectionTasks`)

```mermaid
flowchart LR
    Peer["Transport Connection"] --> CR["ControlReceiver (Weak refs)"]
    Peer --> Uni["UniStreamReceiveTask (concurrent header reads)"]
    Peer --> DG["DatagramReceiveTask"]
    Peer --> DW["DisconnectWatchTask"]
    CR -->|"Requests"| App["Session::receive_event() / MigrationTask"]
    CR -->|"Responses"| Waiters["inflight_requests oneshots"]
    CR -->|"PUBLISH_DONE"| PDE["PublishDoneExpiryTask (Stream Count / 10 s)"]
    Uni --> Sinks["Connection::object_sinks / fetch_notification_map"]
    DG --> Sinks
```

All 5 tasks abort when `ConnectionTasks` drops (`ControlReceiver` and `PublishDoneExpiryTask` hold `Weak` refs so they never leak the session). `Session` exposes lightweight `Publisher`/`Subscriber` facades, `Session::closed() -> TransportClose`, `Session::url_scheme()`, `Publisher::begin_publish_namespace` (non-blocking ordered write + `PendingPublishNamespace`), and `Publisher::begin_publish_subscribed_namespace` (announces strictly on a covering `SUBSCRIBE_NAMESPACE` stream, failing with `RequestFailure::NoNamespaceSubscription` on draft-18 when none covers the namespace). A second `GOAWAY` or server-received `GOAWAY` with URI closes with `PROTOCOL_VIOLATION` (§9.4). Client sessions with `follow_go_away: true` route through `MigrationTask` ([`session-migration.md`](session-migration.md)).

### Data stream opens
`StreamDataSenderFactory::next(priority)` opens through its `Connection`'s `StreamOpenQueue`. One transport `open_uni` is in flight per connection. The stream it yields goes to the waiter with the highest `StreamPriority::transport_priority`, earliest first among equals. quinn wakes every waiting open when the peer returns stream credit, and they race; the queue stops a track that queues many groups from taking that credit ahead of a higher-priority one. The in-flight open outlives the waiter that started it, so no opened stream is lost when that waiter is outranked or dropped. FETCH response streams open through the same queue at rank 0 (`FETCH_TRANSPORT_PRIORITY`), above every subgroup stream and matching the transport default their send stream keeps.

### `TrackWriter` / `TrackReader`
- **`TrackWriter`**: Wraps `StreamDataSenderFactory` (1 payload/object, 1 subgroup/group, `SubgroupId::None`, default priority 128). `start_group()` sends `EndOfGroup` + FIN; `start_group_at(id)` aligns switching sets and emits Prior Group ID Gap for the ids it skips. `end_group()` ends the open group with an `EndOfGroup` status object and closes its stream, and `finish()` does the same as it consumes the writer; the next object must open a new group. An OriginalPublisher outlet's writer instead carries the gap its `Placement` got from the numbering (a `GroupBoundary::At` past the next id), so groups it passed in Forward State 0 or failed to open are never announced as nonexistent.
- **`TrackReader`**: Wraps `DataReceiver`, reading subgroup streams concurrently into a 64-object bounded channel (applying QUIC backpressure; ordering guaranteed per subgroup only). Skips status objects other than End of Group, which `next_event` reports as `TrackEvent::EndOfGroup`; a per-stream reset ends only that stream and `next_event` reports it as `TrackEvent::Reset` with the decoded `DataStreamResetCode` (`next_object` skips both); only `MalformedTrackError` returns `Err`.
- **Receiver errors**: `DataReceiver::next` returns `Ok(None)` once the subscription ends and `Err` only with a `MalformedTrackError`; `FetchDataReceiver::receive` fails with a `StreamReceiveError`, `MalformedTrack` for a conflicting or malformed object. Callers branch on the type, not by downcasting.

**Late-join helpers**
- `subscribe_current_group`: Pipelines `SUBSCRIBE(LargestObject)` + Relative Joining `FETCH(offset=0)` in 1 RTT; drains fetched objects before live streams (refused FETCH falls back to live).
- `subscribe_group_start(ns, name, new_group_after)` (draft-18 §5.1.3.1): Joins via FETCH if non-dynamic or `Largest Object ID < new_group_after`; otherwise sends `request_new_group` and waits up to 1 s (`NEW_GROUP_WAIT`) before falling back to Joining FETCH. During the wait, the reader buffers objects, resets and End of Group events up to the subscription’s largest group. It replays them in arrival order after the fallback FETCH, even if the FETCH fails. If a new group’s first object arrives before the timeout, the reader skips the buffered events.
- `request_new_group(&sub, largest_group)`: Sends `REQUEST_UPDATE(NEW_GROUP_REQUEST)` on dynamic draft-18 tracks (`false` otherwise).

### `OriginalPublisher` (`domains/original_publisher.rs`)
Opt-in original-publisher state (`Arc<tokio::sync::Mutex<_>>`, not used by relays).

**Track state & writes**
- **Per track (`ensure_track`)**: `ObjectNumbering` (fails at `u64::MAX`, never wraps; `preview` computes a `Placement` without mutating and `commit` applies it; records the group of `largest` as closed when ended so `Within` is dropped and `At` of it fails), `ObjectCache` (`Retention::For(duration)` expired asynchronously by `CacheExpiryTask`, or `Retention::NewestOnly`; a track keeps the retention it was first registered with, and `ensure_track` with another fails with `PublishTrackError::OtherRetention`), and per-subscription `OutletSendTask`s (keyed by `(SessionContext, logical_request_id)`).
- **Writes (`write`, `write_group`, `write_transform`, `write_group_transform`)**: Numbers and caches first, queues onto all outlets in numbering order while holding state lock, awaits replies after unlocking. `write_transform` and `write_group_transform` build the object from the previewed `(Location, group priority)` before committing the placement, so a failed build leaves the numbering untouched; `write` and `write_group` are wrappers over them. The group priority is the track's Publisher Priority when the object starts a group and the group's stored priority for later objects, so a priority change applies from the next group to live streams, cached objects and FETCH. `write_group` closes its group in the numbering after placing its one object. `end_group` closes the track's open group in the numbering and queues `EndGroup` on every forwarding outlet, which finishes its open group with `EndOfGroup` and closes the stream; datagram tracks are unchanged. `set_delivery(datagrams)` locks subgroup vs. datagram once an object exists (`PublishTrackError::OtherDelivery`). Cached objects keep that preference, so on the FETCH stream a datagram track's objects are marked Datagram on draft-18 (§11.4.4.1) and carry their Object ID as Subgroup ID on draft-14 (§10.4.4).
- **Dynamic groups (`accept_new_group_requests`)**: Announces `DYNAMIC_GROUPS` and throttles `NEW_GROUP_REQUEST` notifications via `NewGroupDelayTask` to `MIN_GROUP_DURATION` (2 s) / `MIN_GROUP_OBJECTS` (60) (§10.2.13).

**Publishing, demand & lifecycle**
- **Publishing & subscriptions**: `publish` serializes via an outer `publishing` lock (taken before state lock; `release` and `end_track` wait on it to handle immediate `UNSUBSCRIBE`). `accept_subscribe` sets `JoinPoint` for Joining FETCH (rejected with `INVALID_JOINING_REQUEST_ID` / `INVALID_RANGE` / `PROTOCOL_VIOLATION`); `release` cancels the outlet's `CancellationToken` and resets its open group with `CANCELLED` (§10.4.3). A `PUBLISH` the peer unsubscribed from stays as `OutletState::Released` with the connection generation of the `UNSUBSCRIBE`: `publish` is a no-op for that session until it moves to a later connection, where it sends `PUBLISH` again. `publish` is also a no-op when the connection admitted the peer's `SUBSCRIBE` of the track first (`DuplicateSubscription`), and a `SUBSCRIBE` arriving while the `PUBLISH` is pending is refused below `OriginalPublisher`, so a session never gets both a subscribed and a published outlet for one track.
- **Forward State & demand**: Tracks Forward State per outlet (skipping Forward 0; resets abandoned group and reopens stream on resume, §11.4.3). `publish_on_demand` starts in Forward 0 and notifies `TrackDemand` changes (§10.10). `subscribed` watches whether any outlet serves the track in either Forward State (`false` before `ensure_track` and after `end_track`), telling a dropped track from an unwanted one.
- **`end_track`**: Withdraws the track's `PUBLISH` not yet answered (as `withdraw_publish` does: a `publish` awaiting `PUBLISH_OK` drops its request and fails, one still waiting its turn sends none), takes `publishing` (so it still waits for another track's unanswered `PUBLISH`), finishes open groups with `EndOfGroup`, sends `PUBLISH_DONE(TRACK_ENDED)` with exact `Stream Count`, keeps cache/numbering for FETCH and future re-publish (rejecting new `SUBSCRIBE` until re-ensured).
- **`handle(event)`**: Auto-handles registered-track `SUBSCRIBE`, `UNSUBSCRIBE`, `FETCH` (`FetchServeTask`), `FETCH_CANCEL`, `TRACK_STATUS`, and `NEW_GROUP_REQUEST`, returning unhandled events to the app. Range math lives in `domains/fetch_range.rs` (`resolve_fetch_range`, `resolve_joining_fetch`).

### `NamespaceWatchers` & `client`

#### `NamespaceWatchers` (`domains/namespace_watchers.rs`)
Crate-internal watcher registry: `watch(prefix)` returns a `NamespaceEventReceiver` whose queue holds at most one pending `NamespaceEvent` per namespace (first-pending order, latest `active`), so a slow reader's memory is bounded by the peer's namespaces; `handle(event)` answers `PUBLISH_NAMESPACE` with `ok`, and fans out announce/done to matching prefixes. `Routes::end` ends every watcher with `close` when the session ends, and a watcher registered after that is created already closed.

#### `client` — the client session
Language-independent client entry point (`modules/client/`, API mapping in [`sdk.md`](sdk.md)). Wraps `moqt::Session` and runs `EventLoopTask` over `Routes`:

| File | Role |
| --- | --- |
| `session.rs` | `Session::new` / `Session::connect` + all client operations (namespaces passed as field slices, `&[impl AsRef<[u8]>]`), `refresh_token` / `keep_token_fresh` |
| `routes.rs`, `event_loop_task.rs`, `event_handler.rs` | `Routes`, `EventLoopTask`, `EventHandler` (`handle(event) -> Option<event>`) + `HandlerId` |
| `subscription.rs`, `fetch.rs`, `namespace_watch.rs`, `announcement.rs`, `track_writer.rs` | Request handles |
| `track_follower.rs` | `TrackFollower` (`follow_track`): follows sequential publishers of one track, emitting `FollowEvent::PublisherLeft` |
| `track_watch.rs` | `TrackWatch` (`watch_tracks`): single `SUBSCRIBE_NAMESPACE` streaming ordered namespaces + `PublishRequest`s (`accept_current_group`) |
| `request_error.rs` | `RequestError` (`RequestKind`, `RequestFailure`, wire code, REDIRECT target), `FetchError` |
| `connect_error.rs` | `ConnectError` of `Session::connect`: `Unauthorized` when the server closed at CLIENT_SETUP with `UNAUTHORIZED` or `EXPIRED_AUTH_TOKEN` (the same classification as a reconnect's token retry), `Other` otherwise |

**Event dispatch order**: custom `EventHandler`s (in `add_handler` order, e.g., one per `broadcast::Broadcast`) → `OriginalPublisher` (a `SUBSCRIBE` the origin accepted, including one a handler accepted through it, notifies `TrackWriter::next_subscriber`) → `NamespaceWatchers` → `Routes::answer` (acks `SUBSCRIBE_NAMESPACE`, rejects unknown `SUBSCRIBE` with `TRACK_DOES_NOT_EXIST` and `PUBLISH` with `UNINTERESTED` under `moqt.client.*` root spans joining peer trace).

**Invariants**: `Send + Sync` natively (`MaybeSend`/`MaybeSync` on `wasm32`; `std::sync::Mutex` tables never held across `.await`); session end (the route loop exiting, `close`, `close_with_error`, or dropping the session) terminates all watches/`done`/`next_subscriber`/`demand_change`, and a `publish_track` after that end has a `next_subscriber` that is already false; a `watch_tracks` registered after `Routes::end` is dropped instead of registered, so its `next` is `None`; `Subscription` locks into `next`/`next_event` or `next_group` on first call; dropping a `Subscription` or `NamespaceWatch` that has not ended (`close`, `PUBLISH_DONE`, session end) sends `UNSUBSCRIBE` / `UNSUBSCRIBE_NAMESPACE` from an `executor::try_spawn` task, so nothing outside a runtime, and a `watch_namespaces` / `watch_tracks` / `follow_track` of the dropped watch's prefix sends its `SUBSCRIBE_NAMESPACE` only after that `UNSUBSCRIBE_NAMESPACE` (`Routes::unsubscribing`; draft-18 waits for the peer to end its half of the cancelled request stream, bounded by the 10 s control timeout); a reset subgroup stream surfaces as `SubscriptionEvent::Reset` or `GroupReadError::Reset` with its `DataStreamResetCode`; GOAWAY/reconnect stay in `moqt::Session`.

### `SessionContext` & `Connection` State
- **`Connection`** (per transport): `transport`, `ControlChannel`, server/GOAWAY flags, `generation` (0, then +1 per migration; orders connections only), `ConnectionIds` (its wire ↔ logical ID translation), `announced_namespaces` (namespaces announced to the application on this connection and not since withdrawn), `ObjectSinks` (keyed by wire alias, stamping logical alias), `fetch_notification_map` (single-stream; unknown IDs stopped with `CANCELLED`).
- **Logical IDs** (`connection/logical_ids.rs`): The application sees one `LogicalId` (`u64` in the public API) per request and track alias for the whole session. First connection: each wire ID is its own logical ID (every ID on a session that does not follow GOAWAY; IDs below 2^62 on one that does), so a session that never moves sees the draft's IDs. Later connections draw from the session's shared `SessionIds` counters, from 2^62 up: request IDs map 2^32 at a time (a block taken at connect, so translation keeps no per-request or per-object state), a track alias the peer assigns gets a fresh logical alias, and track aliases this side assigns come from one session-wide counter (wire = logical). A new request registers at `Connection::reserve_request_id` or its handler's creation; a reference (`UNSUBSCRIBE`, `PUBLISH_DONE`, `FETCH_CANCEL`, …) only looks up, and an ID no block holds maps to `LogicalId::UNKNOWN`. A request sent again keeps its logical ID (`carry`). `SessionContext::connection_of` finds the live connection a request was first sent or received on.
- **`SessionContext`** (cross-connection): current + previous `Connection`, `event_sender`, `receiver_map` / `fetch_receiver_map` (`PendingFetch` drop-guard before acceptance, then a single receiver per logical request ID until claimed or cancelled, even after the original connection retires), `ledgers` (`Weak<ObjectLedger>` per track, surviving migration), `carried` (read-locked by outbound requests, write-locked during migration), `published_namespaces` (`Session::publishes_namespace` skips relay self-echoes per draft-14 §6.1), and `publish_subscriptions` (`SendTargets::Publish` fan-out vs. `SendTargets::Connection`).

### Request spans
Each outbound request runs in an `INFO` span (`moqt.subscriber.{subscribe,subscribe_namespace,fetch}`, `moqt.publisher.{publish,publish_namespace}`, `moqt.session.connect`, plus `DEBUG` `moqt.subscriber.track_status`) recording `request_id` (wire ID of last attempt), `duration_ms` on response/timeout, and `outcome` (`ok` | `rejected` | `timeout` | `failed`). `moqt.session.connect` opens transport outside the span and closes before session tasks start so neither holds the trace open.

**`TRACE_CONTEXT` extension (`0x1fff`)**: Negotiated via Setup Option `0x1fff` in `CLIENT_SETUP` (carrying `moqt.session.connect`'s `traceparent`) and `SERVER_SETUP` (empty). Sent on requests only when peer advertised the option (avoiding draft-18 §10.2 `PROTOCOL_VIOLATION`). `moqt` has no OTel dependency—apps register `set_trace_context_provider` and `set_trace_context_joiner`, and handlers expose `trace_context()`.

## Control Plane (`modules/moqt/control_plane`)

**Messages, properties & error codes**
- **`control_messages/` & `wire.rs`**: Draft-14 structs + framing (varint type + 16-bit fixed length).
- **`TrackProperties`**: Single source of truth for `max_cache_duration`, `delivery_timeout`, `group_order`, and `default_publisher_priority` (checked in mutable list then Immutable Properties §12.7). Tracks with Mandatory Properties are never sent to draft-14 peers (`UNSUPPORTED_EXTENSION` / `NOT_SUPPORTED` / `RequestFailure::TrackNotUnderstood`, §2.5.1).
- **`error_codes.rs` & `constants.rs`**: Typed `RequestErrorCode`, `PublishDoneCode`, `DataStreamResetCode`, `TerminationErrorCode`; unknown/unmappable codes fall back to `INTERNAL_ERROR`. The REDIRECT target travels beside the `Copy` code as `Redirect` (`redirect.rs`), in `RequestRejection` (the peer's error answer, turned into `RequestFailure`) and `OutgoingResponse::Error`.

**Handlers & receive task**
- **`TrackNamespace` & `TrackName`** (`names.rs`): Fields and names as bytes, compared byte for byte (§2.4.1); every message, handler and domain API carries them. `Display` and `FromStr` use the draft-18 §1.5 form (`-` between fields, `--` before the name, `.xx` for each byte outside `[A-Za-z0-9_]`), which logs and relay Redis keys use.
- **`handler/` & `ResponseGuard`**: Inbound facades pinned to their arriving `Connection`; expose the authoritative `track_namespace` / `track_name`. `ResponseGuard` sends `*_OK`, `*_ERROR`, or drop-time `NOT_SUPPORTED` and logs `*_OK sent` / `*_ERROR sent`; the first answer wins, and a later `ok`/`error` sends nothing and returns `Ok`.
- **Draft-14 `ControlMessageReceiveTask`**: Routes (1) requests & passthrough notifications (`GOAWAY`, `SUBSCRIBE_UPDATE`, `PUBLISH_DONE`, `FETCH_CANCEL`, `PUBLISH_NAMESPACE_CANCEL`) → `SessionEvent`, (2) responses → `inflight_requests` (`PendingResponse` / `ReceivedResponse` drop-guards guarantee cancel-safety via `LateResponseAction` withdrawals; after a `SUBSCRIBE_OK` the next message waits until its `ReceivedResponse` is accepted or dropped, so a `PUBLISH_DONE` behind it sees the registered receiver — draft-18's request stream task does the same), (3) malformed/unexpected messages → session close.
- **`TRACK_STATUS`** (§9.20–9.21): Uses SUBSCRIBE shape with Track Alias 0; late `TRACK_STATUS_OK` is discarded; unhandled `TrackStatusHandler` replies `NOT_SUPPORTED`.

## Data Plane & Dispatch (`modules/moqt/data_plane`, `runtime/dispatch`)

**Models & validation (`object/`)**
- **Canonical & wire types**: `Object` and `SubgroupStart`; wire `SubgroupHeader` (`0x10..=0x1D`), `SubgroupObject`, `ObjectDatagram`, `FetchObject`, `ExtensionHeaders` (ordered `KeyValuePair` list forwarded unmodified per draft-14 §10.2.1.2), `ObjectStatus`.
- **`immutable_properties.rs`**: Rejects nested Immutable Properties or malformed KVPs (`MalformedTrackError::MalformedImmutableProperties`, draft-14 §11.2 / draft-18 §12.7) before ledger check.
- **`object_ledger.rs`**: Enforces duplicate consistency per track (draft-14 §8.1 / draft-18 §9.1; ~38 B/entry, ~260 MB/day at 80 obj/s; `std::sync::Mutex` never held across `.await`). Conflicts in preference, subgroup, priority, payload (51-bit hash), or (draft-14 only) Normal/EndOfGroup/EndOfTrack status fail with `MalformedTrackError::ConflictingDuplicate` (extension headers and `DoesNotExist` ignored). An entry keeps the 64-bit draft-18 Subgroup ID and marks a datagram with its own bit, so no Subgroup ID can read as a datagram. Identical duplicates pass through.

**Streams & datagrams (`stream/`)**
- **`StreamDataSender`**: Compile-time typestate (`Uninitialized` → `start()` → `HeaderSent`), rejects non-increasing Object IDs, supports streaming partial payloads (`begin_object` / `send_payload`).
- **`StreamDataReceiver`**: `receive()` returns resolved `Subgroup::{Header, Object}` and is cancel-safe (the pending object and its partial payload stay on the receiver; any error is sticky); `into_parts()` streams `SubgroupPart::{ObjectStart, Payload}` (zero-copy pieces hashed incrementally by ledger; whole objects copied for safe caching).
- **`DatagramSender` / `TrackData::Datagram`**: Oversized datagrams drop silently returning `DatagramDelivery::TooLarge` (§10.3 / §11.3). `Publisher::mixes_forwarding_preferences()` reflects draft-14 (one preference per track) vs. draft-18 (mixed allowed).
- **`FetchDataSender` / `FetchDataReceiver`**: Yields `Fetch::{Object, UnknownRange { last }, End}` (draft-18 §11.4.4.2; `report_unknown_range` marks or resets with `UNKNOWN_OBJECT_STATUS` / `INTERNAL_ERROR`; `FetchHandler::marks_unknown_ranges()`).
- **`stream_priority.rs`**: Packs §7.2 scheduling (subscriber priority, publisher priority, group position ≤ 4095, subgroup ID ≤ 7) into negative `i32` so control streams (priority `0`) always outrank data.

**Dispatch (`runtime/dispatch`)**: `subscription_notifier::notify` routes `IncomingObject::{Subgroup, Datagram}` into `Connection::object_sinks`; `fetch_notifier::notify` routes FETCH streams directly to `fetch_notification_map`.

## Key Invariants & Performance Invariants

### Protocol & Wire Invariants

**Framing & request IDs**
- **Dropped send stream resets (code 0), never FINs** (draft-14 §10.4.3): Prevents partial subgroups looking complete (`QUICSendStream`/`WtSendStream` reset in `Drop`, `BrowserSendStream` aborts).
- **Strict Request IDs & `MAX_REQUEST_ID`** (§9.1, §9.5): `RequestIdReservation` serializes writes without gaps; peer gaps close with `INVALID_REQUEST_ID`. Outbound IDs block at peer limit (emitting `REQUESTS_BLOCKED`); inbound window replenishes by 1,000 IDs at 50% usage; violations close with `TOO_MANY_REQUESTS` / `PROTOCOL_VIOLATION`.
- **Declared length cap**: Object payload or extension/properties length > 16 MiB (`MAX_WIRE_DECLARED_LENGTH`) fails stream decode (§12.1 / §13.5).

**Session & cutover safety**
- **Duplicate alias & unknown IDs**: Duplicate live `SUBSCRIBE_OK` alias closes with `DuplicateTrackAlias` (§9.8); unknown response ID or future `SUBSCRIBE_UPDATE` ID closes with `ProtocolViolation`; future `PUBLISH_DONE` ID closes with `InvalidRequestId`.
- **Control timeout**: 10 s per request (`RequestFailure::Timeout`, keeping session open); > 100 abandoned draft-14 entries close with `CONTROL_MESSAGE_TIMEOUT` (SUBSCRIBEs withdrawn for the peer's PUBLISH do not count: the peer need not answer them).
- **Withdrawn request**: A draft-18 request this side withdraws before its response (e.g. `PUBLISH_NAMESPACE_DONE` on a pending `PUBLISH_NAMESPACE`), or a SUBSCRIBE on either draft withdrawn for the peer's PUBLISH of its track (draft-18 §5.1), fails with `RequestFailure::Withdrawn`, not `SessionClosed`, so it never waits for a migration (draft-18 §3.3.2).
- **Group cutover**: Carried subscriptions cut over cleanly at a group boundary via `GroupCutover` (zero duplicates when previous connection closes).
- **Serialized SUBSCRIBE_UPDATE**: `update_forward`, `update_priority`, `end_before_group`, and `send_forward_update` share one `tokio::sync::Mutex` per subscription from the repeated option through the send, so `last_update`, the carried option, and the wire order agree and a later update cannot widen End Group (draft-14 §9.10). The mutex is taken before the carried read lock; migration holds that lock for writing while it resubscribes and does not take the mutex.

### Buffering, Backpressure & Lifecycle Invariants

**Queues & expiry**
- **Buffer-before-subscribe**: `object_sinks` buffers up to 256 objects/alias (`MAX_PENDING_OBJECTS_PER_TRACK_ALIAS`) and 1,024 total across unknown aliases (`MAX_PENDING_OBJECTS`), expiring after 10 s (`UNKNOWN_TRACK_ALIAS_PERIOD`, also checked on install), drained atomically on `register_data_receiver`.
- **Bounded queues**: Unread datagrams cap at 1,024/subscription (`MAX_QUEUED_DATAGRAMS`, drop-newest); unread `SessionEvent`s cap at 1,024 (`MAX_UNREAD_EVENTS`, backpressuring transport).
- **Cancelled & `PUBLISH_DONE` subscriptions**: Unsubscribe/rejected `PUBLISH` installs a 10 s `Cancelled` sink marker discarding late objects. `PublishDoneExpiryTask` cancels the sinks of subscriptions once `Stream Count` streams arrive or after 10 s (always 10 s for `Stream Count == 0` / datagrams); an unclaimed `receiver_map` entry stays, readable to its end, until claimed or the session is dropped.
- **Subscription end**: A subscription this side receives (`subscribe*` or an accepted `PUBLISH`) holds a `SubscriptionEnd`, registered on the session's `SessionEventSender` before its `SUBSCRIBE_OK` / `PUBLISH_OK` is accepted or written. The session's `PublishDone` event (a received `PUBLISH_DONE` under its logical ID, or one the session makes up: `INTERNAL_ERROR` for a draft-18 request stream that ended without one, `GOING_AWAY` for a request GOAWAY or a subscription that ended with a connection left behind) resolves it when sent, read or not; `UNSUBSCRIBE` and the session's `Disconnected` end it without one. `client::Subscription::done` reads it.

**Scheduling, teardown & runtime**
- **Priority before data**: Stream transport priority is set before writing the header.
- **Clean teardown (`Session::close`)**: Waits up to 2 s for peer ACKs on FIN'd data/FETCH streams (`UnacknowledgedStreams`, RFC 9000 §10.2), then closes with `NO_ERROR` and awaits `Endpoint::wait_idle()` (unclosed streams terminate with the connection, never FIN).
- **Runtime abstraction (`modules/executor`)**: Session stack never calls Tokio I/O or `std::time::Instant` directly; uses `executor` (`set_spawn_wrapper` propagates telemetry scopes on native and `wasm32`).

### Performance Invariants (Must Hold for Every Draft)
1. **Concurrent uni-stream header reads** (`UniStreamReceiveTask`): A stalled header never blocks later streams (guarded by draft-14 and draft-18 regression tests).
2. **Non-blocking stream close** (`TransportSendStream::close`): `finish()` / `writer.close()` returns without awaiting peer FIN ACK; only `Session::close` awaits ACKs in batch.

## Testing Conventions
Colocated `#[cfg(test)] mod tests` (Arrange/Act/Assert), `proptest` codec properties in sibling `properties` modules using `test_support/*_strategies.rs` ([proptest.md](../decisions/proptest.md#moqt)), and cross-crate E2E suites under `tests/`.

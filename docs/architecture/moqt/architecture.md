# `moqt` Architecture

## Status
Living document. Update it with any change to design intent, module boundaries, runtime flow, or invariants.

## Scope
The core Media over QUIC Transport implementation: `draft-ietf-moq-transport-14`, and `draft-ietf-moq-transport-18` in `modules/moqt/version/draft18`. `relay` builds a server on it, `sdk/js` runs its client on `wasm32`, and bridges, examples and SDKs use its client API natively.

This document holds the parts, the invariants and the reasons. The states of each part are in [`state-machines.md`](state-machines.md), the client API in [`sdk.md`](sdk.md), and GOAWAY and reconnects in [`session-migration.md`](session-migration.md).

**Jump to:** [Layering](#layering--public-modules) · [Transport](#transport-layer-modulestransport) · [Version Adapter](#version-adapter-modulesmoqtversion) · [Domains](#session-establishment--runtime-modulesmoqtdomains) · [Control Plane](#control-plane-modulesmoqtcontrol_plane) · [Data Plane](#data-plane--dispatch-modulesmoqtdata_plane-runtimedispatch) · [Invariants](#key-invariants--performance-invariants) · [Testing](#testing-conventions)

## Layering & Public Modules

```mermaid
flowchart TB
    Pub["Public re-exports (lib.rs, subscribe, publish, fetch, namespace, object, server, client, wire)"] --> Client["modules/client (Session, Routes, EventHandler)"]
    Pub --> Domains["modules/moqt/domains (Endpoint, Session, Publisher, Subscriber, OriginalPublisher)"]
    Client --> Domains
    Domains --> Runtime["modules/moqt/runtime (ConnectionTasks, incoming dispatch)"]
    Domains --> Control["modules/moqt/control_plane (messages, handlers, TrackProperties, error codes)"]
    Control --> Version["modules/moqt/version (draft14 / draft18 adapter)"]
    Runtime --> Data["modules/moqt/data_plane (Object, codecs, ObjectLedger, streams)"]
    Version --> Transport["modules/transport (QUIC, WebTransport, QMux/WebSocket, Browser)"]
    Data --> Transport
    Runtime --> Exec["modules/executor (Tokio native / wasm-bindgen-futures wasm32)"]
```

| Public module | Holds |
| --- | --- |
| `moqt::` | `Endpoint`, `Session`, publisher and subscriber facades, token refresh, transport markers, general errors |
| `moqt::subscribe`, `publish`, `fetch`, `namespace` | Options and handlers of those requests; `publish` also has `OriginalPublisher` |
| `moqt::object` | The draft-independent `Object` and its stream and datagram senders and receivers |
| `moqt::server` | Accepting connections, server configuration, certificates |
| `moqt::client` | The high-level client session |
| `moqt::executor` | Tasks, sleep and clocks for callers that also build for `wasm32` |
| `moqt::wire` | Draft-14 numeric error codes for the SDK bindings. Control framing is crate-private. |
| `moqt::test_support` | `test-support` feature: a session pair over in-memory QMux, usable on tokio's paused clock |

Top-level modules only re-export from `modules/`. Everything builds on `wasm32`, except `QUIC` and `NATIVE`; `BROWSER` exists only there.

## Transport Layer (`modules/transport`)

Only `Endpoint<T>` and `SessionCreator<T>` are generic over the transport. Sessions and streams are type-erased, so one process can keep sessions of different transports in one collection.

### Transport Markers
| Marker | Stack | Use |
| --- | --- | --- |
| `QUIC` | `quinn` | Raw QUIC only, for inter-relay links and native clients. No WebSocket fallback. |
| `NATIVE` | `quinn` and a TCP listener | A server takes WebTransport and raw QUIC on one UDP port, and QMux over `wss://` on the same TCP port number. A client picks the transport by URL scheme. |
| `BROWSER` | `web-sys` `WebTransport`, and QMux over `WebSocket` | `wasm32` client only. |

- **WebSocket fallback**: a client races `moqt://` or `https://` against `wss://` on the same host and port. The first dial gets a head start of 200 ms (`BROWSER`: 500 ms, when it also dials WebTransport a second time). The winner is not cached. Only opening the transport falls back; a failed `SETUP` is returned as it is.
- **Bidirectional stream limit**: `max_concurrent_bidi_streams` (default 1,000) bounds the streams a peer keeps open. draft-18 uses one per request in flight. quinn allocates state for every allowed stream on each connection, so only inter-relay connections raise it (to 10,000). QMux always uses the default.
- **Remote streams announced** (`stream_allowance.rs`): for the same reason a server announces at most 128 streams of each direction at the handshake. It raises a direction to the configured limit once the peer has opened 64 of them, so a peer that opens more than 128 at once waits one round trip. A stream counts once data is sent on it, so a peer that reserves 128 streams gets no more until it has written to 64 of them. A draft-18 `PUBLISH` that answers a `SUBSCRIBE_TRACKS` does not wait: without a free stream it sends `PUBLISH_BLOCKED`, and that track stays refused for the life of the `SUBSCRIBE_TRACKS`. The relay never sends `SUBSCRIBE_TRACKS`.
- **Connection receive window**: a server connection holds at most `connection_receive_window` bytes of unread data (default 16 MiB). The relay's inner port uses 128 MiB, because it carries many tracks. Without it the bound is stream count × stream window, about 2 GiB. A client sets none, so streams it leaves unread do not stall the others.
- **UDP receive buffer**: every native QUIC endpoint asks for an 8 MiB socket receive buffer. The OS may cap or refuse it; the bind still succeeds, and a server logs a `WARN` with the size it got.
- **Early HTTP/3 SETTINGS**: the server sends its SETTINGS with its handshake messages, so a browser connects in 2 round trips instead of 3. Nothing else leaves, and no connection is returned, before the handshake completes. After a HelloRetryRequest the ALPN is known later, so that connect waits. 0-RTT data from clients is not accepted.
- **Certificates**: one TLS client configuration per `Endpoint` is reused across moves and reconnects. A server reads its PEM files again once a minute. New handshakes get the new pair; if the pair is not valid, the current one stays.
- **Protocol negotiation**: transports know no draft. They negotiate a list of protocol names that `version` gives them.

**Connect timing logs** (`connect_timing.rs`, native only)
- A successful connect logs one event, `transport connected`, with the timing of the winning attempt. A failed or losing attempt and every accept log their own.
- `connect_id` groups the attempts of one connect. `connect_attempt_id` matches an attempt to the server's accept: the initial destination connection ID on QUIC and WebTransport, the `moqt-connect-attempt-id` upgrade header on WebSocket. An attempt that ends before the server gets the ID cannot be matched.

### QMux over WebSocket (`modules/transport/qmux`, `modules/transport/websocket`)
QMux (`draft-ietf-quic-qmux-02`) over WebSocket (`draft-lcurley-qmux-websocket-00`), for networks that block UDP and browsers without WebTransport.

- **Limits** match the QUIC server configuration: 1 MiB per stream, 16 MiB per connection, the same stream counts and a 30 s idle timeout.
- **Sending**: control frames, then datagrams, then streams by priority. Each stream has a 64 KiB quota, so a high-priority stream never waits behind buffered low-priority data. The datagram queue holds 1 MiB and drops the oldest.
- **Receiving** never waits for the application. The advertised windows bound what is buffered.
- `Session::url_scheme` returns `wss`, so a GOAWAY target keeps the WebSocket.

## Version adapter (`modules/moqt/version`)

Everything above `version` works on draft-independent intents, with the draft-14 control structs as the shared internal model. `version/<draft>` maps them to the wire. `DEFAULT_VERSIONS` is draft-18, then draft-14.

**What a new draft touches.** The wire format, setup and receive tasks of a draft stay in `version/<draft>`: no draft-specific task goes into `runtime`, and `transport` stays free of drafts. The rest of the crate still changes:
- `Version` and `ControlChannel` are closed enums, so a new draft adds match arms wherever a rule differs, also in `relay` and the SDKs. This is on purpose: the compiler lists the places, and trait objects have `Send` and object-safety problems on `wasm32`.
- New protocol features add public fields to options and handlers, which their callers then fill in.
- For scale: draft-23 sessions changed over 40 non-test files outside `version/`, and its range filters over 40 more.

**Rules**
- **Negotiation**: the server's order wins. `moq-00`, or WebTransport without a subprotocol, is draft-14, so a server leaves out the subprotocols it lists after draft-14.
- **Values a draft cannot carry**: draft-14 numbers stop below 2^62 and draft-18 has no `DoesNotExist` status. Such a send fails with `UnencodableObject`, which names the field, so the caller knows whether to skip an object or give up a group.
- **SUBSCRIBE and PUBLISH of one track never share a role** (draft-18 §5.1, applied to draft-14 too). `TrackSubscriptions` records, per connection, which kind of request holds each role of a track:
  - A request of the other kind is refused: this side's fails unsent with `DuplicateSubscription`, the peer's gets `DUPLICATE_SUBSCRIPTION` (draft-14: `INTERNAL_ERROR`) before any event.
  - When they cross, the PUBLISH survives. This side's unanswered SUBSCRIBEs are withdrawn before the `Publish` event and fail with `RequestFailure::Withdrawn`, even if an answer is read later.
  - On draft-18, a peer's second request of the same kind waits up to 1 s for the role, without blocking other requests, because a new SUBSCRIBE can overtake the reset of the old one's stream. One release admits at most one waiter. draft-14 accepts it at once.
  - This side may send a second request of the same kind. The caller's previous one may still be unsubscribing, and the peer decides.
  - A late response never restores a request that was replaced.
- **Ending a draft-18 request**: before this side sends the last message, it stops reading, so a later `REQUEST_UPDATE` raises no event. Update answers the application already gave are written before `PUBLISH_DONE`. A `PUBLISH_DONE` received before this side answered the `PUBLISH` keeps its half open for that answer (§5.1), and a `REQUEST_OK` still owed to a `REQUEST_UPDATE` follows a `PUBLISH_OK` (§10.9).
- **Joining FETCH on draft-18** waits for the subscription it names only while that Request ID can still arrive: one of the peer's, smaller than the FETCH's own.

### Draft-14 vs. Draft-18 Mapping

| Aspect | `draft14` | `draft18` (`draft-ietf-moq-transport-18.txt`) |
| --- | --- | --- |
| Control streams | One bidirectional stream. A message is written by its own task, so a dropped caller never leaves it partial or skips its Request ID. A late response is withdrawn. | One control stream per side, and one bidirectional stream per request. Dropping a request resets its stream (§5.2). Cancelling a peer's answered request ends this half with FIN instead, so the response is not discarded (§3.3.2). |
| `FETCH` lifetime | Ends with the response stream | Ends once both `FETCH_OK` and the end of the response are sent. A cancel or an error resets both streams. |
| `TrackProperties` | Mapped to parameters and Group Order | The received bytes are kept unless a setter changed them (§2.5). A malformed Immutable Property is `MALFORMED_TRACK`, an unknown Mandatory Property `UNSUPPORTED_EXTENSION` (§2.5.1). |
| Namespace subscription | One `SUBSCRIBE_NAMESPACE` for namespaces and tracks | `SUBSCRIBE_NAMESPACE` and `SUBSCRIBE_TRACKS`. A `NAMESPACE` reaches the application as `PUBLISH_NAMESPACE` with a made-up ID counting down from the top, which no peer request takes. |
| `PUBLISH` for a namespace subscription | No `PUBLISH_BLOCKED` | Sent only if a stream can open at once, else `PUBLISH_BLOCKED` (§6.1) |
| Updates | `SUBSCRIBE_UPDATE` has no response (§9.10) and always states its range. `OriginalPublisher` does not let one move the start back. | Each `REQUEST_UPDATE` is answered, in arrival order and after the request's own answer. One left unanswered for 10 s fails, and the application must send `PUBLISH_DONE` `UPDATE_FAILED` (§10.9.1). A started write finishes even if the caller drops, so answers match their updates. A priority or Forward State update leaves `SUBSCRIPTION_FILTER` out, as a restated relative one could move the start (§10.9); `end_before_group` states it, also when a dropped call recorded the same end. |
| `REDIRECT` | None; sent as `INTERNAL_ERROR` | `REQUEST_ERROR` with the target (§10.6.1). A received one fails the request with `RequestFailure::Redirected`. A Redirect that the peer would close the session over is answered with `INTERNAL_ERROR`. |
| Data plane | Fields in full | Delta-encoded FETCH objects. A missing priority is the track's default (§12.4). |

On both drafts, an update, `NEW_GROUP_REQUEST` or `UNSUBSCRIBE` for a subscription that already ended on a connection sends nothing there and returns `Ok`.

## Session Establishment & Runtime (`modules/moqt/domains`)

- **Client**: `Endpoint::connect(url)` opens the transport, then waits at most 30 s for `SERVER_SETUP`. In a move, both together have 10 s.
- **Token**: `ClientConfig::authorization_token` is a token, a provider asked before every `CLIENT_SETUP`, or a shared value that the caller also reads.
- **Token refresh**: `Session::refresh_token` sends the new token in a `TRACK_STATUS` on `[appId]/update_auth_token`, a convention with the relay.
  - A given or shared token is stored, refused or not, and later connections present it. A provider is still asked before every `CLIENT_SETUP`.
  - `TokenKeeper` is the only refresh policy. It refreshes 5 min before expiry, or halfway through a shorter lifetime, and retries until the token expires.
  - `appId` and `exp` are read through a `TokenClaimsReader` from the caller, so `moqt` does not depend on the workspace's JWT schema.
- **Server**: `Endpoint::accept` returns before the handshake, so a slow peer does not hold up the next one. The handshake and the wait for `CLIENT_SETUP` have 10 s each, because a peer that answers keepalives would otherwise stay forever.
- **PATH and AUTHORITY**: the server serves every authority and path, because the token picks the app. It checks only that they are well-formed on QUIC and QMux, and absent on WebTransport. A client closes on a server that sends either.

### `Session` Background Tasks (`ConnectionTasks`)

```mermaid
flowchart LR
    Peer["Transport Connection"] --> CR["ControlReceiver"]
    Peer --> Uni["UniStreamReceiveTask (concurrent header reads)"]
    Peer --> DG["DatagramReceiveTask"]
    Peer --> DW["DisconnectWatchTask"]
    CR -->|"Requests"| App["Session::receive_event() / MigrationTask"]
    CR -->|"Responses"| Waiters["inflight_requests oneshots"]
    CR -->|"PUBLISH_DONE"| PDE["PublishDoneExpiryTask (Stream Count / 10 s)"]
    Uni --> Sinks["Connection::object_sinks / fetch_notification_map"]
    DG --> Sinks
```

All five tasks stop when `ConnectionTasks` drops, so they never keep a session alive. When a session ends with its connection closed, the uni stream and datagram tasks are left to run out instead, so readers still get what the transport holds. A second `GOAWAY`, or one with a URI from a client, closes with `PROTOCOL_VIOLATION` (§9.4).

### Data stream opens
Each connection opens one data stream at a time through its `StreamOpenQueue`. The opened stream goes to the waiter with the highest priority, the earliest among equals.

- **Why**: quinn wakes every waiting open when stream credit returns, and they race. Without the queue, a track that queues many groups could take the credit ahead of a more important one.
- The open in flight outlives the waiter that started it, so no opened stream is lost.
- FETCH responses rank above every subgroup stream, as their send streams do.

### `TrackWriter` / `TrackReader`
- **`TrackWriter`** writes one subgroup per group and one payload per object. `start_group_at` announces the IDs it skips as a Prior Group ID Gap, so tracks of a switching set can start at the same IDs. The writer of an `OriginalPublisher` takes the gap from the track's numbering instead, so a group it passed in Forward State 0 or failed to open is never announced as nonexistent.
- **`TrackReader`** reads the subgroup streams concurrently into a channel of 64 objects, which pushes back on QUIC. Order is guaranteed only within a subgroup. A reset ends only its stream. Only `MalformedTrackError` ends the track with an error.

**Late-join helpers**
- `subscribe_current_group` sends SUBSCRIBE and a Joining FETCH together, in one round trip. A refused FETCH falls back to live objects.
- `subscribe_group_start` (draft-18 §5.1.3.1) asks for a new group when the current one is already long, and falls back to the Joining FETCH after 1 s. What arrives meanwhile is held and replayed after the FETCH, even if the FETCH fails. If a new group's first object arrives in time, what was held is skipped. If the track ends during the wait, the reader yields what was held and ends. It sends no FETCH then, because nothing bounds the wait for a stream that never arrives.

### `OriginalPublisher` (`domains/original_publisher.rs`)
Opt-in state of an Original Publisher; relays do not use it. Each track has one numbering, one cache, and one outlet with a send task per subscription; a `PUBLISH` of a session that follows `GOAWAY` has one per connection that takes it ([`session-migration.md`](session-migration.md) "Publishing to both connections").

**Writes**
- A write is numbered, cached and queued on every outlet under one lock, so all sessions get the same order. Replies are awaited after unlocking.
- Numbering never wraps; it fails at `u64::MAX`. `write_transform` builds the object before its number is taken, so a failed build leaves no hole.
- A new Publisher Priority applies from the next group, on live streams, in the cache and in FETCH.
- A track sends subgroups or datagrams, fixed by its first object. Another retention is refused after registration, because the cache keeps the first.
- The cache holds at most 256 MiB per track, 60 s of a 35 Mbps track. The oldest objects go first, the newest never. A FETCH that reaches a dropped object starts at the next group, so it never gets a group without its start.
- A `NEW_GROUP_REQUEST` starts a group only after 2 s or 60 objects of the open one (§10.2.13).

**Subscriptions**
- `publish` calls run one at a time. `release` and `end_track` wait for them, so an `UNSUBSCRIBE` right after `PUBLISH_OK` finds its outlet.
- A `PUBLISH` the peer unsubscribed from is not sent again on that connection, only after the session moved to a later one.
- A session never has both a subscribed and a published outlet for one track.
- In Forward State 0 an outlet sends nothing. A group that got every object ends as usual once a later one starts. A group that has an object withheld is left, and its stream is reset when the outlet next opens one or ends, because a FIN would say the group is complete, and an earlier reset would discard what the peer has not read yet. On resume, the outlet opens a new stream inside the current group (§11.4.3). A group whose stream was lost, as after STOP_SENDING, stays skipped.
- `publish_on_demand` starts in Forward State 0 and reports whether anyone wants the objects (§10.10). `subscribed` tells a track nobody takes from one that is only paused.
- `end_track` withdraws an unanswered `PUBLISH`, finishes the open groups, and sends `PUBLISH_DONE` with the exact Stream Count. Numbering and cache stay for FETCH and a later publish.
- `handle(event)` answers the requests of registered tracks and returns every other event. An update is applied and also returned.

### `NamespaceWatchers` & `client`

`NamespaceWatchers` (crate-internal) answers `PUBLISH_NAMESPACE` and tells every watcher whose prefix matches. A namespace is withdrawn only once no request that announced it is left: on draft-18 the end of an older request can arrive after the namespace was published again. A watcher holds at most one pending event per namespace, the latest, so a slow reader's memory is bounded by the peer's namespaces.

#### `client` — the client session
The client entry point for every language (`modules/client/`, API in [`sdk.md`](sdk.md)). It wraps `moqt::Session`, and one event loop passes each event through `Routes`.

**Event dispatch order**: `EventHandler`s in the order they were added → `OriginalPublisher` → `NamespaceWatchers` → a default answer, which accepts `SUBSCRIBE_NAMESPACE` and rejects an unknown `SUBSCRIBE` or `PUBLISH`.

**Invariants**
- The tables are never locked across an `.await`.
- The end of the session ends every watch, `done`, `next_subscriber` and `demand_change`. One registered after that is already ended.
- A `Subscription` is read by object or by group, whichever is called first.
- Dropping a `Subscription`, a `NamespaceWatch` or a `TrackWatch` that has not ended sends its unsubscribe from a spawned task, so nothing is sent outside a runtime.
- A new watch of the same prefix sends its `SUBSCRIBE_NAMESPACE` only after that `UNSUBSCRIBE_NAMESPACE`. The draft-14 message names only the prefix, so in the other order it would end the new watch.
- GOAWAY and reconnects stay in `moqt::Session`.

### `SessionContext` & `Connection` State
- **`Connection`** (one per transport connection) owns the `ControlChannel`, the wire IDs and their mapping, the object sinks by wire alias, the FETCH streams, and the requests it serves.
- **`SessionContext`** (one per session) owns the current and previous `Connection`, the event channel, the receivers by logical ID, the duplicate checkers, and the requests to send again after a move.
- **Logical IDs**: the application sees one ID per request and track alias for the whole session. The types `LogicalRequestId` / `WireRequestId` and `LogicalTrackAlias` / `WireTrackAlias` keep the two apart. On a session that never moves they are equal, so it sees the draft's IDs. The mapping is by block, so it keeps no state per request or object. Rules: [`session-migration.md`](session-migration.md#request-ids-and-track-aliases).
- `Session::publishes_namespace` lets a caller skip its own namespaces, which a relay echoes (draft-14 §6.1).

### Request spans
Each outbound request runs in its own span, with the wire `request_id` of its last attempt, `duration_ms` and `outcome` (`ok`, `rejected`, `timeout`, `failed`). `moqt.session.connect` closes before the session tasks start, so they do not hold the trace open.

**`TRACE_CONTEXT` (`0x1fff`)** is this repository's extension. `CLIENT_SETUP` carries the `traceparent` of the connect span, and `SERVER_SETUP` declares support. Requests carry it only if the peer declared it, because draft-18 §10.2 closes the session on an unknown parameter. `moqt` does not depend on OpenTelemetry: applications register `set_trace_context_provider` and `set_trace_context_joiner`.

## Control Plane (`modules/moqt/control_plane`)

- **`TrackProperties`** is the only source of a track's cache duration, delivery timeout, group order and default priority. A track with Mandatory Properties is never sent to a draft-14 peer (§2.5.1).
- **Error codes** are typed. An unknown code becomes `INTERNAL_ERROR`, as does one the peer's draft lacks. Only `UNSUPPORTED_EXTENSION` becomes `NOT_SUPPORTED` on draft-14.
- **`TrackNamespace` and `TrackName`** are bytes, compared byte for byte (§2.4.1). Their text form (draft-18 §1.5) is used in logs and in the relay's Redis keys.
- **Handlers** stay on the connection their request arrived on. The first answer wins, and a later one sends nothing. A request handler dropped without an answer sends `NOT_SUPPORTED`.
- **Responses**: after a `SUBSCRIBE_OK`, the next message waits until the caller has registered its receiver, so a `PUBLISH_DONE` right behind it is not lost. This holds on both drafts.

## Data Plane & Dispatch (`modules/moqt/data_plane`, `runtime/dispatch`)

- **`Object`** is independent of draft and transport form. Extension headers keep their order and unknown entries, so a relay forwards them unmodified (draft-14 §10.2.1.2).
- **`ObjectLedger`** finds conflicting duplicates of a track's objects (draft-14 §8.1, draft-18 §9.1). It ignores extension headers and `DoesNotExist`.
  - It keeps the newest 1,000,000 objects, about 65 MB or 3.5 hours at 80 objects/s. A conflicting duplicate of an older object is not detected.
  - The ledgers of one session share that total (8,000,000 on inter-relay sessions). At the limit, the track being written forgets its own oldest object.
- **`StreamDataSender`** lets the transport keep an object payload of 1 KiB or more, or a payload piece of 16 KiB or more, until the peer acknowledges it, instead of a copy, so the streams of different subscribers share it. Shorter ones are copied, so a small piece does not pin the read buffer it is a slice of. A write the transport takes only part of leaves a rest that is copied when short (`UnwrittenChunks`): quinn counts only the lengths it holds against its send window, so a few unacknowledged bytes would otherwise keep a whole payload allocated.
- **`StreamDataReceiver`** can also hand over a payload in pieces, so a relay forwards an object before its last byte. `receive` is cancel-safe, and any error is final.
- **Datagrams** that are too large are dropped and reported as `TooLarge` (§10.3, §11.3).
- **FETCH responses** can mark a range as unknown on draft-18 (§11.4.4.2). Where the draft cannot say so, the response is reset instead.
- **`stream_priority.rs`** packs the scheduling fields (§7.2) into negative numbers, so control streams (0) always go first. Group positions above 4095 and subgroup IDs above 7 tie.

## Key Invariants & Performance Invariants

### Protocol & Wire Invariants

**Streams**
- **A dropped send stream is reset, never finished** (draft-14 §10.4.3). A FIN would make a partial subgroup look complete.
- **On WebTransport, a stream dropped after the close was requested stays open until the connection has closed.** The close code goes out later, and a peer that first sees the draft-18 control stream end closes with `PROTOCOL_VIOLATION` (§3.3) and reports no code.
- **A reset ends a send that waits for flow control** (draft-18 §5.2). Otherwise a requester that reads nothing could not have its `FETCH` cancelled.
- **Length caps**: a payload above 16 MiB, or extension headers above 128 KiB, fail the stream (§12.1, §13.5). Longer extension headers are not sent either.
- **Object streams can overtake the draft-18 control stream** (§3.3). Up to 100 are held unread until the session is set up, and further ones are stopped. Streams are read for their type one at a time, so one that sends nothing delays the control stream.
- **A control stream that does not start with `SETUP`** closes a draft-18 session (§3.3). One that is reset before its type is read cannot be recognized, so setup then ends by timeout.
- **A broken MUST in a draft-18 data stream closes the session**, in relays and clients. A FIN inside an object and an unknown status are only SHOULD in the draft and fail the stream alone, as does a length above the local cap. The relay also closes on the status.
- **Tokens on draft-18** (§10.2.2): one that does not decode closes with `KEY_VALUE_FORMATTING_ERROR`.

**Request IDs and limits**
- **No gaps**: writes are serialized with their Request IDs, and a peer's gap closes with `INVALID_REQUEST_ID` (§9.1).
- **Open requests on draft-14** are bounded by `max_concurrent_bidi_streams` on the accepting side, as draft-18's streams bound them. The connecting side bounds nothing: it chose its server, and a relay keeps one `PUBLISH_NAMESPACE` open per watched namespace.
- **One spare Request ID**: a peer with all its requests open can still send `SUBSCRIBE_UPDATE`. A new request on that ID gets an error answer. The session stays open, because `TOO_MANY_REQUESTS` is only for an ID at or above the limit (§9.5).
- **Unknown IDs**: a live track alias used twice closes with `DUPLICATE_TRACK_ALIAS` (§9.8). A response with an unknown ID or a `SUBSCRIBE_UPDATE` with a future one closes with `PROTOCOL_VIOLATION`, a `PUBLISH_DONE` with a future ID with `INVALID_REQUEST_ID`.

**Timeouts and withdrawals**
- **Requests**: 10 s for an answer, then `RequestFailure::Timeout`, and the session stays open. More than 100 abandoned draft-14 requests close it. SUBSCRIBEs withdrawn for the peer's PUBLISH do not count, because the peer need not answer them.
- **Control writes on a server** have 10 s, then the session closes with `CONTROL_MESSAGE_TIMEOUT`, so a client that grants no credit cannot hold a sender. A client's writes have no deadline, because its network may come back before the idle timeout. Data streams have none either.
- **A withdrawn request** fails with `Withdrawn`, not `SessionClosed`, so it never waits for a move.
- **Updates of one subscription are serialized** by one mutex, from reading the current state through the send. The stored state, the state carried to a new connection and the wire order therefore agree, and a later update cannot widen the End Group (draft-14 §9.10). The mutex is taken before the `carried` read lock. A move holds that lock for writing and does not take the mutex, so they cannot deadlock.

### Buffering, Backpressure & Lifecycle Invariants
- **Objects before their subscription**: up to 256 objects per unknown alias and 1,024 per connection are held for 10 s, because data can arrive before `SUBSCRIBE_OK`.
- **Bounded queues**: 1,024 unread datagrams per subscription, dropping the newest. 1,024 unread events, then the connection's reader waits, which pushes back on the transport.
- **After an unsubscribe**, late objects of the alias are discarded for 10 s.
- **After `PUBLISH_DONE`**, a subscription ends once Stream Count streams have arrived, or after 10 s. It is always 10 s for a count of 0 and for datagrams. A receiver nobody claimed stays readable.
- **The end of a subscription is recorded before its `OK`** is accepted or written, so a `PUBLISH_DONE` right behind it is not missed. The session makes up a `PublishDone` when none came: `INTERNAL_ERROR` for a draft-18 stream that just ended, `GOING_AWAY` for a connection left behind or a GOAWAY on a draft-18 request stream.
- **The end of the session ends its readers**, after what is queued. The `EndObjectSinks` guard drops their senders when its last owner drops:
  - The two receive tasks own it, so a closed connection first delivers what the transport still holds.
  - In a session that follows GOAWAY, `ConnectionTasks` owns it too. A lost connection keeps its senders until the session retires it or gives up, because the new connection takes them over.
  - Limit: after `Session` is dropped while another handle is held, a subgroup stream still open keeps its reader until that stream ends.
- **When the session ends, `Subscription::done` resolves before the readers end**, so a caller can tell an ended session (`None`) from an ended track.
- **Priority before data**: a stream's priority is set before its header is written.
- **`Session::close`** waits up to 2 s until finished streams are acknowledged, because closing a QUIC connection discards what is not (RFC 9000 §10.2). QMux has no acknowledgement, so there it waits until the FIN is written to the WebSocket.
- **Runtime**: the session stack uses `modules/executor`, never Tokio I/O or `std::time::Instant`, so it runs on `wasm32`. `tokio::time` panics there, and `JoinSet` needs a Tokio runtime, so `TrackReader` polls its subgroup readers in a `FuturesUnordered`. All of them share one task, which the relay does not pay for, since it does not use `TrackReader`. The browser `sleep` takes `setTimeout` from the global object, because a Web Worker has no `Window`. `set_spawn_wrapper` carries telemetry scopes into spawned tasks.

### Performance Invariants (Must Hold for Every Draft)
1. **Uni-stream headers are read concurrently** once the session is set up: a stalled header never blocks later streams.
2. **Closing a stream does not wait** for the peer to acknowledge the FIN. Only `Session::close` waits, for all streams at once.

## Testing Conventions
Unit tests are colocated. Codec properties are in sibling `properties` modules ([proptest.md](../decisions/proptest.md#moqt)). Cross-crate suites are under `tests/`.

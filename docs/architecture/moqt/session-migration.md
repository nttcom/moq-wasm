# Session Migration Inside `Session`

## Status
Accepted (2026-10-16)

## What
A client `Session` follows server `GOAWAY` transparently (draft-14 §3.5). Callers keep their `Session`, `Subscription`s, receivers, senders, handlers, logical request IDs, and track aliases across connections. Replaced `moqt::MigratingSession` and the browser's TypeScript switchover (both deleted).

## Context
`MigratingSession` hid request IDs behind handles and only delivered objects. The browser's message-level API exposes request IDs and track aliases to JS, so it had to reimplement migration in TypeScript. Moving the ID map into `Session` gives Rust and browser callers one implementation.

## Design

### Migration Sequence

```mermaid
sequenceDiagram
    participant App as Application
    participant S as Session (logical)
    participant Old as Previous Connection
    participant New as New Connection
    Old-->>S: GOAWAY (target URI)
    S->>New: Dial new connection (backoff 0.5 s doubling to 10 s while Old lasts)
    S->>New: Re-send carried namespaces and PUBLISHes, then carried SUBSCRIBEs
    Note over S,New: While the attempt is pending, answer new track requests; namespace events and follow-ups wait for the move
    Note over Old,New: GroupCutover hands old groups from Old, new groups from New
    Note over Old,New: Publishers fan out to New (next group) and Old (until UNSUBSCRIBE)
    S->>Old: Close with NO_ERROR once OpenSubgroups == 0, no owed group & quiet (5 s / 10 s cap)
```

### Layering
`Session` is the logical session; per-connection state lives in `Connection` (transport, `ControlChannel` + wire ID allocator, local track aliases, GOAWAY state, wire-alias object sinks, FETCH stream notifications) with reader tasks in `ConnectionTasks`.

`Session` holds:
- Current `Connection` (plus previous `Connection` during migration)
- Logical request table and one shared event channel
- Handle to the `Endpoint`'s connection creator (reuses socket/transport, including `BROWSER`)
- `MigrationTask` (handles `GOAWAY`; dials the new connection with the reconnect backoff while the previous one lasts)

Requests sent during migration wait for carried requests to re-send so none are missed. `Publisher`, `Subscriber`, and outbound handlers resolve the active connection at send time; incoming request handlers pin the connection the request arrived on so answers go back there.

### Turning It Off
Controlled by `ClientConfig::follow_go_away` (default `true`). When `false`, `GOAWAY` is delivered as a `SessionEvent` with no migration. Server-side sessions never migrate.

| Client | `follow_go_away` | Reason |
| --- | --- | --- |
| `relay → relay` (`inter_relay_connection_manager`) | `false` | Relays handle peer `GOAWAY` by subscribing alternate publishers ("GOAWAY sequence"). |
| `broadcast`, `recorder`, `egress-gateway`, `ingest-gateway` (pull commands), `moq-cli`, `wasm` | `true` | Transparent switchover. |

### Request IDs and Track Aliases
Each connection numbers its own requests. The application keeps a logical ID across connections. The connection generation orders migrations and does not form part of an ID.

- **Request IDs**. A fixed session keeps wire IDs unchanged. When the client follows GOAWAY, the first connection keeps wire IDs below `2^62`. Each connection maps other IDs in blocks of `2^32` from a shared session counter. Only new requests allocate blocks. Follow-ups look up the mapping.
- **Carried requests**. A reissued SUBSCRIBE or PUBLISH keeps its original logical ID. The new connection records both directions of the mapping so a follow-up can use the correct wire ID. The migration task translates subscription references in queued SUBSCRIBE_UPDATE, UNSUBSCRIBE and PUBLISH_DONE events when it forwards them, after the connection has recorded the mappings.
- **Track aliases**. This endpoint assigns aliases from a single session counter. Peer aliases follow the same identity rule as request IDs on the first connection. For other peer aliases, the session allocates one logical alias per track. Object sinks use the wire alias for lookup and pass the logical alias to the reader.

### Subscribing Side

**Re-send & filters**
- **Filter**: Carried subscriptions re-send with current Forward state and `NextGroupStart` (or `AbsoluteRange` starting after the newest handed-out group, keeping `End Group`).
- **`SUBSCRIBE_UPDATE` state**: Updates replace carried Forward state and priority; setting `End Group` converts the carried filter into an `AbsoluteRange`.
- **Updates across a move**: An update goes to the current connection and to a previous one still open, and only the current one's answer is waited for and decides it. A previous one gets the update only if it allows its Range Filters and has credit for it at once, and a failed write there is ignored. An update whose answer fails after the session moved to a connection that took the subscription over succeeds, as the carried state already held it; it tells no Largest Object. An answer that times out (10 s) while the previous server is still open and no move has committed fails the update, even if the move commits later.
- **Refused re-sends**: A subscription the new server does not accept stays on the previous connection and ends with it: its receiver ends and the application gets a `PublishDone` event (`GOING_AWAY`), as for a `PUBLISH_DONE`.
- **Skipped re-sends**: Not re-sent if `PUBLISH_DONE` already ended it, or if an `AbsoluteRange`'s `End Group` already started on the previous connection (kept open up to 10 s until its streams finish).
- **Ended while moving**: A `PUBLISH_DONE` that arrives while the `SUBSCRIBE` is unanswered or being retried gives it up (draft-18 resets its request stream; draft-14 sends `UNSUBSCRIBE` when the late `SUBSCRIBE_OK` arrives). The previous connection stays open until it drops the subscription's receiver, once the Stream Count of `PUBLISH_DONE` has arrived or its 10 s grace period has passed, so streams still to come are delivered. Once the new server has accepted the `SUBSCRIBE`, the subscription goes on there: the application gets the `PublishDone` event and still receives what the new server sends, whose own `PUBLISH` of the track is a duplicate.
- **`PUBLISH_DONE` after the commit**: From the previous connection for a carried subscription it only signals drain and is suppressed.

**Deduplication & FETCH**
- **`GroupCutover`**: Both connections feed the same `DataReceiver`. Because a `SUBSCRIBE` only delivers objects after `SUBSCRIBE_OK`'s Largest Object (draft-14 §9.7), `GroupCutover` leaves mid-way groups to the previous connection, taking groups before cutover from the previous connection and the rest from the new one (per subgroup stream or datagram), dropping duplicates before the app sees them. While the cutover is waiting, the next group from either connection is taken by whichever arrives first; the cutover is fixed at the group after the newest the previous connection handed out, and not before the new subscription's first whole group, when the new connection first delivers. Releasing the previous connection neither fixes nor changes a waiting cutover: the release wait only asks whether the previous connection still owes a group before it, so a group arriving there between groups still reaches the app. The newest is kept after the previous connection closes, so a lagging relay's groups are not delivered twice. This relies on publishers never reusing a location: a publisher that numbers groups on the new connection lower delivers nothing there until its Group IDs pass that newest group.
- **Cross-draft & `ObjectLedger`**: Streams/datagrams validate against their arriving connection's draft (a draft-14 → draft-18 move may mix subgroup streams and datagrams). `ObjectLedger` lives on the logical session so cross-migration and FETCH copies are still checked for conflicts.
- **In-flight & Joining `FETCH`**: In-flight `FETCH` keeps reading on the previous connection and resumes on the new connection from after the last received location through `FETCH_OK`'s End Location if cut off (descending `FETCH`es are not retried). `fetch_relative_joining` uses a Joining `FETCH` only on the subscription's original connection (draft-14 §9.16.2 requires `LargestObject`); after migration, it sends a Standalone `FETCH` for the same range.

### Publishing Side
`PUBLISH_NAMESPACE` and `PUBLISH` re-send on the new connection. `StreamDataSenderFactory` and `DatagramSender` fan out streams/datagrams to every connection whose peer still takes the track—the new one from the next group, and the previous one until `UNSUBSCRIBE` (draft-22 §7.6.1). Covers both `PUBLISH`- and `SUBSCRIBE`-initiated tracks, transparently below `OriginalPublisher`. A track ending with `publish_done` keeps its connections from closing until its `PUBLISH_DONE` is written there. On draft-18, an `UNSUBSCRIBE` that the connection being left sends for a `PUBLISH` while the move is pending waits for the move to end: the `PUBLISH` is sent again on the new connection, and the application is told only if that connection refuses it or the move fails. Otherwise, a `PUBLISH` the peer unsubscribed from on every connection it was on is not carried; `OriginalPublisher::publish` sends it again once the session is on a later connection (`UnsubscribeHandler` carries the generation of the connection that was current at the `UNSUBSCRIBE`). A `PUBLISH` the new connection did not accept ends with the previous connection and is not sent again on the new one.

### Events
- `receive_event` delivers events from all connections translated to logical IDs. Once the attempt has the carried writer lock and starts the new connection's tasks, requests on the connection being migrated that the application answers (`SUBSCRIBE`, `PUBLISH`, `FETCH`, `TRACK_STATUS`) are forwarded until the move commits; nothing from the new connection is read while the attempt waits for that lock. Namespace events (announcements, withdrawals, notifications and namespace subscriptions), follow-ups and life-cycle events wait until the move commits, preserving their arrival order. Deferred events still count against the connection's unread event budget, but the migrating connection's readers are not held back by that budget, so carried answers can still arrive while it is full; once more than 2 × `MAX_UNREAD_EVENTS` events are held back, the attempt fails and is retried.
- A request received on the connection being migrated resolves its send targets (`Publisher::create_stream`, `create_fetch_stream`) to that connection while the move is pending and to it as current after the move; outbound requests stay on the current connection until the move commits.
- A failed or cancelled attempt closes its connection, clears the pending connection, and reports each request it still holds as served or accepted as ended once with its kind's terminal event (`Unsubscribe` for a `SUBSCRIBE`, `PublishDone` for an accepted `PUBLISH`, `FetchCancel` for an unfinished `FETCH`); a finished `FETCH` and an unsubscribed `PUBLISH` are no longer held, so they are not reported. Retiring the previous connection reports its remaining ones the same way. Its carried `PUBLISH`es are cleaned from the publish subscriptions. A track that ended before its replay is skipped, and one that ends while its replay is pending gets `PUBLISH_DONE` on the new connection with Stream Count 0, since the new connection served no stream for it.
- Carried `PUBLISH` and `SUBSCRIBE` tracks are reserved on the new connection from before its tasks start, each until its own replay finishes, including refusal or failure; a crossing `SUBSCRIBE` or `PUBLISH` of the same role is refused as a duplicate meanwhile (except on draft-23 a `SUBSCRIBE` of a track with a carried `PUBLISH`, sent or not: it survives the crossing and reaches the application. Once it is accepted, or while it is unanswered when the `PUBLISH` is due, the `PUBLISH` is not sent or ends as `DuplicateSubscription`, and the publish subscription ends with the previous connection; a `SUBSCRIBE` rejected before the `PUBLISH` is due leaves the `PUBLISH` to serve the track, and one rejected after that leaves the track undelivered on the new connection), and a `SUBSCRIBE` the new server refused while its crossing `PUBLISH` was unanswered is retried. A subscription that is not sent again (Skipped re-sends) is not reserved, and a `PUBLISH_DONE` releases its reservation. Limit: a refused `PUBLISH` is not held until the `SUBSCRIBE` is answered, so when the new server `PUBLISH`es a track whose `SUBSCRIBE` it never accepts, that track is not delivered.
- `GOAWAY` is consumed when `follow_go_away` is enabled.
- `Disconnected` fires once when the current connection closes without replacement; previous connection `Disconnected` and `ProtocolViolation` events are dropped.
- Re-announced `PUBLISH_NAMESPACE` from the new relay is delivered as-is so the app can re-acknowledge it.
- A `PUBLISH_NAMESPACE_DONE` from the previous connection is dropped when the current connection has a live announcement of the same namespace. Each connection tracks the namespaces it announced to the application and has not since withdrawn (`Connection::announced_namespaces`), across both drafts.

### Dialing the GOAWAY target
- **Target**: The New Session URI, or the current URL when it is empty (draft-14 §9.4, draft-18 §10.4: the client MUST use the URI). It also becomes the URL later reconnects dial.
- **Retries**: A failed attempt (refused dial, rejected namespace, timeout, cancellation) closes the attempt's connection and is retried with the reconnect backoff for as long as the current connection lasts; the session keeps running on it meanwhile. A `SETUP` token rejection allows only one retry, after which the session stays on the current connection.
- **Current connection closes**: A reconnect trigger below keeps the attempts going for at most 60 s from the close. Any other close lets only the attempt in flight finish.

### Reconnecting after a lost connection
When `follow_go_away` is `true`, `Session` also replaces an unexpectedly lost connection via migration to its current URL:

- **Triggers**: Connection closed without a termination code (network drop / relay restart), closed by the server with `GOAWAY_TIMEOUT` or `NO_ERROR` after a `GOAWAY` (the close the `GOAWAY` announced, as a relay restarting in place sends), or `EXPIRED_AUTH_TOKEN` when `ClientConfig::authorization_token` has a *different* token than the rejected one: a provider's next token, or one `Session::refresh_token` stored since (repeating the same token ends the session). Local closes and all other termination codes end the session.
- **Backoff & cap**: Retries starting at 0.5 s, doubling up to 10 s, for at most 60 s (~relay cache TTL). A `SETUP` token rejection (`UNAUTHORIZED`, `EXPIRED_AUTH_TOKEN`) allows only one retry. `Session::closed` stays pending and no `Disconnected` fires during retries.
- **Namespace subscriptions**: draft-23 lets subscriptions to a prefix overlap, so a move sends each distinct carried one again (identical ones share a request, and later `PUBLISH`es name the ID of the latest); before draft-23 it sends one per namespace. The application knows a `SUBSCRIBE_TRACKS` only by the session-wide Request ID `subscribe_tracks` returned: `subscribe_tracks_id` of a `PUBLISH` is mapped to it on every connection. A `SUBSCRIBE_TRACKS` whose Range Filters the new server does not take is not sent without them: the move goes on without it, and the application gets a `PublishDone` event (`GOING_AWAY`) with its Request ID when the previous connection retires. Draft-14 sends no option.
- **Cut-off requests**: `SUBSCRIBE_NAMESPACE`, `PUBLISH_NAMESPACE`, `PUBLISH`, or `SUBSCRIBE` interrupted before a response release the `carried` lock and retry on the new connection (failing only if the session ends). Namespace requests enter `carried` on send (rejection/timeout, or dropping an unanswered `PendingPublishNamespace`, removes only that record; `UNSUBSCRIBE_NAMESPACE`/`PUBLISH_NAMESPACE_DONE` and an incoming draft-14 `PUBLISH_NAMESPACE_CANCEL` clear all records for the namespace; the end of a draft-18 `PUBLISH_NAMESPACE` request stream removes only that request's record). A `PUBLISH_NAMESPACE` refused or cancelled after a migration re-announced it is withdrawn with `PUBLISH_NAMESPACE_DONE` on the other live connections that announced it; while another request still announces the namespace, draft-18 cancels only that request there and draft-14, which cannot, sends nothing. A refused `SUBSCRIBE_NAMESPACE` is withdrawn with `UNSUBSCRIBE_NAMESPACE` from each live connection on which no other carried subscription keeps its wire subscription (the namespace on draft-14; the namespace and kind on draft-18). A draft-14 `SUBSCRIBE_NAMESPACE_OK` arriving after its request timed out removes that request's record and is withdrawn the same way, from its own connection only. Such a decision, and `unsubscribe_namespace`'s, is written while holding `namespace_writes`, which a `SUBSCRIBE_NAMESPACE` holds from recording itself through its own write, so a withdrawal never ends a subscription sent after its decision; the draft-18 wait for the peer to end its streams comes after. Other requests and timeouts still fail normally.
- **No gap fill**: Once the new connection takes over, the lost connection retires immediately; subscriptions resume from the next group start without filling missed objects.
- **Closed during a GOAWAY move**: A move that completes after the current connection closed retires that connection at once, like a reconnect; when `Session::close` closed it, the move closes the new connection and the session ends.

### Closing the Previous Connection
Closes with `NO_ERROR` once the peer takes no published tracks there, every subscription not sent again because `PUBLISH_DONE` ended it has lost its receiver (Skipped re-sends and Ended while moving), and a single wait over all carried subscriptions finds a quiet moment; also when the server closes it, or when the session ends:
- A `SUBSCRIBE` the peer sent counts as taken from its receipt until its `UNSUBSCRIBE`, its `PUBLISH_DONE` is written, or the application refuses it or drops its handler unanswered. An accepted `FETCH` counts until its response ends (close, reset or drop); an accepted `PUBLISH` from the peer does not keep the connection open and is only reported when the connection ends.
- **Quiet release**: at one moment under the `object_sinks` lock, no carried track has an open subgroup stream on the previous connection and no track owes a group before its cutover (`previous_owes_group`). The previous connection is released once that has held for a **1 s** quiet period; a group taken from it restarts the wait, while streams the cutover refuses do not. No message tells that the peer will open no further stream, so a gap between two groups and an idle track (such as a catalog) differ only in time. Releasing leaves the cutover waiting, so the next group from either connection is delivered.
- Long-lived groups are capped by a **5 s** grace once every track has cut over or is idle, which is waited for up to **10 s**.
- Un-unsubscribed `SUBSCRIBE`s from the previous server, and `PUBLISH`es rejected by the new server, then emit an `Unsubscribe` event; remaining served requests emit their terminal event (`Unsubscribe`, `PublishDone` or `FetchCancel`).

## Alternatives
- **Keep `MigratingSession` + add ID map in wasm**: Duplicates ID mapping in both wasm and `moqt` once Rust callers need stable IDs.
- **Keep TypeScript switchover**: Forces maintaining migration logic in two languages.

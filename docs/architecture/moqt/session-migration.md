# Session Migration Inside `Session`

## Status
Accepted (2026-10-16)

## What
A client `Session` follows a server's `GOAWAY` by itself (draft-14 §3.5). Callers keep their `Session`, `Subscription`s, receivers, senders, handlers, logical request IDs and track aliases across connections. What happens to each kind of request is in one table: [Requests during a move](#requests-during-a-move).

## Context
The browser's message-level API exposes request IDs and track aliases to JS. With the ID map inside `Session`, Rust and browser callers share one implementation.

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
    S->>New: Send again SUBSCRIBE_NAMESPACE, PUBLISH_NAMESPACE, PUBLISH, then SUBSCRIBE
    Note over S,New: While the attempt is pending, answer new track requests; namespace events and follow-ups wait for the move
    Note over Old,New: GroupCutover hands old groups from Old, new groups from New
    Note over Old,New: Publishers fan out to New (next group) and Old (until UNSUBSCRIBE)
    S->>Old: Close with NO_ERROR once OpenSubgroups == 0, no owed group & quiet (5 s / 10 s cap)
```

### Layering
`Session` is the logical session. Per-connection state is in `Connection`, whose reader tasks are in `ConnectionTasks`.

- `Session` holds the current `Connection`, the previous one while it drains, the requests to send again (`carried`) and one event channel for all connections.
- It dials through the `Endpoint`'s connection creator, so a move reuses the socket or, on `BROWSER`, the transport.
- `Publisher`, `Subscriber` and outbound handlers pick the connection when they send. Outbound requests use the current connection until the move commits.
- A handler of an incoming request stays on the connection the request arrived on, so its answer goes back there.

### Turning it off
`ClientConfig::follow_go_away` (default `true`). With `false`, `GOAWAY` arrives as a `SessionEvent` and the session stays where it is. Server-side sessions never move.

| Client | `follow_go_away` | Reason |
| --- | --- | --- |
| `relay → relay` (`inter_relay_connection_manager`) | `false` | A relay handles a peer's `GOAWAY` by subscribing to other publishers ("GOAWAY sequence"). |
| Every other client | `true` | The move is transparent. |

### Request IDs and track aliases
Each connection numbers its own requests. The application sees one logical ID per request for the whole session.

- **Request IDs**: The first connection's IDs are their own logical IDs, below `2^62` when the session follows GOAWAY. Later connections map their IDs in blocks of `2^32` from a session counter that starts at `2^62`. Only new requests allocate blocks; follow-ups look the mapping up.
- **Requests sent again** keep their logical ID. The new connection records the mapping both ways, so a follow-up finds the right wire ID.
- **Track aliases**: This side assigns aliases from one session counter. A peer's alias on a later connection gets a new logical alias, except for a subscription sent again, which keeps its own. Object sinks look up the wire alias and hand the logical one to the reader.

### Requests during a move
Each cell states what the code does. `n/a`: nothing applies. **Not handled**: the code has a gap.

- **Attempt**: one try to move. It connects, sends the requests again and commits. **Commit** is the moment the new connection becomes the current one.
- **Order**: `SUBSCRIBE_NAMESPACE`, `PUBLISH_NAMESPACE`, `PUBLISH` one by one, then all `SUBSCRIBE`s in parallel.
- **Retry**: a rejected request is sent again every 0.5 s until 10 s after the attempt started sending. A `PUBLISH` is tried once. A timeout or a REDIRECT is not retried.

| Request | Sent again on the new connection? | Not sent again when | New server refuses it | An answer, end or withdrawal arrives during the move | Released on the previous connection; event |
| --- | --- | --- | --- | --- | --- |
| `SUBSCRIBE` sent | Yes, with the current Forward State and priority and without NEW_GROUP_REQUEST. `LargestObject` and `NextGroupStart` become `NextGroupStart`. `AbsoluteStart` and `AbsoluteRange` keep their start, raised to the group after the newest one handed out. `AbsoluteRange` keeps its End Group. | `PUBLISH_DONE` ended it, a group at or past its End Group was handed out, its receiver is gone, or the peer's `PUBLISH` started it. | Retried. Then it stays on the previous connection and ends with it. A `SUBSCRIBE_OK` that reuses a track alias closes the new connection with `DUPLICATE_TRACK_ALIAS` and ends the session. | `PUBLISH_DONE` from the previous server: before the new answer, the new `SUBSCRIBE` is withdrawn; after it, the subscription goes on at the new server. The application gets `PublishDone` in both cases. After the commit a moved subscription gets none. `PUBLISH_DONE` from the new server is delivered after the commit. The application's unsubscribe waits for the move, then goes to every live connection. | Moved: the [quiet release](#closing-the-previous-connection), no event. Ended by `PUBLISH_DONE`: once its receiver is removed. Finished range: once its open subgroups end, at most 10 s; if the connection retires before its `PUBLISH_DONE`: `PublishDone` (`SUBSCRIPTION_ENDED`). Refused: `PublishDone` (`GOING_AWAY`). |
| `SUBSCRIBE` served | No. The new server subscribes by itself. | Always | n/a | Answered on the connection it arrived on. One from the new server reaches the application during the move, its `UNSUBSCRIBE` after the commit. | On `UNSUBSCRIBE`, `PUBLISH_DONE` written, a refusal, or its handler dropped unanswered. It counts from its receipt. If the connection ends first: `Unsubscribe`. |
| `PUBLISH` sent | Yes, with its original options; `OriginalPublisher`'s reports the Largest Object of that moment. `OriginalPublisher` starts on the new connection at the next object its `PUBLISH_OK` filter passes, or, on subgroup streams, at the next group if an object was written since that `PUBLISH` (a track that never starts another group then sends the new server nothing more); a `Publisher` stream factory from the next subgroup on. | The application ended the track, or the peer unsubscribed on every connection. `OriginalPublisher::publish` sends the second kind again on a later connection. | Not retried. The track stays on the previous connection and ends with it. | Track ended before its turn: skipped. Ended while unanswered: `PUBLISH_DONE` with Stream Count 0. `UNSUBSCRIBE` from the previous server: draft-18 holds it until the move ends, draft-14 applies it at once. The application is told only when no connection takes the track. Forward State, filter, priority and New Group Request in the new `PUBLISH_OK`: `OriginalPublisher` applies them to the new connection. With `Publisher`: **not handled** (ignored). | On `UNSUBSCRIBE`, or `PUBLISH_DONE` written. If the last connection that takes it ends first: `Unsubscribe`. |
| `PUBLISH` accepted | No. The new server's `PUBLISH` is a new request, without a group hand-over. | Always | n/a | `PUBLISH_DONE` is delivered from either connection, from the new one after the commit. | It does not hold the connection. When the connection ends: `PublishDone` (`GOING_AWAY`). Accepted while the connection retires: **not handled** (its end is never reported). |
| `PUBLISH_NAMESPACE` sent | Yes, every one the session still announces | Withdrawn, refused or cancelled before, or announced only to the peer's namespace subscriptions (`begin_publish_subscribed_namespace`) | Retried, then the attempt fails | A refusal or cancel by one server waits for the move, then withdraws the namespace on the other connections that announced it. If another request still announces it, draft-18 cancels only that request and draft-14 sends nothing. A cancel raises `PublishNamespaceCancel`. The application's withdrawal goes to every live connection. | It does not hold the connection; no event |
| `PUBLISH_NAMESPACE` received | No. The new server announces it again, and the application answers again. | Always | n/a | Events from the new server wait for the commit. `PUBLISH_NAMESPACE_DONE` from the previous server is delivered by the [rule for earlier connections](#namespaces-of-a-retired-connection). `publish_namespace_cancel` goes to the current connection only. | It does not hold the connection. `PublishNamespaceDone` [after a wait](#namespaces-of-a-retired-connection), unless a live connection announces the namespace. |
| `SUBSCRIBE_NAMESPACE` sent | Yes, one request per namespace, on draft-18 one per namespace and kind | Unsubscribed, refused or timed out before | Retried, then the attempt fails | A refusal, a timeout or a late draft-14 `OK` drops this request, and withdraws the subscription where no other request needs it. Unsubscribing waits for the move, then goes to every live connection. | It does not hold the connection; no event |
| `SUBSCRIBE_NAMESPACE` received | No. The new server subscribes by itself. | Always | n/a | Events from the new server wait for the commit. `UNSUBSCRIBE_NAMESPACE` from the previous server is delivered by the [rule for earlier connections](#namespaces-of-a-retired-connection). | It does not hold the connection. `UnsubscribeNamespace` [after a wait](#namespaces-of-a-retired-connection), unless a live connection subscribes to the prefix with an overlapping interest. |
| `FETCH` sent | Only the rest, and only if the previous connection cuts the response off after the commit: from after the last received object to the End Location of `FETCH_OK`, with the fill timeout that is left. | Descending order, no `FETCH_OK` or no response stream yet, nothing left, or cut off before the commit (a lost connection). The `FETCH` then fails. | The original read error is returned | The response goes on over the previous connection. | It does not hold the connection; no event |
| `FETCH` served | No. The fetcher sends the rest again. | Always | n/a | Answered on the connection it arrived on. One from the new server reaches the application during the move. | Once accepted, when its response ends (close, reset or drop). If the connection ends first: `FetchCancel`. Accepted while the connection retires: **not handled** (its end is never reported). An unanswered one does not hold the connection. |
| `TRACK_STATUS` sent | No | Always. It fails if its connection closes first. | n/a | The answer is read from the connection it was sent on. | It does not hold the connection; no event |
| `TRACK_STATUS` received | No | Always | n/a | Answered on the connection it arrived on. One from the new server reaches the application during the move. | It does not hold the connection; no event |
| `SUBSCRIBE_UPDATE` / `REQUEST_UPDATE` sent | Not as a message. The new `SUBSCRIBE` carries the updated Forward State and priority, and an updated End Group as an `AbsoluteRange`. | NEW_GROUP_REQUEST is not carried. | As for `SUBSCRIBE` | It goes to every live connection, and the current one's answer decides. If that answer fails after a move that took the subscription over, the update succeeds without a Largest Object. An answer that times out (10 s) before a commit fails it. | n/a |
| `SUBSCRIBE_UPDATE` / `REQUEST_UPDATE` received | No | Always | n/a | Delivered with the logical ID, from the new server after the commit. For a `PUBLISH` on both connections, `OriginalPublisher` applies it to the connection it arrived on. Both have one logical ID, so an application that uses `Publisher` and handles updates itself cannot tell them apart: **not handled**. | n/a |

Two more rules apply to all requests:

- New outbound `SUBSCRIBE`, `PUBLISH`, namespace requests and updates wait while the attempt sends the old ones again, so none is missed. If a `SUBSCRIBE`, `PUBLISH`, `SUBSCRIBE_NAMESPACE` or `PUBLISH_NAMESPACE` is cut off before its response, it releases the lock and is sent again on the new connection. It fails only if the session ends.
- `SUBSCRIBE` and `PUBLISH` tracks are reserved on the new connection before its tasks start, each until its own replay finishes or `PUBLISH_DONE` ends the subscription. A crossing request of the same role is refused as a duplicate meanwhile. Limit: a refused `PUBLISH` is not kept, so if the new server publishes a track whose `SUBSCRIBE` it never accepts, that track is not delivered.

### Group cutover
Both connections feed the same `DataReceiver`. `GroupCutover` picks one connection per group, so the application sees no duplicate.

- A `SUBSCRIBE` only delivers objects after the Largest Object of `SUBSCRIBE_OK` (draft-14 §9.7). The previous connection therefore keeps the groups before the cutover, and the new one delivers the rest.
- The cutover is fixed when the new connection first delivers: at the group after the newest one the previous connection handed out, and not before the new subscription's first whole group. Until then, the next group is taken from whichever connection brings it first.
- Releasing the previous connection does not fix the cutover.
- The newest group is remembered after the previous connection closes, so a lagging relay's groups are not delivered twice.
- This relies on publishers never reusing a location. A publisher that numbers groups lower on the new connection delivers nothing until its Group IDs pass the newest group.
- A stream or datagram is checked against the draft of its connection. A move from draft-14 to draft-18 may mix subgroup streams and datagrams.
- `ObjectLedger` belongs to the session, so copies from both connections and from FETCH are still checked for conflicts.
- `fetch_relative_joining` sends a Joining `FETCH` only on the subscription's first connection, because draft-14 §9.16.2 requires `LargestObject`. After a move it sends a Standalone `FETCH` for the same range.

### Publishing to both connections
A track goes to every connection whose peer still takes it (draft-22 §7.6.1). This covers tracks started by `PUBLISH` and by `SUBSCRIBE`.

- `SessionContext` owns which connections take a `PUBLISH`, each with the `PUBLISH_OK` it accepted it with and what its `PUBLISH` reported. A `Publisher` sender looks them up for every subgroup stream and datagram.
- `OriginalPublisher` owns what it sends to each: one outlet per connection, with its own Forward State, filter, End Group, priority, writer and `PUBLISH_DONE` Stream Count. One outlet with settings per connection would still need a writer per connection, to stop one connection in the middle of a group and rejoin it.
- The new server resolves its viewers' filters against the Largest Object the `PUBLISH` reports. Objects written since then are neither reported nor sent to it, so their group would reach viewers with a hole: the outlet then starts at the next group, whatever an update asks for.
- It brings its outlets in line with those connections before using them. A move adds and drops connections without an application event, so a task per `PUBLISH` does the same on each change, and the demand follows.
- `end_track` marks the `PUBLISH` ended before it reads the connections, so one a move adds later gets its `PUBLISH_DONE` from the move.
- draft-18 holds an `UNSUBSCRIBE` from the connection being left because the `PUBLISH` is about to be sent again. On draft-14 the track stays reachable by `SUBSCRIBE` through its announced namespace.
- `UnsubscribeHandler` carries the generation of the connection that was current at the `UNSUBSCRIBE`. `OriginalPublisher` uses it to not publish again to the server that refused the track.

### Events
- Events that name a subscription carry its logical ID.
- `SUBSCRIBE`, `PUBLISH`, `FETCH` and `TRACK_STATUS` from the new server are forwarded during the move. Otherwise a peer waiting for those answers could block it. All other events wait for the commit and keep their order.
- Nothing is read from the new connection while the attempt waits for unanswered outbound requests on the current one.
- Deferred events do not hold back the new connection's readers, so its answers still arrive. Above 2 × `MAX_UNREAD_EVENTS` deferred events, the attempt fails and is retried.
- A failed attempt closes its connection. It reports each request it still served or had accepted as ended, once, with the event in the table.
- `GOAWAY` is consumed. `Disconnected` fires once, when the current connection closes without a replacement. `Disconnected` and `ProtocolViolation` of the previous connection are dropped.

### Namespaces of a retired connection
The router records on each connection the peer's announcements and namespace subscriptions it told the application of. What a retired connection leaves is held for **15 s**, then reported ended unless a live connection has the same, also one the application has not answered yet: refusing that one later reports nothing.

- **Same**: an announcement of the namespace, or a subscription to the prefix with an overlapping interest (`NamespacesAndTracks` overlaps both others).
- **Earlier connections**: an end from a previous connection, or of a held record, is delivered only if that record still has the entry and no live connection has the same. An end from a previous connection while the current one has the same leaves the entry in the record: it is reported after the wait if the application refuses the current one's. An end from the current connection is always delivered and also removes the same from earlier records. What the current connection announces removes nothing.
- **Retiring**: the events still queued from the connection are handled first. An end read later stays in the record and is reported after the wait.
- **Why a time**: the new server announces and subscribes again in its own time, after a reconnect always later, and no message says that it is done. Reporting at once would make every broadcast vanish and come back.
- **One wait**: each retirement and committed move restarts it for everything held, and it does not run while no server is connected. A retired connection's record replaces the same entries of earlier ones.
- A refusal, `publish_namespace_cancel` or accepted prefix update reaches a held record too. Identical events (draft-14 ends carry no Request ID) are delivered once. A failed attempt records nothing.
- `Disconnected` covers what is still held when the session ends.

### Dialing the GOAWAY target
- **Target**: the New Session URI, or the current URL when it is empty (draft-14 §9.4, draft-18 §10.4). Later reconnects dial it too.
- **Limits**: 10 s to connect.
- **Retries**: a failed attempt is retried for as long as the current connection lasts, after 0.5 s, doubling up to 10 s. The session keeps running on the current connection. A token refused in `SETUP` allows one retry; then the session stays where it is.
- **Current connection closes meanwhile**: a reconnect trigger below keeps the attempts going for at most 60 s from the close. Any other close lets only the running attempt finish.

### Reconnecting after a lost connection
With `follow_go_away`, a lost connection is replaced in the same way, at the current URL.

- **Triggers**:
  - A close without a termination code (network drop, relay restart).
  - A server close with `GOAWAY_TIMEOUT` or `NO_ERROR` after a `GOAWAY`, as a relay that restarts in place sends.
  - `EXPIRED_AUTH_TOKEN`, if `ClientConfig::authorization_token` now has a different token. Repeating the same one ends the session.
- **Refused token**: one refused in `SETUP` allows one retry, as in a move. A second refusal ends the session.
- Local closes and all other codes end the session.
- **Limit**: the backoff above, for at most 60 s (about the relay's cache TTL). `Session::closed` stays pending and no `Disconnected` fires meanwhile.
- **Readers go on**: the lost connection keeps the readers' senders until the session retires it or gives up, so a reader sees no end during the retries.
- **Writers go on**: while the session has not ended, an `OriginalPublisher` write that a lost connection cut off, or that could open no stream (a browser refuses one once the peer's stream limit is used up), returns `WriteOutcome::NotSent`, not an error, so a publisher keeps writing through the retries. Numbering and the `FETCH` cache advance as usual.
- **No gap fill**: once the new connection takes over, the lost one retires at once. Subscriptions resume from the next group, and missed objects are not fetched.
- **Closed during a GOAWAY move**: if the current connection closed before the commit, it retires at once, as in a reconnect. If `Session::close` closed it, the move closes the new connection and the session ends.
- A `GOAWAY` read after this side closed the connection starts no move.

### Withdrawing a namespace request
- `namespace_writes` is held from the decision to withdraw a namespace subscription through its write, and by a new `SUBSCRIBE_NAMESPACE` from its record through its own write. Otherwise a withdrawal could end a subscription sent after the decision.
- The draft-18 wait for the peer to end its streams comes after the lock.
- draft-14 compares subscriptions by namespace, draft-18 by namespace and kind.

### Closing the previous connection
It closes with `NO_ERROR` once every request that holds it (last column of the table) is released. It also closes when the server closes it or the session ends.

- **Quiet release**: no moved track has an open subgroup stream there or is owed a group before its cutover, and this has held for **1 s**. A group taken from the previous connection restarts the wait. Streams the cutover refuses do not.
- **Why a time**: no message says that the peer will open no more streams. A gap between two groups and an idle track, such as a catalog, differ only in time.
- **Cap**: long groups get **5 s** after every track has cut over or is idle. That state is waited for at most **10 s**.
- The cap covers moved subscriptions only. A track the peer still takes and an unfinished served `FETCH` hold the connection until they end.

## Alternatives
- **An ID map in `wasm` on top of a separate migrating session**: rejected. Both `wasm` and `moqt` would hold a map once Rust callers need stable IDs.
- **Migration in TypeScript**: rejected. The logic would exist in two languages.

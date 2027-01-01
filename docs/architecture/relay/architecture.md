# `relay` architecture

## Status
Living document. It holds the relay's parts, the rules they keep, and the reasons for them. Step-by-step behaviour is in the code ([What an architecture doc holds](../README.md#what-an-architecture-doc-holds)). Update it when a part, a rule, or a reason changes.

## Scope
The relay sends each publisher's tracks to the subscribers, caches objects in memory and optionally on disk, and serves `FETCH` from the cache or from a publisher. Relays that share a Redis form a cascade: a viewer on one relay reaches a publisher on another. The relay follows the relay sections of draft-14 and draft-18.

## Parts

```mermaid
flowchart TB
    RS["relay_server/ (startup, accept loops, drain)"] --> CP["control_plane/ (SessionWorkers, sequences/*, Forwarder, Resolver)"]
    CP --> NR["namespace_registry/ (NamespaceRegistry, NamespaceState)"]
    CP --> Casc["cascading/ (RelayRouteRegistry, InterRelayConnectionManager)"]
    Casc --> NR
    NR --> Sess
    Casc --> Dir["directory/ (InMemoryLocalPubSubDirectory, Track, Producer, Consumer)"]
    Dir --> DP["data_plane/ (ingress, cache, egress)"]
    DP --> Sess["session/ (Session/Publisher/Subscriber traits, SessionRepository)"]
    CP --> Auth["auth/ (VTS verifier, ClaimPolicy, refresh, expiry)"]
    Sess --> Dom["domain/ (TrackKey, DeliveryControl, NewGroupRequestGate, ...)"]
    Auth --> Dom
    Obs["observability/ (StatsCollector, StatsExportTask)"] -.->|"read-only"| Sess
    Obs -.-> Dir
    Obs -.-> DP
    Obs -.-> Casc
```

| Directory | Holds |
| --- | --- |
| `relay_server/` | Startup, accept loops, session intake, graceful drain |
| `modules/session/` | The relay's `Session`, `Publisher` and `Subscriber` traits (implemented by `moqt` and by test mocks), `SessionRepository`, per-session send queues |
| `modules/domain/` | Types shared by the other parts |
| `modules/directory/` | The tracks, their producers and consumers, and the rendezvous holds |
| `modules/namespace_registry/` | Namespace publications, namespace subscriptions, and what each session was told |
| `modules/auth/` | Token verification, claim checks, request gate, token refresh, expiry |
| `modules/control_plane/` | One worker per session, and one sequence per MoQT request |
| `modules/data_plane/` | `ingress/` (publisher to cache), `cache/` (memory and disk), `egress/` (cache to subscriber) |
| `modules/cascading/` | The Redis route registry and the connections between relays |
| `modules/observability/` | Statistics collection and export |
| `modules/test_support/` | Mocks and harnesses for tests |

A **producer** is one publisher's subscription that feeds a track. A **consumer** is one downstream subscription of a track.

Each state has one owner. Three are aggregates: `Track`, `SessionEntry`, and `TrackCache`. Four hold what spans them: `SessionRepository`, `InMemoryLocalPubSubDirectory`, `NamespaceRegistry`, and `NamespaceRoutes` (the track routes and watched namespaces this relay registered in Redis). A state change under a lock returns what to send. The caller sends it after it releases the lock, never under a `Track` lock or in `Drop`.

## Startup and transport
[`services/relay/README.md`](../../../services/relay/README.md#configuration) lists the environment variables. They are read once at startup and passed on as config, so the data plane reads none itself.

- **Client port**: QUIC, WebTransport and secure WebSocket. It keeps the default limit of 1,000 bidirectional streams, because quinn allocates state per allowed stream, also for a viewer who is not authenticated yet.
- **Inner port**: QUIC only, for other relays. Both ends of an inter-relay connection allow 10,000 bidirectional streams, because draft-18 keeps one open per request. The inner port also has a 128 MiB connection receive window (16 MiB on the client port), because one connection carries many tracks.

## Shutdown
The relay drains on the first `SIGINT` or `SIGTERM` and exits at once on the second (`relay_server/drain.rs`, draft-14 §3.5). The order matters, because several relays may stop together in a blue/green switch:

1. The relay stops accepting clients and empties its `public_host` in Redis, so that no other relay sends clients to it. The inner port stays open.
2. With clients connected, it waits until 1 s after the signal before it reads the possible targets. Relays that stop together get their signals at different times (48 and 181 ms apart, measured on Kubernetes). A client sent to a relay that is stopping too cannot be sent on, because a second `GOAWAY` is a protocol violation (draft-14 §9.4).
3. It marks itself `draining` in Redis, so that peers route no new subscription to it.
4. It sends every client a `GOAWAY` with a target, and every relay peer one without. A peer relay then subscribes elsewhere.
5. It waits for the clients to leave, up to `RELAY_DRAIN_TIMEOUT_SECS` from the first `GOAWAY`. It then closes the rest with `GOAWAY_TIMEOUT` and allows 3 s for the close frames to go out.

Rules:

- A relay whose own withdrawal from Redis failed names no target. The withdrawals of the other stopping relays may be missing too.
- Each client goes to the `active` relay with the fewest client sessions, counting those already assigned. Ties go to the lowest relay ID. Relays that drain together read the same counts, so each must spread its own sessions.
- Each Redis call of the drain gives up after 1 s. An unreachable Redis would otherwise hold it for about 9 s of reconnect backoff. The next heartbeat retries a failed `draining` mark.
- The `GOAWAY`s go out concurrently, inside the drain timeout, so that one stuck session holds back no other.
- While draining, the relay also releases subscriptions that a publisher started with `PUBLISH`, once nobody watches the track (draft-22 §6.6.1). A held `SUBSCRIBE` or an unanswered forwarded `PUBLISH` counts as watching.

## Event pipeline

```mermaid
flowchart LR
    Repo["SessionRepository::add"] -->|SessionAdded| SW["SessionWorkers (spawn & reap)"]
    SW --> Worker["Per-Session Worker (select! mailbox-first, FIFO per source)"]
    Moqt["moqt::Session::receive_moqt_session_event"] --> Worker
    MB["SessionEntry unbounded mailbox (internal SessionEvent)"] --> Worker
    Worker --> Gate["auth::request_gate::authorize_request"]
    Gate --> Seq["sequences::{Subscribe, Publish, Fetch, ...}"]
```

- **Isolation**: a worker reads only its own session and handles its events in order. Whatever depends on another peer runs outside the worker, so that a slow peer cannot stall the session: a `SUBSCRIBE` waiting for a publisher, an upstream `FETCH`, a forwarded `PUBLISH`, and the reply to a forwarded `PUBLISH_NAMESPACE`.
- **No deadlock between sessions**: a worker never waits for a message to another client session. Such messages are queued per target session. Only sends to relay peers are awaited, and `moqt` bounds every control message write.
- **Bounded queues**: a client session with more than 16,384 messages waiting in one queue is closed with `TOO_MANY_REQUESTS`. A Forward State update and a `NEW_GROUP_REQUEST` wait at most once per publisher and track and read their value when their turn comes, so a subscriber that repeats them adds nothing.
- **Authorization**: the gate reads the session's current token for every request. A token refresh, a Joining `FETCH` and follow-up requests need no check of their own.
- **Spans**: a request span continues the peer's `TRACE_CONTEXT` and passes it upstream, so one request is one trace across relays. Long-lived spans root their own trace and link back.
- **Cleanup**: a leaving session leaves `SessionRepository` first, so that an upstream `SUBSCRIBE` still in flight sees that its publisher is gone. Its namespaces and tracks go next. A worker that panics gets the same cleanup, and its session closes with `INTERNAL_ERROR`.

### Token refresh
Draft-14 has no message to renew a token, so the relay uses a `TRACK_STATUS` that carries an `AUTHORIZATION TOKEN`. By convention its namespace is `[app_id]` and its track is `update_auth_token`; the relay reads neither. The relay ignores the parameter on every other message.

- The session must be a client, and the new token a client token of the same `app_id`.
- Success swaps the token, restarts the expiry timer, and answers `TRACK_STATUS_OK`. The new token applies to later requests only; existing subscriptions stay.
- Failure keeps the current token:

| Code | Cause |
| --- | --- |
| `NOT_SUPPORTED (0x3)` | Sent on an inter-relay session |
| `MALFORMED_AUTH_TOKEN (0x10)` | Bad alias, type or UTF-8 |
| `UNAUTHORIZED (0x1)` | Rejected, a relay token, or another `app_id` |
| `INTERNAL_ERROR (0x0)` | The VTS is down |

A client session is closed with `EXPIRED_AUTH_TOKEN (0x18)` when its token expires. Sessions this relay dialed never expire.

## Shared state

### Directory and `Track`
- Track and namespace names compare byte for byte. A prefix matches whole fields.
- Dropping a producer or consumer stops its task.
- Each `Track` has a generation, so that a late callback of a removed track never touches a recreated one.
- A track takes one producer per publisher.
- An ended downstream subscription stays readable to a Joining `FETCH` until its `PUBLISH_DONE` was sent or its subscriber leaves. Nothing else counts it as a consumer.

### Namespace registry
`NamespaceRegistry` is the only owner of namespace state, behind one lock that is never held across an `.await`. Separate async locks per key only order the sends and the route registry calls.

- **Decided on its turn**: each session has one announcement queue. Whether a `PUBLISH_NAMESPACE` or `PUBLISH_NAMESPACE_DONE` still goes out is decided when its turn comes, not when it is queued. The decision holds the `SessionRepository` lock, so nothing is recorded for a session that left.
- **Refusals**: a subscriber that refuses or cancels a namespace gets no `PUBLISH_NAMESPACE_DONE` for it and is not asked again about the same publication. A publication the refused announcement did not cover is still announced. A refusal names the announcement it answers, so a late one cannot remove a newer one.
- **New subscription**: a refusal counts only while the `SUBSCRIBE_NAMESPACE` that covered the namespace still does. A newer subscription is told of it again.
- **Order**: a subscriber gets the messages for one namespace in the order of the changes. Waiting announcements of one namespace merge, but never past a refusal.
- **Upstream order**: an upstream `SUBSCRIBE` waits for what that publisher's queue held at that moment, so that an earlier `UNSUBSCRIBE` goes first.

## Message sequences

### `SUBSCRIBE`
A `SUBSCRIBE` that has to wait does so outside the session worker, so answers go out as the waits end, not in arrival order. A Joining `FETCH` (draft-18 §10.12.2) or an update of a waiting `SUBSCRIBE` waits with it. `UNSUBSCRIBE` ends the wait without an answer.

**Rendezvous (draft-18 §10.2.6)**: a `SUBSCRIBE` with a `RENDEZVOUS_TIMEOUT` that finds no publisher is held for the requested time, at most `RELAY_RENDEZVOUS_TIMEOUT_SECS`, and then answered with `TIMEOUT`. Without the parameter, and always on draft-14, the answer is `DOES_NOT_EXIST` at once.
- The relay marks the namespace as watched before its first lookup. A publisher that appears later on another relay is then announced here, and an earlier one is found by the lookup.
- The relay's own upstream `SUBSCRIBE` asks for no rendezvous.

**Finding a publisher**: the relay asks every publisher of the track, of its namespace, or of a prefix of it (draft-18 §9.5, draft-14 §8.4). Local clients come first and then, for a client's `SUBSCRIBE`, other relays from Redis. The first `SUBSCRIBE_OK` starts the track. Clients are refused only once every attempt failed.
- An attempt unanswered for 2 s is **overdue**. It still counts if the answer comes, but the relay looks for other publishers meanwhile. The 2 s are well below the 10 s response timeout of `moqt`.
- The attempts belong to the track, not to the `SUBSCRIBE` that started them, so a cancelled subscriber leaves them to the others.
- Before anyone is refused, the relay looks again if someone arrived, or a publisher failed, since the last lookup. Clients and relays each have a round of lookups that later arrivals share. A lookup asks no publisher that is being asked or that the round already asked (a lost publisher is the exception, see below), so the lookups end by themselves. None starts after `MALFORMED_TRACK`.
- Only an unanswered attempt to an exact match keeps alive a track that lost its last producer. Once a lookup for clients started, prefix matches count too.
- A `PUBLISH_NAMESPACE` that arrives later joins the tracks under it that are still wanted (draft-14 §8.4, draft-18 §9.5).

**A `PUBLISH` crossing the relay's `SUBSCRIBE` (draft-18 §5.1)** is no failure. The attempt waits until the publisher's worker has handled the `PUBLISH`, and the waiting subscribers are served by it. After 10 s without a `PUBLISH` the attempt fails with `TIMEOUT`. An upstream `DUPLICATE_SUBSCRIPTION` never reaches a subscriber.

**Lost publisher**: when the last producer's session closed, here or at the upstream relay, the publisher may already be on another relay. While a client still consumes the track, the relay looks for publishers again instead of ending it.
- The upstream relay passes this on as the reason `publisher_session_closed`. Any other `PUBLISH_DONE` starts no lookup until a client subscribes.
- A round asks one publisher at most 3 times. More than once, because a relay that refuses may have the publisher by the next lookup. A publisher that timed out is not asked again.
- The track stays while such an attempt is open, even if nobody waits, so that a publisher never gets a second `SUBSCRIBE` for it.

**Largest Object**: `SUBSCRIBE_OK` must not count an object that arrived live after the relay took the `SUBSCRIBE`, however long it waited, because the subscriber gets that one live. What a publisher stated in the meantime does count. The relay therefore notes when it took the request and works out the Largest Object only when it answers. The Largest Object in `SUBSCRIBE_OK` is exactly where egress starts.

**Accepting**: the egress runner is ready before `SUBSCRIBE_OK` goes out. If the track is removed in between, the relay starts over, up to 3 times. It looks the track up again before it gives up its old claim on it, so that a track kept for an open attempt is not dropped.

### `PUBLISH`
1. The ingest starts and the producer joins the track. It replaces an earlier producer of the same publisher.
2. For a client's `PUBLISH`, the track route goes to Redis. It comes after step 1 so that a concurrent withdrawal sees the new producer and keeps the route. A failure here removes the producer and answers `PUBLISH_ERROR`.
3. The `PUBLISH` is forwarded to local `SUBSCRIBE_TRACKS` subscribers and to subscribed relays.
4. `PUBLISH_OK` goes out with the Forward State the relay wants.

- On draft-18 a session never gets its own track back (§6.1). On draft-14 it does (§6.1).
- An offer is checked again just before it is sent. A session that cancelled, moved its prefix or, on draft-18, now publishes the track gets nothing.
- The namespace announcement goes before the forwarded `PUBLISH`. A relay that subscribes in return would otherwise be refused.
- A track started by `PUBLISH` lives without consumers.

### `SUBSCRIBE_NAMESPACE` and `SUBSCRIBE_TRACKS`
The prefix is registered here and in Redis first. The OK goes out next, and the matching namespaces or tracks follow it (draft-14 §9.28). One job of the session's queue announces every matching namespace, so a prefix may match more namespaces than a session queue holds. It is queued before the first track is offered, and those offers wait for it; the `PUBLISH` of a track that arrives after the prefix is registered but before the job is queued can still go first. A failed Redis registration rolls the subscription back and refuses it. Overlapping prefixes of the same kind are refused with `PREFIX_OVERLAP` (draft-14 §9.28, draft-18 §10.18 and §10.19).

**Prefix update (draft-18 §10.9.2)**: the new prefix is registered before the old one is released, and only newly matched entries are announced. A refused update ends the subscription.

**Subscriptions at other relays**: for a client's namespace subscription, the relay sends each publishing relay one `SUBSCRIBE_NAMESPACE` per namespace. It does not use the client's prefix, because a withdrawal travels only on the request that announced the namespace (draft-18 §10.17).
- The prefixes on one relay session must not overlap (§10.18). A covered namespace is skipped, and a wider one replaces the narrower ones. Remote namespaces are handled from short to long for this reason. All changes on one relay session take turns.
- Clients keep their namespaces during a replacement. The relay ignores the withdrawals the replacement itself causes and defers all others until the answer. It then withdraws what neither Redis nor the namespace registry still has.
- A relay subscription ends once the subscribed namespace itself was withdrawn and the peer publishes nothing under it. Until then more announcements may be on the way.

### Split horizon
What came from a relay goes only to clients. The relay therefore forwards nothing between two other relays, and two relays can neither feed each other in a loop nor wait for each other.

- A relay peer sees only the namespaces and tracks of this relay's clients.
- A relay consumer is served only while the track has a client producer, or an attempt that is not overdue can bring one: an attempt to a client publisher, or a lookup that has not yet asked anyone. An attempt to another relay does not count. When the last of them goes, the relay ends its relay consumers with `PUBLISH_DONE` at once and keeps the client consumers. They get the reason the last producer ended with or, while other relays still feed the track, `publisher_session_closed`, which makes the peer look for the publisher again. The lookup for a lost publisher therefore keeps them until it asked only other relays.
- A `SUBSCRIBE` from a relay waits only for attempts to client publishers. It never waits for an attempt to a third relay. The asking relay looks elsewhere meanwhile, because its own attempt here becomes overdue.

### Updates and Forward State
- **Widening** the range of a subscription is a protocol violation on draft-14 (§9.10) and allowed on draft-18 (§10.9.1). A Start Location that moves back restarts delivery past the Largest Object, and `FETCH` serves the rest.
- **Applying an update**: from reading the Largest Object to applying the update, the delivery is marked `resuming`: nothing is sent or skipped meanwhile. The scheduler then takes up what opened in between, and a send task reads again what it had read, so what arrived in between goes out as the update says.
- **Early requests**: a request that may name a `PUBLISH` this relay forwarded is held until that `PUBLISH` was answered. The relay handles the peer's `PUBLISH_OK` and its next request in different tasks, so it may see the request first.
- **`NEW_GROUP_REQUEST` (draft-18 §10.2.13)** goes to all publishers with `DYNAMIC_GROUPS`, unless the requested group already exists or an equal or larger request is outstanding. A request in an upstream `SUBSCRIBE` counts only from its `SUBSCRIBE_OK`, so that a refused one holds none back.

A publisher that sent `PUBLISH` with Forward State `0` is **on demand**: it sends only while a subscriber that it serves wants objects. Every other upstream subscription stays at Forward State `1`.

What such a publisher published while paused is never sent live. Its Largest Object comes back in the `REQUEST_OK` of the update that resumes it (draft-18 §10.2.11). A request that turns delivery on is therefore answered only after the resume is:

- This holds for a `SUBSCRIBE`, and for a `REQUEST_UPDATE` to Forward State `1`, of a track that no publisher is sending. A track that is being sent waits for nothing.
- The wait is one round trip to the publisher and at most 1 s, which leaves room for one retransmission. It counts from the request, or from the write of the update when no request waits, so that a blocked write does not lengthen it.
- The waiting request counts as a subscriber that wants objects, so that the publisher is not paused again in between.
- During the wait of an update nothing is sent on the subscription, and what arrives is kept. Objects up to the answered Largest Object are left to a Joining `FETCH`, and later ones go out live. Each object thus reaches the subscriber once.
- Later updates and Joining `FETCH`es of the subscription wait behind it. An update that turns delivery off again takes effect up to 1 s late.
- Draft-14 has no answer to `SUBSCRIBE_UPDATE`, so nothing waits there.

```mermaid
sequenceDiagram
    participant S as Subscriber
    participant R as Relay
    participant P as Paused publisher
    S->>R: REQUEST_UPDATE Forward 1
    R->>R: take it, mark the delivery resuming
    R->>P: REQUEST_UPDATE Forward 1
    P-->>R: live Objects (held)
    P->>R: REQUEST_OK (Largest Object)
    R->>S: REQUEST_OK (Largest Object)
    R->>R: apply the update
    R-->>S: held and live Objects past it
    S->>R: Joining FETCH up to it
```

If the track ends during the wait, the answer still goes out first, then the kept objects, then `PUBLISH_DONE` with a Stream Count that includes them:

```mermaid
sequenceDiagram
    participant S as Subscriber
    participant R as Relay
    participant P as Publisher
    S->>R: REQUEST_UPDATE Forward 1
    R->>R: take it, mark the delivery resuming
    P->>R: Objects, then PUBLISH_DONE
    R->>R: end the subscription, keep its delivery control
    R->>S: REQUEST_OK (Largest Object)
    R->>R: apply the update
    R->>S: Objects past it
    R->>S: PUBLISH_DONE (Stream Count)
```

### `FETCH`
The relay never tells a subscriber that an object does not exist unless it knows so. A gap in a successful response, or an early End Location, says exactly that (draft-14 §9.16.3, draft-18 §10.12.3). Most rules below follow from this.

- **From the cache**: a range is served from the cache only if the cache knows every position in it, or if each missing position can still arrive live. See [Coverage](#coverage). Everything else goes upstream before `FETCH_OK`.
- **No current publisher**: while no publisher sends the track to the relay, the Largest Object known here may be behind. A range that reaches past what the cache knows then goes upstream.
- **Publishers**: the relay asks one publisher at a time, live producers first. It cancels a `FETCH_OK` that ends before an object known to exist and asks the next one.
- **Nobody gives the range**: the cache is checked again and may serve it by then. If the track was not being received and a publisher failed to answer, only a range the cache holds whole is served. The error is otherwise `INTERNAL_ERROR` after a short answer, else the last publisher's error, else `TRACK_DOES_NOT_EXIST`.
- **Fill budget**: the smaller of the subscriber's `FILL_TIMEOUT` and `MOQT_FETCH_FILL_TIMEOUT_SECS` bounds the whole wait, including the wait for the upstream `FETCH_OK`. When it runs out, the cache answers as for `FILL_TIMEOUT = 0`, or the relay refuses with `TIMEOUT` if an early End Location would hide objects it may not know of. Two kinds of `FETCH` have no such bound on the upstream `FETCH_OK`: a draft-14 one, which has no such parameter, and one with `FILL_TIMEOUT = 0` whose End Location only the publisher knows.
- **Unmarkable gaps**: a draft-18 response can mark most unknown ranges. A gap that ends in the group of the object before it can only be told by a reset (§11.4.4.2). If the relay already knows of one, it refuses the `FETCH` with `TIMEOUT` instead of sending `FETCH_OK`. A reset right after the header can overtake it and leave the subscriber without a stream to end.
- **Cancel**: a cancelled `FETCH`, or a session that leaves, also cancels the upstream `FETCH`. What already arrived stays in the cache.
- **Largest Object**: a start past it is refused with `INVALID_RANGE` only while the track is received live. A Joining `FETCH` counts the Largest Object its subscription was told as existing, even after the track lost its publishers.

### `TRACK_STATUS`
The relay answers from its own state and never asks upstream. A track it does not have gets `NOT_SUPPORTED`. Draft-14 §9.20 allows a relay to forward the request; this one does not.

### `GOAWAY`
A `GOAWAY` from a relay peer makes the relay look for another publisher of every track that peer feeds, before the peer closes. The draining peer is not a candidate, because it is no longer `active` in Redis. A client's `GOAWAY` is only logged.

## Authentication and authorization
The VTS (the token verification service) verifies every token, and the relay then applies its own limits on token age. Anonymous clients need the VTS too, because the relay must be able to reject bad tokens.

- A client without a token may use only `anon/**`. A relay without a token is rejected.
- A relay token is valid only on the inner port, and a client token only on the client port.
- A client may only use namespaces that start with its `app_id` and that its token's paths cover, field by field.
- A VTS failure rejects a new session with `INTERNAL_ERROR`, not `UNAUTHORIZED`.

**`RELAY_AUTH_DISABLED=true`** gives every client an unrestricted token without reading its own. It is for a dedicated test relay only. Such a relay does not start with `REDIS_URL`, and its inner port admits no relay, so it cannot join a cascade. The unrestricted token is not a relay token, so split horizon still applies.

## Data plane

### Ingress
All publishers of a track feed one `TrackCache` (draft-14 §8.2), which drops duplicates (§8.1). A live datagram takes the place of a fetched copy cached before it.

- **Memory of arriving objects**: at most 64 MiB for a client session and 512 MiB for a relay session, which carries the tracks of many publishers. A fixed overhead per object and per piece counts too. The stream that would exceed it is stopped; the session stays.
- **A stalled payload** ends its stream after 10 s.
- **A subgroup is complete** only on a FIN or an End of Group. A stream that ends otherwise leaves its tail unknown, and the downstream stream is reset (draft-14 §10.4.3). With several publishers, a FIN counts for all of them if its stream began at Object ID 0, or at the earliest object seen while every other open stream had delivered one. A subgroup that reopens after an abort starts a new run past the cached objects. A `FETCH` waiting in the cache is reset by such a reopening only if a stream of the aborted run that ended without a FIN had not reached the End Location, as only then may an object of its range be lost.
- **`PUBLISH_DONE` (draft-18 §10.11)** often arrives before the streams it counts. The producer therefore stays until that many streams were read, or the receiver ended, or 10 s passed. Only then do the downstream subscriptions end or the lookup for a lost publisher start. It can even overtake the handling of `SUBSCRIBE_OK`; the producer then joins the track with its end already known.
- **A malformed track (draft-18 §2.4.2, draft-14 §2.5)** ends every upstream and downstream subscription. New requests get `MALFORMED_TRACK`, or `INTERNAL_ERROR` where draft-14 has no such code, for the full cache TTL. This holds even if nothing was cached.

### Cache
An object's identity is its Location. The lock on a track's objects is never held across an `.await`.

**Largest known** is one Location per track. Every inserted object and every Largest Object a publisher told moves it forward, and eviction does not move it back. It is forgotten when the last publisher leaves, in one step with the producers being gone, because the next publisher may start over at lower Locations.

#### Coverage
The cache records which positions it knows, held or proven absent:
- A live object marks only its own position. When the last open stream of a group closes and none was cut off, the positions after the last live object are known too.
- A fetched range is known except where the publisher marked it unknown. End of Track marks everything after it.
- Eviction removes exactly the evicted positions. An expired object is unknown again (draft-14 §9.2.1.3).

A `FETCH` may wait in the cache instead of going upstream only if:
- the track is being received,
- object 0 of every group after the start group is known, as is the Start Location if it is object 0, and
- the first missing position of each group, from the Start Location in the start group, can still arrive. Later ones of the group are not looked at.

A position can still arrive if its payload is arriving. It also can if it follows the last object held of an older group with an open subgroup, was not passed by the group's live objects (even ones evicted since), and is past every Largest Object a present publisher stated. A gap in the middle of a group, or one before a publisher's resume, never fills live, so it goes upstream. Once no publisher gives the range there is nobody left to ask. While a publisher is sending the track, any gap in a group with an open subgroup is then waited for, up to the last object held or under way.

#### Eviction
- **A live track keeps its newest object** past the TTL, because `SUBSCRIBE_OK` names it and a late subscriber fetches it. It also keeps the newest object with a payload.
- **`MAX_CACHE_DURATION`** replaces the TTL, longer or shorter, up to 1 h. Even the newest object goes when it expires (draft-14 §9.2.1.3).
- **The memory cap** (`RELAY_MEMORY_CACHE_BYTES`) spans all tracks. An object counts its payload, its extension headers and 256 bytes of overhead. Arriving objects count too but cannot be evicted, so complete ones make room for them.
- **Two classes** share the cap: objects whose content only the disk holds, and all others. Each is sure of half, so neither can push the other below that. The oldest object of a class goes first.
- **The cap can be exceeded** by the newest objects kept above and by what arrives within one eviction interval.
- **Losses are never hidden**: a reader that missed an evicted object is told so, even if a `FETCH` cached it again. The cache keeps the evicted ranges as long as an egress reader holds the group.

**Track properties** are forwarded whole from the newest live publisher, or from the last one after all left. Draft-18 §2.5 forbids merging the sets of several publishers.

**Disk cache**: payloads of tracks that clients publish are also written to disk, in segments of 60 s, for up to 1 h. The TTL then drops only the payload from memory and keeps the index. A write that failed or found the queue full leaves the object in memory only. Everything of a track goes 10 s after its last publisher left, and a restart deletes all segments.

### Egress
A consumer has a runner, which owns a scheduler and a group sender. The scheduler decides which subgroups to send, and the group sender runs up to 256 send tasks. A run number never returns for a subgroup, even after its group is forgotten, because the scheduler would take it for one already sent.

**End of a subscription**
- `PUBLISH_DONE` always follows `SUBSCRIBE_OK`. Its Stream Count is the number of streams opened, or 2^62-1 if an open was cut off midway.
- When the upstream ends, the runner still delivers what is cached, for at most 10 s. A subscriber that leaves, or an update that failed, stops it at once.
- To a relay, the runner gives up on a group that only relays still send, 1 s after its last write. Two relays that feed each other would otherwise each wait for the other's stream to end. The delay lets the last object arrive before the reset.

**What is sent**
- The Start Location is a lower bound. It need not exist, and the first cached group may lie above it.
- The scheduler scans the cache again after it missed events, after every restart, and when an update moves the End Group out past cached groups, so a missed event loses nothing.
- A subgroup is scheduled once. When an update leaves out an object that an open stream would send next, or pauses delivery, the stream is reset. The next object goes on a new stream, because a stream must not skip an object (draft-18 §11.4.3). A stream is also reset when the object its FIRST_OBJECT bit was set for is gone before it is sent (§11.4.2).
- A send task whose group the End Group leaves out resets its stream and waits until the schedule ends, without counting against the 256: the scheduler gets no further while its tasks are not taken. An update may take the group back before the scheduler saw that End Group, and the scheduler does not schedule the run again.
- While an update is taken and not yet applied, the scheduler ends the subscription neither for its End Group nor for the upstream's end. The update can still move the End Group and has objects to send. Nor does the End Group end it while an opened subgroup is unread, which can still be one to send.
- Datagrams go out in arrival order, so reordered and late ones are each sent once.
- A FIN never covers an object the stream passed: if one arrived in a skipped ID gap, the stream is reset.
- A downstream stream takes an object only if it is known to be the next one: an upstream stream sent it right after what the downstream one has, or no Object ID between them is still unknown. Otherwise the object goes on a new stream (draft-14 §10.4.3, draft-18 §11.4.3), as another upstream stream may still bring the ones between.
- A FIN never covers a lost object. After an eviction, a failed load, or an upstream stream that ended inside a payload, the stream is reset and the rest goes on a new stream (draft-14 §10.4.3).

**Memory of a slow subscriber**: a send task writes an object only while it holds that object's size in one budget per session (64 MiB for a client, 512 MiB for a relay). While it waits for room it keeps no reference to the object. Evicted objects therefore cannot pile up behind a subscriber that stops reading. An arriving object holds room only during each write, so a slow publisher cannot use up the budget of its subscribers. Encoding takes a second copy, so a session uses at most about twice the budget.

**Priority and stream credit**
- The next group of every subscription ties with those of the others at equal priority, so each subscription sends some data (draft-14 §7.2).
- Stream credit goes to the waiting open with the highest priority in the session.
- An open that has to wait for the subscriber's credit, not only for the opens ahead of it, resets the lowest-priority open stream below it, if that stream's subscription has a `DELIVERY TIMEOUT` (allowed by draft-14 §9.2.1.2). Both sides count by their current priority. Each open resets one stream at most.
- A group without credit after 10 s is dropped. A subscription without a `DELIVERY TIMEOUT` must deliver every object, so it ends with `TOO_FAR_BEHIND` instead.
- `DELIVERY TIMEOUT` covers an object until it is acknowledged, not only until it is written.

**`FETCH` delivery** sends an object only once every position before it is decided. It resets instead of finishing when a group closes over an undecided position or eviction removes a decided one, because a FIN claims that every gap does not exist (draft-18 §10.12.3).

## Relaying across versions
Peers of both drafts share tracks. `RELAY_MOQT_VERSIONS` applies to the inner port too, so relays that speak draft-18 keep its properties and mixed forwarding preferences between them.

**One forwarding preference per track**: a draft-14 session gets each track either as streams or as datagrams (§10), while a draft-18 publisher may mix both (§11). The first object scheduled for the session fixes the form for live delivery and `FETCH` alike.
- As streams, a datagram becomes a subgroup of one object with the reserved Subgroup ID `2^61 + object_id`. Datagrams with an Object ID of `2^61` or more are dropped.
- On a track with datagrams, a publisher's own subgroup in the reserved range is not sent. The exception is a datagram that an upstream relay already converted. A subgroup cached before the first datagram keeps its ID, and the datagram that would collide with it is dropped.
- A `FETCH` that reaches an object left out this way is reset with `INTERNAL_ERROR`, because a gap would say that it does not exist.
- Two cases can still differ. A `FETCH` served before the session's first live object does not apply the rule. A group evicted before the track's first datagram can reuse an ID.
- As datagrams, an oversized object is dropped and counted in `datagrams_dropped`.

**Values the subscriber's draft cannot carry** (draft-18 values of 2^62 or more on draft-14, a `DoesNotExist` status on draft-18, extension headers over 128 KiB once encoded):

| Field | What the relay does |
| --- | --- |
| Extension header | Skips the object; later ones go on a new stream |
| `DoesNotExist` status | Skips the object on the same stream |
| Subgroup ID | Skips the subgroup |
| Group ID or Object ID | Ends the subscription with `INTERNAL_ERROR` |
| A value of 2^62 or more in a `FETCH` object | Resets the response with `INTERNAL_ERROR` |

A track with a Mandatory Track Property that the subscriber's session does not understand is refused.

## Cascading relays
Without `REDIS_URL` the relay is standalone. With it, these Redis keys are the contract between the relays:

| Key | Holds |
| --- | --- |
| `relay:<RELAY_ID>` | `host` and `port` of the inner port, `public_host` (empty once the relay stops), `status` (`active` or `draining`), `client_sessions`, `updated_at`. Expires after 15 s; the heartbeat renews it every 5 s |
| `route:publisher:namespace:<ns>` | The relays whose clients publish the namespace |
| `route:publisher:track:<ns>:<name>` | The relays whose clients publish the track with `PUBLISH` alone, without the namespace |
| `route:subscriber:namespace:<prefix>` | The relays whose clients subscribed to the prefix |
| `route:subscriber:watched:<ns>` | The relays whose clients watch, or wait for, a track in the namespace. Each prefix of the namespace has a key too |

Each route key is a hash from relay ID to status. The status is always `active`; whether a relay drains is read from its `relay:<RELAY_ID>`. A route key expires after 15 s unless the heartbeat of a relay in it renews it, and a reader removes the entry of a relay whose own key is gone. Names use the text form of draft-18 §1.5.

- **Client demand only**: routes and inter-relay subscriptions exist only for clients of the relay. This keeps the cascade to one hop between relays.
- **Reconcile, do not patch**: a route is derived from the relay's current state while the route's lock is held, so that crossing withdrawals and new requests converge. The heartbeat registers lost routes again.
- **Route before answer**: `PUBLISH_NAMESPACE` and `SUBSCRIBE_NAMESPACE` get their OK only once Redis has the route. A failure rolls back and refuses the request.
- **Order for other relays**: subscribed relays hear of a withdrawal only when the route itself is withdrawn. The route's lock is held until they were told, so they see changes in order. A slow dial delays only that namespace.
- **Watched namespaces** are refreshed every 5 s and dropped after two passes in a row without a watcher.
- **Connections** are dialed on first use, once per relay at a time, with a 3 s limit. A relay sends everything to a peer over the one session it dialed, so two relays that dial each other have two sessions, and per-session limits apply to each. The peer's certificate must name its `RELAY_ADVERTISE_HOST`, and `AUTH_RELAY_TOKEN` authenticates the dialing relay.

## Observability
With OTLP on, the relay exports one `relay.stats.snapshot` and its process gauges per second. [`observability/architecture.md`](../observability/architecture.md) describes the receiving side.

- The collector takes the control-plane locks on purpose: a deadlock then drops the relay from the live view. It holds none across an `.await`.
- Every session's network path is polled once per second, because quinn reports no event when a connection migrates (RFC 9000 §9).

## Known limits
- The time an update waits for a paused publisher counts toward the `DELIVERY TIMEOUT` of the objects held meanwhile, up to 1 s.
- The relay may not learn what an on-demand publisher published while paused. This happens with a draft-14 publisher, with a `REQUEST_OK` without `LARGEST_OBJECT`, and with an answer that takes over 1 s. A `SUBSCRIBE_OK`, its Joining `FETCH` and any other `FETCH` then stop at the Largest Object known before the pause, until a newer live object or the late answer arrives. While the track is still paused, a `FETCH` past that point goes to the publisher.
- A draft-14 `SUBSCRIBE_UPDATE` that turns a paused track on has no answer to hold. The subscriber's Joining `FETCH` stops at the Largest Location of its `SUBSCRIBE_OK`. What the publisher published while paused is lost to it without an error.
- When the last subscriber leaves while another is being accepted, the publisher may be paused and resumed in between. The objects of that interval are lost.
- A publisher that sends a track again after ending it with End of Track has its new objects past the known end. A `FETCH` of them is answered short.
- A `FETCH` with `FILL_TIMEOUT = 0` that is refused for a gap that cannot be marked delivers nothing, not even the objects before the gap.
- When no publisher gives a range, a gap waited for in the cache may never fill, because the object does not exist or was published during a pause. The `FETCH` then ends with an unknown range or a reset when the fill budget runs out, not with an error at once. A draft-14 `FETCH` has no fill budget, so it does not end while the group stays open. An object past the last one held, although still to come, is not waited for.
- A `FETCH` whose fill budget runs out after `FETCH_OK` still resets the stream for a gap it cannot mark. If nothing of the response was acknowledged, the subscriber can miss that stream (there is no `RESET_STREAM_AT`).
- With two subgroups of a group open, a position between their last objects goes upstream although it may still arrive live.

## Quint models
The models are in [`models/`](models/). The [guide](../moqt/models/README.md) explains how to run them. Model-based tests replay the traces of all but `relay_handover.qnt` and the last two on the relay's code.

| Model | Checks |
| --- | --- |
| `track.qnt` | A track's entry in the directory, from the first request to the last cleanup |
| `relay_handover.qnt` | A publisher that moves between relays, and what each viewer is told |
| `track_route.qnt` | The Redis route of a track published with `PUBLISH` alone |
| `namespace.qnt` | The Redis routes of namespaces |
| `namespace_announcements.qnt` | What each namespace subscriber is told |
| `upstream_drain.qnt` | A `PUBLISH_DONE` that arrives before its streams |
| `cache_eviction.qnt` | One subgroup under eviction, refill and reopening |
| `egress_scheduler.qnt` | Which subgroups a subscription schedules, and when it ends |
| `egress_send_task.qnt` | One subgroup's send task under subscription updates, pauses and eviction |
| `egress_subgroup_runs.qnt` | A subgroup fed by several upstream streams, and when a viewer's stream ends with a FIN |
| `egress_stream_credit.qnt` | Streams that compete for stream credit, and which one is reset to free some |

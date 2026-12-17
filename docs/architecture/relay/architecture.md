# `relay` Architecture

## Status
Living document. Update alongside any change to design intent, module boundaries, runtime flow, or invariants.

## Scope
MoQT relay server (`draft-ietf-moq-transport-14` relay sections, plus `draft-18` interoperability via `moqt`). Fans publisher tracks out to subscribers, caches objects in memory (and optionally on disk), serves `FETCH` from cache or upstream, and cascades across relays via a Redis route registry.

**Jump to:** [Layout & Startup](#module-layout--startup) · [Shutdown](#shutdown-drain--goaway) · [Control Plane](#control-plane--event-pipeline) · [Message Sequences](#message-sequences) · [Auth](#authentication--authorization-modulesauth) · [Data Plane](#data-plane-ingress-cache-egress) · [Cross-Version](#relaying-across-versions) · [Cascading](#cascading-relays-modulescascading) · [Observability](#observability-modulesobservability) · [Invariants](#key-invariants-design-direction--testing)

## Module Layout & Startup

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
| `relay_server/` | Startup, transport accept loops (`SessionHandler`), `SessionIntake`, graceful drain |
| `modules/session/` | Relay-side `Session`/`Publisher`/`Subscriber`/handler traits (implemented by `moqt` and test mocks), `SessionRepository`, `SessionEvent` |
| `modules/domain/` | Shared vocabulary: `TrackKey`, `SessionId`, `SessionPeer`, `DeliveryControl`, `DeliveryStats`, `NewGroupRequestGate`, `PublishDoneReason`, `DownstreamRunnerSignals` |
| `modules/directory/` | `InMemoryLocalPubSubDirectory` (tracks, consumer index, rendezvous holds) and `Track` (`Producer`s + `Consumer`s) |
| `modules/namespace_registry/` | `NamespaceRegistry` (one lock over `NamespaceState`), `Announcement`, `PublishNamespaceResponseTask` |
| `modules/auth/` | Token verification, claim checks, request gate, in-session refresh, expiry task |
| `modules/control_plane/` | `RelayContext`, `SessionWorkers`, per-session `SessionWorker`, `sequences/*`, `ControlMessageForwarder`, `UpstreamPublisherResolver`, `PendingProducerTask` |
| `modules/data_plane/` | `ingress/` (`IngestTask`), `cache/` (`TrackCacheStore`, `TrackCache`, disk cache), `egress/` (`EgressTask`, `FetchDeliveryTask`) |
| `modules/cascading/` | `RelayRouteRegistry` (Redis / no-op), `NamespaceRoutes`, `WatchedNamespaceRoutes`, `InterRelayConnectionManager` |
| `modules/observability/` | `StatsCollector`, `StatsExportTask` (1 Hz OTLP snapshot + process gauges) |
| `modules/test_support/` | `cfg(test)` mocks, `RelayHarness`, scripted peer harness |

### Startup Path (`main.rs` & `RelayServer`)
1. `init_logging` (`crates/telemetry-otlp`).
2. Generate self-signed certs under `RELAY_CERT_DIR` (default `services/relay/keys/`) if missing.
3. Parse `RelayConfig::from_env()` (data plane reads no env vars directly—everything flows via `DataPlaneConfig`):

| Env var | Default / Required | Purpose |
| --- | --- | --- |
| `RELAY_ID`, `RELAY_ADVERTISE_HOST`, `RELAY_PUBLIC_HOST` | `public_host`: `localhost:RELAY_PORT` | Identity, inter-relay address, client-facing address |
| `RELAY_PORT` / `RELAY_INNER_PORT` | `4433` / `port + 1` | Client (`moqt::NATIVE`: QUIC + WebTransport + WSS) and inner (`moqt::QUIC`) ports |
| `RELAY_INNER_CA_FILE`, `RELAY_INNER_CERT_DIR`, `REDIS_URL` | optional | Trusted CA for dialing relays; inner port certificate when relays reach each other under names the client certificate lacks (read in `main.rs`); Redis route registry |
| `AUTH_VTS_URL`, `AUTH_RELAY_TOKEN` | **required** unless `RELAY_AUTH_DISABLED` | VTS endpoint and relay JWT (anonymous clients still need VTS to reject bad tokens) |
| `RELAY_AUTH_DISABLED` | `false` | `true`: no authentication, for a dedicated test relay; refused together with `REDIS_URL` |
| `AUTH_MAX_TOKEN_TTL_SECONDS`, `AUTH_CLOCK_LEEWAY_SECONDS` | `86400` / `60` | `ClaimPolicy` applied to client tokens |
| `RELAY_MOQT_VERSIONS` | `draft-18,draft-14` | Draft preference order on both transports |
| `RELAY_CACHE_TTL_SECS`, `RELAY_CACHE_EVICT_INTERVAL_SECS`, `RELAY_MEMORY_CACHE_BYTES`, `RELAY_DISK_CACHE_DIR`, `RELAY_DISK_CACHE_BYTES`, `MOQT_FETCH_FILL_TIMEOUT_SECS` | `60` / `5` / `2147483648` / off / — / `20` | Cache retention, eviction cadence, memory byte cap, disk spill, FETCH fill cap |
| `RELAY_RENDEZVOUS_TIMEOUT_SECS` | `10` | Longest wait for a publisher when a draft-18 `SUBSCRIBE` asks to rendezvous (§10.2.6) |

4. `RelayServer::new_with_config` starts `SessionRepository` (shared `Arc<Mutex<_>>` emitting `SessionAdded` per session), one `RelayContext` (holding `TrackCacheStore`, directory, `NamespaceRegistry`, `InterRelayConnectionManager`, `UpstreamPublisherResolver` and the other shared handles; each `SessionWorker` holds a clone and passes it to the sequences, which clone it into the tasks they spawn), `SessionWorkers`, the cache eviction job, both transports, and `StatsExportTask` (when OTLP is on).

## Shutdown (Drain & GOAWAY)
Implements draft-14 §3.5 (`relay_server/drain.rs`). On first `SIGINT`/`SIGTERM` (second signal exits immediately):
1. Stop the client accept loop (`SessionHandler::stop_accepting`, keeping inner transport open) and mark the relay `draining` in Redis so peers stop routing new subscriptions or migrations here. Each drain Redis call gives up after 1 s (an unreachable Redis otherwise holds a call for ~9 s of reconnect backoff); a failed mark is still published by the next heartbeat, since the `draining` flag is set before the write.
2. Pick migration target: `public_host` of the `active` peer relay with fewest `client_sessions` (lowest ID tie-break), or empty URI if none.
3. Send `GOAWAY` to all `SessionPeer::Client` sessions with target URI in the client's `Session::url_scheme` (`moqt://`, `https://`, `wss://`), and empty-URI `GOAWAY` to relay-peer sessions (not waited on; peers switch to alternate publishers).
4. Release `PUBLISH`-initiated upstream subscriptions like `SUBSCRIBE`-initiated ones (draft-22 §6.6.1): unwatched publishes unsubscribe immediately (`ReleaseUnwatchedPublishes`), rest unsubscribe as the last downstream subscriber leaves.
5. Wait on `SessionRepository::client_session_count == 0` up to `RELAY_DRAIN_TIMEOUT_SECS`, then close remaining clients with `GOAWAY_TIMEOUT` (§3.5) and wait ≤ 3 s (`wait_idle`) to flush `CONNECTION_CLOSE`.

## Control Plane & Event Pipeline

### Session Intake (`relay_server/session_handler.rs`)
Each accepted connection runs in a per-connection `SessionIntake` task:
1. Await `Accepting` → `Handshake` (`CLIENT_SETUP` received).
2. `SessionAuthenticator::authenticate` extracts the JWT, calls `TokenVerifier`, and enforces `is_relay` matches the port (`false` on client, `true` on inner). Tokenless client connections become `VerifiedToken::anonymous()` (`anon/**`); tokenless inner connections are rejected. Rejects call `Handshake::reject` with `UNAUTHORIZED` or `INTERNAL_ERROR` (VTS down).
3. `Handshake::accept(&session_span)` sends `SERVER_SETUP` under `relay.session.setup` (continuing client's `moqt.session.connect` trace if present; `relay.vts.verify` is its child; links to root `relay.session` span so setup closes immediately).
4. Adds `SessionEntry` to `SessionRepository` (recording `peer_relay_id` on relay spans; upstream forwarded requests record `upstream_relay_id`/`upstream_request_id`).
5. For client tokens with `exp`, starts `SessionExpiryTask` closing with `EXPIRED_AUTH_TOKEN (0x18)` at expiry. Outbound inter-relay sessions use `VerifiedToken::full_access()` and never expire.

### Token refresh
Draft-14 has no token-renewal message, so the relay repurposes `TRACK_STATUS` carrying an `AUTHORIZATION TOKEN` parameter (convention: namespace `[app_id]`, track `update_auth_token`; relay reads neither). `auth::token_refresh::refresh_token`:
- Verifies token via `TokenVerifier`; requires a client session, non-relay token, and matching `app_id`.
- On success: `SessionRepository::replace_verified_token` swaps the token and restarts `SessionExpiryTask`, replying `TRACK_STATUS_OK` (Track Alias `0`, `content_exists: false`). Applies to future requests only (existing subscriptions stay up).
- On failure (keeps current token): `NOT_SUPPORTED (0x3)` (inter-relay), `MALFORMED_AUTH_TOKEN (0x10)` (bad alias/type/UTF-8), `UNAUTHORIZED (0x1)` (rejected/relay/app mismatch), `INTERNAL_ERROR (0x0)` (VTS down). `AUTHORIZATION TOKEN` on other messages is ignored.

### Event pipeline

```mermaid
flowchart LR
    Repo["SessionRepository::add"] -->|SessionAdded| SW["SessionWorkers (spawn & reap)"]
    SW --> Worker["Per-Session Worker (select! mailbox-first, FIFO per source)"]
    Moqt["moqt::Session::receive_moqt_session_event"] --> Worker
    MB["SessionEntry unbounded mailbox (internal SessionEvent)"] --> Worker
    Worker --> Gate["auth::request_gate::authorize_request"]
    Gate --> Seq["sequences::{Subscribe, Publish, Fetch, ...}"]
```

- **Isolation & ordering**: Each worker reads only its own session (no cross-session head-of-line blocking) and awaits each sequence serially—except a `SUBSCRIBE`'s wait for a publisher or a track's creation (see [`SUBSCRIBE` Sequence](#subscribe-sequence)), upstream `FETCH` (`UpstreamFetchTask`), forwarded `PUBLISH_NAMESPACE` replies (`PublishNamespaceResponseTask`), and forwarded `PUBLISH` (`DownstreamPublishTask`), which run asynchronously so slow peers cannot stall the session.
- **Authorization gate (`authorize_request`)**: Reads current `VerifiedToken` per event. `PUBLISH`/`PUBLISH_NAMESPACE`/`PUBLISH_NAMESPACE_DONE` require `publish`; `SUBSCRIBE`/`SUBSCRIBE_NAMESPACE`/standalone `FETCH`/status-query `TRACK_STATUS` require `subscribe`; token-refresh `TRACK_STATUS`, joining `FETCH`, and follow-ups pass through. Denied requests get `*_ERROR(UNAUTHORIZED)` (or logged+dropped for `PUBLISH_NAMESPACE_DONE`).
- **Span topology**: Per-request spans (`relay.subscribe`, `relay.publish`, …) continue incoming `TRACE_CONTEXT` (propagated upstream so browser → relay-2 → relay-1 is one trace) and link to `relay.session`. Long-lived spans (`relay.dataplane.egress.track`, `relay.upstream.ingress`, `relay.inter_relay.session`) root their own trace and link back without retaining the request `Span` handle.
- **Internal mailbox events**: `UpstreamForwardChanged`, `MalformedTrackDetected` (`MalformedTrackCleanup` removes all `Producer`s and sends `UNSUBSCRIBE` per §2.5), `ProtocolViolationDetected` (closes session with `PROTOCOL_VIOLATION`), `GoAwaySent`, `DownstreamSubscriptionEnded`. Dropping a departed session's mailbox drops late internal events safely.
- **Terminal cleanup (`cleanup_session`)**: Runs after the worker cancelled the session's pending `SUBSCRIBE`s, or from `abandon_session` when `SessionWorkers::run` sees a worker panic (it matches the panicked task ID to its session, closes the session with `INTERNAL_ERROR`, and spawns `abandon_session` outside the tracked worker set). Removes session from `SessionRepository` *first* (closing the race with concurrent `PendingProducerTask` via `end_if_publisher_gone`), removes its namespace registry entries, then its directory entries (stopping egress runners and sending `PUBLISH_DONE(TRACK_ENDED)` on orphaned tracks), stops ingress, sends released upstream `UNSUBSCRIBE`s, and reconciles client namespace routes / notifies local namespace subscribers if a relay was last publisher.

### Directory & `Track` Model (`modules/directory`)
- **`InMemoryLocalPubSubDirectory`**: Holds `Track`s keyed by `TrackKey` (`moqt::TrackNamespace` and `moqt::TrackName`, compared byte for byte; prefixes match field-wise with `TrackNamespace::starts_with`), the consumer index, and rendezvous holds.
- **`Track` & `TrackEntry`**: Holds `Producer`s (each owning `moqt::Subscription` + `IngestTask`), `Consumer`s (each owning stop `oneshot<PublishDoneReason>`, `DeliveryControl` watch, `DeliveryStats`), `CreationState` (`Creating` / `Created` / `Failed`), subscriber `TrackReservation`s, and pending forwarded `PUBLISH`es. Dropping a `Producer`/`Consumer` stops its task. Every `Track` instance carries a generation (`TrackEntry`) so late callbacks from a removed track never attach to a recreated one. The Quint model `docs/architecture/relay/models/track.qnt` checks the lifecycle of a track's entry across SUBSCRIBE, PUBLISH, PUBLISH_NAMESPACE, UNSUBSCRIBE, PUBLISH_DONE and session cleanup of client and relay peers, and `directory/track/model_based_tests.rs` replays its traces on the relay.

### Namespace Registry (`modules/namespace_registry`)
- **`NamespaceRegistry`**: The one owner of the relay's namespace state (`NamespaceState`): per-(session, request_id) namespace publications (client vs. relay for split horizon), `NamespaceSubscription`s keyed by `(session, NamespaceInterest)`, the namespaces announced to each session, this relay's `SUBSCRIBE_NAMESPACE`s at publisher relays (with the superseded requests and pending replacements), and the namespace routes this relay holds in the route registry (publisher, subscriber and watched-namespace routes). Callers change it only through `NamespaceState` transitions under one `std::sync::Mutex`, never held across `.await`; a transition returns what to send (`Announcement`s, a `Withdrawal`, released namespaces, a `RouteChange`), and the caller sends it after releasing the lock.
- **Ordering**: Async locks per key (`KeyedLocks`) order sends and route registry calls and guard no state. A session's announcement turn (`deliver`) decides each `PUBLISH_NAMESPACE` / `PUBLISH_NAMESPACE_DONE` with `NamespaceState::decide`, records it, and sends it; it decides under the `SessionRepository` lock, so nothing is recorded for a departed session. A relay session's subscription turn (`lock_relay_session`) is held from `NamespaceState::subscribe_at_relay` until the `SUBSCRIBE_NAMESPACE` or `UNSUBSCRIBE_NAMESPACE` is answered or sent. A namespace route's turn (`lock_route`) is held from `NamespaceState::route_change` until the route registry took the change.

## Message Sequences

### `SUBSCRIBE` Sequence
The session worker owns each `SUBSCRIBE` from receipt to answer. `Subscribe::begin` runs on the worker until the request is answered or has to wait for a publisher (step 0) or for a track's creation (step 1), and then hands the wait back (`SubscribeStep::Waiting`). The worker keeps the `PendingSubscribe`, which holds the request's rendezvous registration or `TrackReservation`, in `PendingSubscribes` and runs only the wait off the worker, so the session's later events go on meanwhile. When the wait ends, the worker continues the request with `Subscribe::resume` in the request's `relay.subscribe` span. Answers to one session's `SUBSCRIBE`s thus go out as their waits end, not in arrival order.
- `UNSUBSCRIBE` of a pending `SUBSCRIBE` aborts its wait and sends no answer (`SubscribeHandler::cancelled`); a wait that ended in the meantime finds nothing to resume. Cancelling, a failed creation and every acceptance release the request's reservation through `sequences::release_reservation`, which also unsubscribes the producers the track no longer wants; while a client subscriber remains every producer is wanted, and an entry that is gone releases nothing. `TrackReservation::drop` only gives the reservation back, as the fallback for a reservation lost to a panic or an aborted task. The session leaving cancels its pending `SUBSCRIBE`s the same way before `cleanup_session`.
- If a publisher lookup panics during rendezvous, the worker releases the hold and answers with `INTERNAL_ERROR`. During shared track creation, the creator releases its pending producer on unwind so the remaining subscribers receive a failure if no other producer can serve them.
- A Joining `FETCH` (draft-18 §10.12.2) or an update (`REQUEST_UPDATE` / `SUBSCRIBE_UPDATE`) of a pending `SUBSCRIBE` waits with it. Once the `SUBSCRIBE` is answered or cancelled, the worker handles them in arrival order: against the downstream subscription, or as requests about an unknown one (a FETCH is refused with `INVALID_JOINING_REQUEST_ID`).

0. **Rendezvous hold (draft-18 §10.2.6)**: A `SUBSCRIBE` with `RENDEZVOUS_TIMEOUT > 0` that finds no publisher is held for `min(requested, RELAY_RENDEZVOUS_TIMEOUT_SECS)`.
   - The worker registers the hold in the directory (`RendezvousWaiter`) and waits for a publisher off the worker.
   - Only a `PUBLISH_NAMESPACE` of the track's namespace or a prefix of it, or a `PUBLISH` of the track (client or relay), wakes the wait, which re-resolves the publishers.
   - A client's hold marks its namespace watched before the first lookup and keeps it in `watched_namespaces`, so a publisher on another relay is announced here (see [Cascading](#cascading-relays-modulescascading)); one that appeared before is found by the lookup.
   - Publisher found → step 1; deadline → `REQUEST_ERROR(TIMEOUT)`.
   - `RENDEZVOUS_TIMEOUT` of 0 or absent (always on draft-14) skips the hold and answers `DOES_NOT_EXIST` at once. The relay's upstream `SUBSCRIBE` carries no `RENDEZVOUS_TIMEOUT`.
1. **Find or create (`track_or_begin_creation`)**: Returns `Ready`, `Creating` (wait for the creation off the worker), or `Started`. On `Started`, a detached `TrackCreationTask` resolves publishers via `UpstreamPublisherResolver` (local clients newest-first; for client `SUBSCRIBE`s, also remote `active` relays from Redis) publishing the track's namespace or any leading-field prefix of it (Namespace Prefix Matching, draft-18 §9.5, draft-14 §8.4), and spawns one `PendingProducerTask` per publisher (3 s inter-relay dial timeout; skips already-feeding/subscribing publishers); the request then waits for the creation like any other. Each publisher records whether it matched the exact namespace or track or only a prefix; both get the upstream `SUBSCRIBE`, but only an unanswered exact match keeps a track its last producer left alive for failover. The task is never aborted, so a cancelled creator leaves the creation to the subscribers still waiting for it. A `PUBLISH_NAMESPACE` joins the active tracks under it the same way. First `SUBSCRIBE_OK` starts ingest and completes creation; fails only if every publisher fails.
   - An upstream `SUBSCRIBE` that ends for the publisher's `PUBLISH` of the track (draft-18 §5.1) is no failure: `moqt` withdraws it when the `PUBLISH` crosses it (`Withdrawn`) or refuses it unsent when the `PUBLISH` already holds the track on the connection (`DuplicateSubscription`), or the publisher refuses it with `DUPLICATE_SUBSCRIPTION` while its `PUBLISH` is Pending, a refusal that can reach the relay before that `PUBLISH`. Its pending producer waits until the publisher's worker has handled that `PUBLISH`, accepted or refused (`publish_handled`), or the publisher's session leaves, so subscribers waiting for the track are served by the `PUBLISH`. A publisher that refuses without sending one is given up on after `PUBLISH_HANDOFF_TIMEOUT` (10 s), which fails the pending producer as an upstream `TIMEOUT`, and ends only its own task's wait; an upstream `DUPLICATE_SUBSCRIPTION` never reaches a downstream subscriber.
2. **Largest Object**: `max(upstream SUBSCRIBE_OK largest, TrackCache largest)` so rejoined publishers never advertise `contentExists=false` over cached data.
3. **Register & start egress**: Atomically registers consumer against active track, starts `EgressTask`, awaits runner readiness, then replies `SUBSCRIBE_OK` (retrying from step 1 up to 3× if concurrent cleanup removed the track before readiness). Every outcome releases the reservation with `sequences::release_reservation`; when a retry follows a creation that ended with no producer, it looks the track up again before releasing the old reservation so a track kept for an in-flight exact-match upstream `SUBSCRIBE` stays up.

*Late-joining publishers (§8.4)*: After answering `PUBLISH_NAMESPACE` (from client, or from relay for client-watched tracks), the relay spawns `PendingProducerTask`s to subscribe that publisher for all active watched tracks under the namespace.

### `PUBLISH` Sequence
1. Start ingest and add `Producer` with initiator `Publisher` (survives with 0 consumers). It replaces the publisher's earlier producer of the track, of either initiator, and unsubscribes it: `moqt` admits the `PUBLISH` only once the publisher's earlier subscription of the track has ended (draft-18 §5.1), so that producer at most still reads the streams its `PUBLISH_DONE` counted. A `SUBSCRIBE_OK` of this relay that arrives while the publisher's `PUBLISH` feeds the track is unsubscribed, as a track takes one producer per publisher.
2. Reconcile the Redis track-publisher route (client-origin only, `NamespaceRoutes::reconcile_track`). Running it after step 1 lets a concurrent withdrawal see the new producer and keep the route. If registration fails, remove the producer and reply `PUBLISH_ERROR`.
3. Fan out `DownstreamPublishTask` to local `SUBSCRIBE_TRACKS` subscribers (respecting draft-18 self-echo exclusion §6.1 and `PublishBlocked` refusal) and remote subscriber relays (preserving on-demand Forward State). Each accepted `PUBLISH_OK` registers a normal downstream `Consumer` starting at `PUBLISH_OK`'s Forward State.
4. Reply `PUBLISH_OK` with desired upstream Forward State.

### SUBSCRIBE_NAMESPACE sequence
Handles both draft-14 `SUBSCRIBE_NAMESPACE` and draft-18 `SUBSCRIBE_NAMESPACE` / `SUBSCRIBE_TRACKS`:
- Rejects overlapping prefixes within the same interest (`PREFIX_OVERLAP`, §9.28 / §10.18–10.19).
- Registers prefix (reconciling the prefix's Redis route for client subscribers; a failed registration rolls back the subscription and replies `SUBSCRIBE_NAMESPACE_ERROR`), replies `SUBSCRIBE_NAMESPACE_OK` *first* (§9.28), then forwards existing matching namespaces (`PUBLISH_NAMESPACE`, deduplicated by the registry's per-session announced set) or tracks (`DownstreamPublish`).
  - Each `PUBLISH_NAMESPACE` / `PUBLISH_NAMESPACE_DONE` is decided, recorded and sent on the subscriber session's announcement turn (`NamespaceRegistry::deliver`), so the session gets them in the order recorded.
  - A namespace goes only on a namespace subscription of the session still covering it (moqt `begin_publish_subscribed_namespace`); a relay listed in the route registry gets `PUBLISH_NAMESPACE`.
  - A refused subscription forgets the namespaces announced on it.
  - `docs/architecture/relay/models/namespace_announcements.qnt` checks what each namespace subscriber is told.
- **Remote relay namespaces**: For client namespace subscriptions, dials publishing relays and sends per-namespace `SUBSCRIBE_NAMESPACE` (`NamespaceState::subscribe_at_relay`), sorting remote namespaces short-to-long and skipping any already covered by an existing prefix on that relay session so withdrawals travel on the request stream without `PREFIX_OVERLAP` (draft-18 §10.17–10.18). A namespace covering narrower ones already subscribed on that session replaces them: `UNSUBSCRIBE_NAMESPACE` each, then `SUBSCRIBE_NAMESPACE` the wider one. Their publications leave the namespace registry first and the `PUBLISH_NAMESPACE_DONE`s ending those requests are ignored, so clients keep the namespaces (the wider subscription's re-announcements are deduplicated); so are the announcements moqt reports `UNSUBSCRIBE_NAMESPACE` ended before the relay heard of them, with their late `PUBLISH_NAMESPACE`. Any other withdrawal under a replaced subscription is deferred until the answer. After the answer, those namespaces are withdrawn from clients unless the route registry lists them or the namespace registry has a publisher; if the wider subscription is refused, all of them are. Subscribing, replacing and unsubscribing on one relay session are serialized (`NamespaceRegistry::lock_relay_session`), so a namespace already covered by a held subscription is skipped and the publisher relay never gets an overlapping `SUBSCRIBE_NAMESPACE`. Cleaned up when the last client leaves.
- **Split horizon**: Relay `SUBSCRIBE_NAMESPACE` sees local clients only; relay-announced namespaces reach clients only.
- **Draft-18 prefix update (`SubscribeNamespaceUpdate`, §10.9.2)**: Authorizes new prefix, checks overlap (excluding self), registers new prefix, replies `REQUEST_OK`, releases old prefix, and announces only newly matched entries (existing subscriptions untouched). Refused/timed-out updates end the subscription.

### `SUBSCRIBE_UPDATE`, `NEW_GROUP_REQUEST` & Upstream Forward State
- **`SUBSCRIBE_UPDATE` / `REQUEST_UPDATE`**: Updates `DeliveryControl` watch (Subscriber Priority, Forward State, Start Location, End Group stored as exclusive `end + 1`). Widening Start/End closes draft-14 sessions with `PROTOCOL_VIOLATION` (§9.10) and is allowed on draft-18 (§10.9.1, restarting schedule past Largest Object). Draft-18 replies `REQUEST_OK(Largest Object)` (updating joining location on Forward 0→1 per §5.1); `UpdateAnswer::Failed` ends the subscription with `PUBLISH_DONE(UPDATE_FAILED)`.
- **`NEW_GROUP_REQUEST` (§10.2.13)**: `NewGroupRequestGate` on `Track` forwards to all `DYNAMIC_GROUPS` publishers unless (1) none support it, (2) requested group ≤ Largest Group, or (3) an equal/larger request is already outstanding for the current Largest Group.
- **Upstream Forward State**: Non-on-demand tracks stay Forward `1`. On-demand `PUBLISH`es (`Forward = 0`, §10.10) stay `1` iff at least one served downstream subscriber is in Forward `1` (split horizon applies); transitions dispatch via `SessionEvent::UpstreamForwardChanged` and `send_forward_update` (non-blocking).

### `FETCH` Sequence & TRACK_STATUS sequence
- **`FETCH`**:
  - Joining FETCH validates in order: known request ID (`INVALID_JOINING_REQUEST_ID`) → draft rule (`FetchHandler::check_joining`: draft-14 LargestObject-only session close vs. draft-18 Forward=0 `INVALID_RANGE`) → non-empty track → valid range.
  - `start > Largest Object` returns `INVALID_RANGE` while live ingest runs.
  - If `resolve_fetch_range` covers the range in cache, replies `FETCH_OK` and spawns `FetchDeliveryTask`. Otherwise spawns `UpstreamFetchTask` (trying live producers newest-first, then resolved publishers), store-and-forwarding through `FetchIngest` bounded by `FillBudget` (`min(FILL_TIMEOUT, MOQT_FETCH_FILL_TIMEOUT_SECS)`). `FILL_TIMEOUT = 0` serves immediately from cache with unknown ranges marked (draft-18) or reset `INTERNAL_ERROR` (draft-14).
- **TRACK_STATUS sequence**: Answered solely from local `Track` state (newest producer's Expires + resolved Largest Location; `MALFORMED_TRACK` if latched; `NOT_SUPPORTED (0x3)` if unknown—never forwards upstream).

### GOAWAY sequence
Client `GOAWAY` is logged only. Relay-peer `GOAWAY` re-runs `UpstreamPublisherResolver` for every track that relay feeds (the draining relay is no longer `active` in Redis) and subscribes alternate publishers via `PendingProducerTask` so downstream subscribers survive the close.

## Authentication & Authorization (`modules/auth`)
- `VerifiedToken` (`app_id`, split `publish`/`subscribe` paths, `is_relay`, `expires_at`, `relay_id`, `unrestricted`).
- `authorize`: Rejects `/` inside tuple elements; checks `tuple[0] == app_id` (unless `is_relay` or `unrestricted`) and element-wise prefix match.
- `VtsTokenVerifier`: Calls `auth_token::VtsClient` (`POST {AUTH_VTS_URL}`, 3 s timeout, W3C trace context) under `relay.vts.verify`, then enforces `ClaimPolicy` via `SignedToken::check` (`401` → `Unauthorized`, other/transport → `Unavailable`).
- `anonymous_root`: Maps anonymous root `SUBSCRIBE_NAMESPACE` to `anon`.
- **Disabled authentication (`RELAY_AUTH_DISABLED=true`)**: `RelayConfig::auth` is `None` and startup logs one `WARN`; it refuses `REDIS_URL`, so the relay never joins other relays. `SessionAuthenticator` gives every client session `VerifiedToken::unrestricted()` without reading its token. That token is not a relay token (`is_relay` false), so split horizon and inter-relay paths are unchanged; `authorize` skips its `app_id` check, `anonymous_root` leaves its root prefix alone, and token refresh keeps it without verifying the presented token. With no expiry, no `SessionExpiryTask` starts. The verifier rejects every token, so the inner endpoint admits no relay.

## Data Plane (Ingress, Cache, Egress)

### Ingress (`modules/data_plane/ingress`)
- `IngestTask` (`read_track`, `stream_reader`, `datagram_reader`) ingests **every publisher** of a track into one `TrackCache` (draft-14 §8.2), deduplicating via §8.1.
- Each live subgroup holds an `OpenSubgroupGuard` (only FIN or EndOfGroup/EndOfTrack `finish`es it; drop marks it aborted so egress resets downstream). Among multiple publishers, a FIN covering from the earliest started object completes the subgroup for all. Reopening an aborted subgroup starts a new `SubgroupRun` past all cached objects. `SubgroupStart::ends_group` + clean FIN synthesizes an `EndOfGroup` object at `last_id + 1`.
- **Upstream `PUBLISH_DONE` (draft-18 §10.11)**: It arrives on the control stream, often before the streams it counts, so `UpstreamPublishDone` hands it (with its Stream Count) to the producer's `IngestTask` instead of removing the producer. If the count is nonzero and receiver creation is pending, the ingest keeps creating the receiver. Startup and reading share one grace deadline measured from when the ingest observes the end. The ingest keeps reading until it has accepted that many streams and read them all, or the data receiver ended (`moqt` ends it once the count arrived or its own 10 s grace passed) and every accepted stream was read, or `PUBLISH_DONE_GRACE_PERIOD` (10 s) passed; Stream Count 2^62-1 therefore waits for the receiver end or the grace period, and 0 ends at once. It then sends `UpstreamSubscriptionDrained` to the publisher's mailbox, whose worker removes the producer and ends the track's downstream subscriptions. A `PUBLISH_DONE` that finds no producer, or one whose ingest already finished, ends the subscription at once; a publisher session close stops its ingests at once. The Quint model `docs/architecture/relay/models/upstream_drain.qnt` checks this handoff, and `data_plane/ingress/ingest_task/model_based_tests.rs` replays its traces on the relay.
- **Malformed latch (§2.5)**: Set in `TrackCache` on conflicting insert, `moqt` `MalformedTrackError`, or upstream `MALFORMED_TRACK` refusal (`refused_as_malformed`). Triggers `MalformedTrackCleanup` upstream, `PUBLISH_DONE(MALFORMED_TRACK)` downstream, and immediate `MALFORMED_TRACK` (`INTERNAL_ERROR` on draft-14 `SUBSCRIBE`/`TRACK_STATUS`) for new requests for the full cache TTL even if empty.

### Cache (`modules/data_plane/cache`)
- **`TrackCache`**: `RwLock` (never held across `.await`) over `objects: BTreeMap<Location, Arc<CachedObject>>`, `open_subgroups` (epoch-guarded), `KnownRanges` (`LocationCursor`, supporting `u64::MAX`), `partial_objects` (cut-through arriving objects; 10 s `STALLED_PAYLOAD_TIMEOUT` while mid-payload), a `Notify`, a 256-slot `SubgroupRun` broadcast channel, and `datagram_arrivals` (a (group, arrival sequence) index for datagrams, pruned with eviction). A datagram group reopens as a new run generation when a late datagram arrives after the group closed; a scan of the group lists every run that still holds datagrams; run records are kept while an egress reader holds the group.
- **Knowledge & `resolve_fetch_range`**: Live inserts mark only received locations; closing the last open subgroup marks its tail past `LiveGroup` max; fetch fills mark received range minus `UnknownRange`. `resolve_fetch_range` returns `NotCovered` (sending FETCH upstream before `FETCH_OK`) unless live ingest is active, object 0 of every group is known, and every partial group still has an open subgroup (and no object in range is expired).
- **Eviction (`eviction_job.rs`, `EvictionQueues`)**: Runs every 5 s (`RELAY_CACHE_EVICT_INTERVAL_SECS`), visiting only indexed candidates (memory TTL 60 s, `MAX_CACHE_DURATION` capped at `RETENTION_LIMIT` 1 h, deleted disk segments—never full-track scan except end-of-broadcast purge). Keeps a live track's newest object past TTL for `Content Exists` and its newest object with a payload for late subscribers, and keeps the newest object when the retention limit or a deleted disk segment removes its copy, unless `MAX_CACHE_DURATION` expired, even after the rest of its group left; a disk-cached track's status objects also outlive TTL (see Disk cache). Caps tracked subgroups per group at `MAX_SUBGROUPS_PER_GROUP` (1,024). After the per-track pass, `TrackCacheStore::evict` enforces the store-wide in-memory payload cap (`RELAY_MEMORY_CACHE_BYTES`, default 2 GiB): `EvictionQueues.memory_payloads` indexes in-memory payloads by `received_at` even past the memory TTL, and a `BinaryHeap` over each track's oldest payload evicts oldest-first in O(log tracks + log objects) per payload. A disk-backed object loses only its in-memory payload; a memory-only object is removed with normal eviction bookkeeping (known ranges, emptied-group status objects, eviction generation). The ledger merges adjacent evicted Object IDs into inclusive ranges per Stream subgroup run. It checks for losses before the next resident object so a FETCH refill cannot hide an earlier gap. It retains the ranges while an egress reader holds the group token. A reader that missed evicted or expired objects gets `Evicted` rather than `Finished`, and a run that ended without a FIN gets `Aborted`. A live track's newest object and newest payload object stay exempt, so the cap can be exceeded by them and by payloads arriving within one eviction interval.
- **Track properties**: Forwarded whole and unchanged from the newest live publisher (or last cached set after publishers leave, draft-18 §2.5).
- **Disk cache (`RELAY_DISK_CACHE_DIR`)**: Client-origin tracks spill payloads asynchronously via `DiskCacheTask` into 60 s `<n>.seg` files (up to `RETENTION_LIMIT` / `RELAY_DISK_CACHE_BYTES`). Memory TTL drops in-memory payload bytes while retaining the index, and drops an object whose disk write was dropped (queue full) or failed; a payload-less status object (End of Group) outlives it only while its group holds a payload and leaves with the last one (memory TTL without a disk copy, retention limit or deleted segment) unless it is the live track's newest object; `publisher_left` purges track objects and segments 10 s after the last publisher departs. Ephemeral across restarts (deletes `*.seg` on startup).

### Egress (`modules/data_plane/egress`)
- **`EgressRunner`**: Lives as long as its `Consumer`. Dropping the stop `oneshot` stops it at once without `PUBLISH_DONE`. Sending a `PublishDoneReason` (the track's last upstream ended) makes the scheduler schedule the open events already queued and exit, and the runner waits for every send task to finish, bounded by `PUBLISH_DONE_GRACE_PERIOD`; `UPDATE_FAILED`, decided while the upstream is live, stops at once instead. A runner stopped before it started never becomes ready. The runner then sends `PUBLISH_DONE` after `SUBSCRIBE_OK` with Stream Count = streams it opened, or 2^62-1 when a stream open was in flight or cut midway (`DeliveryStats::stream_count`).
- **`EgressScheduler`**: Keeps one `SchedulePosition` (Start and restart counters) in step with `DeliveryControl`, schedules each subgroup from the Start Object ID in the Start group, subscribes to `SubgroupRun`, scans cached groups ≥ Start Location (clamped past Largest, respecting `GroupOrder` and `EndGroup`), rescans from Start on receiver lag or a restart, skips Forward `0` (restarting past Largest on Forward `0→1` or draft-18 Start widen), deduplicates runs by subgroup generation (forgetting groups the cache no longer holds once the map reaches 1,024 or twice what the last prune kept), and exits on `EndGroupReached` (sending `PUBLISH_DONE(SUBSCRIPTION_ENDED)` + `DownstreamSubscriptionEnded`).
- **`GroupSender`**: Max `MAX_CONCURRENT_SEND_TASKS` (256) per subscription. Opens stream lazily on first object, forwards partial arriving objects cut-through, sets `StreamPriority` before header and updates it while open/unacknowledged (`GroupPositions` ensures fair round-robin across equal-priority subscriptions). Subgroup streams read their subgroup in ascending Object ID order; datagrams read the cache's arrival order, filtered by Start Location, End Group, Forward State and update resume, so reordered datagrams and late datagrams of earlier groups are each sent once. On `Evicted` (or a payload that cannot be loaded) it resets an open stream with `INTERNAL_ERROR` and resumes after the lost objects on a new stream, so no FIN covers the gap (draft-14 §10.4.3).
  - **Stream credit**: every task's open waits in its connection's `moqt` queue, which hands each stream credit to the highest-priority waiting open across the session's subscriptions.
  - **Preemption**: an open that cannot complete at once resets, with `DELIVERY_TIMEOUT`, the lowest-priority open stream below it among the session's DELIVERY TIMEOUT subscriptions (listed in the session's `PreemptibleStreams`), as draft-14 §9.2.1.2 allows.
  - **`STREAM_CREDIT_TIMEOUT` (10 s)**: a group still unopened then drops; a subscription without DELIVERY TIMEOUT instead ends with `PUBLISH_DONE(TOO_FAR_BEHIND)` and leaves the directory (draft-14 §9.2.1.2).
  - **Per-object `DELIVERY TIMEOUT`**: resets with `DELIVERY_TIMEOUT` before open, during write, or before FIN ACK.
- **`FetchDeliveryTask`**: Streams `FetchCursor` objects immediately as groups become known; respects `FillBudget` (`FetchWait::{Never, Until, Unlimited}`), marking unknown gaps with draft-18 `End of Unknown Range` or resetting with `UNKNOWN_OBJECT_STATUS` / `INTERNAL_ERROR`. The cursor serves an object only once every position before it is decided, and resets (`INTERNAL_ERROR`) when eviction shrinks the decided range or a group closes over an undecided position instead of finishing, because a FIN claims every gap holds objects that do not exist (draft-18 §10.12.3).

## Relaying across versions
With `RELAY_MOQT_VERSIONS=draft-14,draft-18`, peers of both drafts share tracks transparently:
- **Mandatory Track Properties**: Refused at receipt by `moqt` (`UNSUPPORTED_EXTENSION`, mapped to `NOT_SUPPORTED` for draft-14); cached checks use `SubscribeHandler::understands` / `FetchHandler::understands`.
- **Single-preference conversion for draft-14**: `TrackCache::fix_single_preference` locks a draft-14 session's first scheduled preference for the track (consistent across live + FETCH to avoid `ObjectLedger` conflicts). Stream-locked sessions wrap datagrams as single-object streams on reserved Subgroup ID `2^61 + object_id` (`≥ 2^61` dropped); datagram-locked sessions send stream objects as datagrams (oversized dropped & counted in `datagrams_dropped`).
- **Fields the subscriber's draft cannot carry (`UnencodableObject`: draft-18 values ≥ 2^62 on draft-14, a draft-14 `DoesNotExist` status on draft-18)**: Extension header → reset subgroup stream and resume on new stream (or drop datagram); `DoesNotExist` status → skip the object on the same stream (or drop datagram; a draft-18 FETCH already omits non-Normal statuses); Group/Object ID → reset + end subscription with `PUBLISH_DONE(INTERNAL_ERROR)`; Subgroup ID → reset subgroup; a FETCH object with a value ≥ 2^62 → reset `INTERNAL_ERROR`.
- **Cascading**: Inner endpoints negotiate `RELAY_MOQT_VERSIONS`, preserving draft-18 properties/mixed preferences across draft-18 relays.

## Cascading relays (`modules/cascading`)
- **`RelayRouteRegistry`**: `NoopRelayRouteRegistry` (standalone) or `RedisRelayRouteRegistry` (15 s TTL, 5 s heartbeat re-registering local routes, `relay:<RELAY_ID>` hash with `host:port`, `public_host`, `status: active|draining`, `client_sessions`). Route keys hold namespaces and names in the draft-18 §1.5 form of `TrackNamespace`/`TrackName` `Display`, parsed back with `FromStr`.
- **Client-origin routes & reconciliation (`NamespaceRoutes`)**: `cascading/namespace_routes.rs` holds the route's turn (`NamespaceRegistry::lock_route`) across registry calls (`reconcile_publisher` / `reconcile_subscriber`), deriving Redis state from the namespace registry so crossing withdrawals and new requests converge (checked by `docs/architecture/relay/models/namespace.qnt`, whose traces `cascading/namespace_routes/model_based_tests.rs` replays on the relay). `PUBLISH_NAMESPACE`/`SUBSCRIBE_NAMESPACE` enters the namespace registry first and answers OK only once reconcile succeeds (idempotent `upsert_route.lua`); failure rolls back, reconciles, and replies `PUBLISH_NAMESPACE_ERROR` (notifying any local subscribers with `PUBLISH_NAMESPACE_DONE`) / `SUBSCRIBE_NAMESPACE_ERROR`. Remote subscriber relays receive `PUBLISH_NAMESPACE_DONE` only when reconcile withdraws the publisher route; `reconcile_publisher` returns the route's turn, held until remote subscriber relays are sent that DONE or a new publisher's `PUBLISH_NAMESPACE`, so they get them in route-change order (a slow relay dial delays only that namespace). Also reconciles track-publisher routes (`route:publisher:track:<ns>:<name>`, held in `NamespaceRoutes` itself, one turn per track) for `PUBLISH`-only tracks after each change of a track's client `PUBLISH`es (checked by `docs/architecture/relay/models/track_route.qnt`, whose traces `cascading/namespace_routes/track_route_model_based_tests.rs` replays on the relay). `WatchedNamespaceRoutes` registers watched-namespace routes held in the namespace registry (a watched track namespace and each of its prefixes, so a relay publishing any of them announces it here; reconciled every 5 s by `WatchedNamespaceJob`; dropped after 2 empty passes).
- **Split horizon**: Relay `SUBSCRIBE`/`FETCH` resolves to local clients only; inter-relay subscriptions release when the last client leaves; never loops between two relays.
- **`InterRelayConnectionManager`**: Lazily dials remote `inner_port` over `moqt::QUIC` (single-flight per relay, verified against `RELAY_INNER_CA_FILE` or OS roots matching `RELAY_ADVERTISE_HOST`), authenticates with `AUTH_RELAY_TOKEN`, and reuses the session for both `SUBSCRIBE`s and cascaded `DownstreamPublish`es.

## Observability (`modules/observability`)
- **`StatsExportTask`** (OTLP on): Emits 1 Hz `RelaySnapshot` (`relay.stats.snapshot` via `EventLogger`) + `ProcessGauges` ([`observability/architecture.md`](../observability/architecture.md)). Reads control-plane locks so a deadlock drops the relay from live view.
- **`StatsCollector`**: Lock-free-across-await reads of `SessionRepository`, `InterRelayConnectionManager::dialed_relay_ids`, directory tracks/subscriptions, `IngressStats`, `DeliveryStats`, `TrackCacheStore::occupancy`, `client_session_count`, `draining_since_ms`, and Linux `/proc/self/status` `VmRSS`.
- **`RemoteAddressWatchTask`**: Runs on every session (1 Hz poll of `Session::transport_addresses`), logging `connection migrated` at `INFO` on NAT rebinding / QUIC migration (RFC 9000 §9).

## Key Invariants, Design Direction & Testing

### Key Invariants
- **No cross-session deadlocks**: Each worker reads only its own session; departed mailboxes drop late events; ledger `RwLock` is never held across `.await`.
- **Track & subscription consistency**: One `Producer` per `(track, publisher)`; `SUBSCRIBE_OK` Largest Location equals egress start; Start Location is a lower bound; every dropped `Consumer` stops immediately and an ended one within `PUBLISH_DONE_GRACE_PERIOD`; ended upstreams always emit `PUBLISH_DONE` after `SUBSCRIBE_OK`.
- **Self-contained cache**: Identity is the `Location` key; `open_subgroups` RAII guards keep all waits bounded; eviction releases knowledge at exact evicted locations; `TrackCache` drops only when empty with `strong_count == 1` (and unlatched).
- **Client-scoped cascading & clean drain**: Redis routes and inter-relay subscriptions exist only for client demand (publisher/subscriber namespace routes match namespace registry state whenever no reconcile is in flight; no 3-hop relay forwarding); draining relays wait for clients to migrate before closing at timeout with `GOAWAY_TIMEOUT`.

### Design Direction
Three aggregates (`Track`, `SessionEntry`, `TrackCache`) + three registries (`SessionRepository`, `InMemoryLocalPubSubDirectory`, `NamespaceRegistry`). Sequences are thin choreography; state transitions return effects performed outside locks (never sending control messages under a `Track` lock or inside `Drop`).

### Testing Conventions
Colocated unit tests (`#[cfg(test)]`), shared mocks/`RelayHarness` in `test_support/`, randomized property tests in `control_plane/tests/message_sequences.rs` (`scripted_session.rs`), a model-equivalence property for `NamespaceState` transitions (`namespace_registry/namespace_state/tests/model_equivalence.rs`), model-based tests that replay traces of `models/track.qnt`, `models/namespace.qnt`, `models/track_route.qnt` and `models/upstream_drain.qnt` (`docs/architecture/moqt/models/mbt.sh`) by stopping the relay's tasks at each model action (`test_support/steps.rs` with `track_steps.rs`, `namespace_steps.rs`, `track_route_steps.rs` and `drain_steps.rs`), of `models/cache_eviction.qnt` on a `TrackCache`, and of `models/egress_scheduler.qnt` on an `EgressScheduler` stopped before each wake (`test_support/scheduler_steps.rs`), and multi-process E2E suites in `tests/*-e2e/run.sh`.

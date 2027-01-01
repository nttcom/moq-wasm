# `moqt` State Machines

Catalog of the lifecycles in `crates/moqt` that the code encodes implicitly (field combinations, map membership, drop guards, task locals, await order) and the explicit state each one stands for. Paths are relative to `crates/moqt/src/modules/`.

Each entry names the explicit states. Where a Quint model exists under [`models/`](models/), the model's sum type is the reference shape for an explicit Rust enum, and its `safety` invariant is what a refactor must keep. Run the models with [`models/README.md`](models/README.md).

**Legend** — *Encoding*: where the state lives today. *Model*: Quint file (`—` = not modeled; sequential or trivially explicit).

## Already explicit

| Enum | Location |
| --- | --- |
| `ObjectSink {Buffer, Receiver, Cancelled}` | `moqt/domains/connection.rs` |
| `Entry {Waiting, Abandoned}` (draft-14 inflight request), `LateResponseAction` | `moqt/version/draft14.rs` |
| `Holders {request, standings}` per role and track (absent = free), `Standing {AwaitingSubscribeOk, Held}` per Request ID, `Admission {Admitted, Duplicate, Replaces, Waiting}`, `SameKind {Accepted, Deferred}` | `moqt/version/track_subscriptions.rs` (`TrackSubscriptions`, in draft-14 `ControlChannel.subscriptions` and draft-18 `Requests.subscriptions`) |
| `AnswerSlot {Waiting, Answered, TimedOut}` | `moqt/control_plane/handler/update_answer.rs` |
| `Outstanding {PassedOn, Delayed}` | `moqt/domains/origin/new_group_requests.rs` |
| `Carried {Moved, Ends, Stays, Gone}` (outcome, not stored) | `moqt/domains/session/migration_task.rs` |
| `client::subscription::Reading {Unstarted, Objects, Groups}` | `client/subscription.rs` |
| `StreamDataSender<Uninitialized \| HeaderSent>` (typestate) | `moqt/data_plane/stream/stream_data_sender.rs` |
| `DecoderState {Start, Subgroup, Fetch}` | `moqt/version/draft18/objects.rs` |

## `OriginalPublisher`

| Machine | Encoding | Explicit states | Model |
| --- | --- | --- | --- |
| Track | `OriginState.tracks[key]` presence; `OriginTrack.lifecycle: Lifecycle` (`Live` / `Ended`) and `OriginTrack.delivery: Delivery` (`Undecided{datagrams}` / `Subgroup` / `Datagram`, decided by `OriginTrack::place`) in `moqt/domains/original_publisher.rs` | `Unregistered`, `Live{delivery: Undecided \| Subgroup \| Datagram}`, `Ended` | [`origin.qnt`](models/origin.qnt) |
| Outlet (per subscription and connection) | `OutletState` (`Serving(Serving{subscription, start, forward, send_task})` / `Released`; `Outlet::release`) in `moqt/domains/original_publisher.rs`; `state.subscriptions` stores the serving outlets' requests. The `Subscription` variant tells `Subscribed` from `Published` | `Serving{Subscribed \| Published, forward, start}`, `Released`, `Gone` | [`origin.qnt`](models/origin.qnt), [`origin_sessions.qnt`](models/origin_sessions.qnt) |
| Outlet send task | channel open/closed, `CancellationToken`, task position | `Idle`, `Sending`, `Ending`, `Cancelling`, `Exited` | [`outlet_send_task.qnt`](models/outlet_send_task.qnt) |
| `TrackWriter` group | `GroupSlot` (`NoGroup` / `Open` / `Abandoned`) and `GroupNumbering{first, next, pending_gap}` (`next: None` = exhausted) in `moqt/domains/track_writer.rs` | `Fresh`, `Open(g)`, `Abandoned(g)`, `Between`, `Exhausted`, `Consumed` × `PendingGap(n)` | [`track_writer.qnt`](models/track_writer.qnt) |
| Forward State per outlet | `Serving.forward`, `start`, writer `abandoned` | `InGroup`, `LeftGroup(g)`, `WaitingNextGroup`, `NotStarted` | [`origin_sessions.qnt`](models/origin_sessions.qnt) |
| Demand (on-demand publishing) | `demand: Option<Demand{reported}>` | `NotOnDemand`, `OnDemand{Wanted \| Unwanted}` | [`origin_sessions.qnt`](models/origin_sessions.qnt) |
| NEW_GROUP_REQUEST throttle | explicit, the model's types field by field: `OriginTrack.new_group_requests: Option<NewGroupRequests>` (`None` = `Disabled`) in `moqt/domains/original_publisher.rs`; `NewGroupRequests{open_group: Option<OpenGroup>, outstanding: Option<Outstanding>}` in `moqt/domains/origin/new_group_requests.rs` (independent: a request before the first group is `PassedOn` with no open group; a late enable seeds the open group from the numbering); `DelayEnded` / `DelayDone` are `NewGroupDelayTask` progress | `Disabled`, `Enabled{NoGroup \| Open(g)} × {NotOutstanding \| PassedOn \| Delayed}` | [`new_group_requests.qnt`](models/new_group_requests.qnt) |
| Cache expiry | `cache.entries`, `cache_expiry: Option<CacheExpiryTask>` | `Empty`, `Holding{Armed(at) \| Unarmed}` | [`cache_expiry.qnt`](models/cache_expiry.qnt) |
| FETCH serve task | `OriginState.fetches[key]` presence | `Serving`, `Absent` | [`fetch_serve_task.qnt`](models/fetch_serve_task.qnt) |
| `TrackReader` read task | task position, channel closed | `AwaitingReceiver`, `FetchingPrefix`, `Reading`, `Draining`, `Done`; `awaiting_new_group`: `Waiting{held}`, `FetchingFallback`, `Live` | [`track_reader.qnt`](models/track_reader.qnt) (new-group wait and fallback only) |

## Subscriber side

| Machine | Encoding | Explicit states | Model |
| --- | --- | --- | --- |
| Track-alias sink | explicit: `ObjectSink` (`Buffer` / `Receiver` / `Cancelled`) in `moqt/domains/connection.rs`; absent `ObjectSinks.sinks[alias]` = `Unknown`, closed `SinkReceiver.sender` = `ReceivingOrphaned`; `pending_objects` and `expiries` are private to `ObjectSinks` | `Unknown`, `Buffering(age, n)`, `Receiving`, `ReceivingOrphaned`, `Cancelled(age)` | [`object_sinks.qnt`](models/object_sinks.qnt) |
| Subscription | version-layer request entry, sink, `receiver_map`, carried record, `PublishDoneExpiryTask.waiting` | `Reserving`, `AwaitingOk`, `OkUnregistered`, `ActiveUnclaimed`, `ActiveClaimed`, `DoneDraining`, `Cancelled`, `Rejected`, `Abandoned` | [`subscription.qnt`](models/subscription.qnt) |
| PUBLISH_DONE countdown | `Countdown` (`Counting{arrived, needed}` / `GraceOnly`) in `moqt/runtime/tasks/publish_done_expiry_task.rs`, owned by its future in `expiries`; `waiting` membership = counting down | `Idle`, `Counting(n)`, `GraceOnly`, `Expired` | [`subscription.qnt`](models/subscription.qnt) |
| Subscriber Forward / update | `Subscription.forward`, `last_update` (per-subscription `tokio::sync::Mutex` held from the repeated option through the send, before the carried read lock), carried `option` | `Original(forward)`, `Updated(option)` | [`subscriber_forward_update.qnt`](models/subscriber_forward_update.qnt) |
| Pending FETCH | `fetch_notification_map`, `fetch_receiver_map`, `PendingFetch.kept` | `Registered`, `StreamDelivered`, `Kept`, `Accepted`, `Removed`, `ConnectionClosed` | [`pending_fetch.qnt`](models/pending_fetch.qnt) |
| PUBLISH_NAMESPACE record | `NamespaceRecord` (`Unrecorded` / `Recorded` / `Answered`) as `PendingPublishNamespace.record` in `moqt/domains/pending_publish_namespace.rs`; `published_namespaces` and carried `published_namespaces` changed only together by `PublishedNamespaceRecord` (`insert`, made before the send / `keep` / `discard` / `forget`, and its `Drop`) and `SessionContext::withdraw_published_namespace` / `forget_cancelled_namespace` / `forget_ended_namespace_request` in `moqt/domains/session_context.rs` | `Pending`, `Accepted`, `Rejected`, `Withdrawn`, `Cancelled` | [`publish_namespace.qnt`](models/publish_namespace.qnt) |
| SUBSCRIBE_NAMESPACE (carried) | carried `namespaces[id]` | `InFlight`, `Carried`, `Removed` | [`subscribe_namespace_carried.qnt`](models/subscribe_namespace_carried.qnt) |
| `NamespaceWatchers` entry | `Vec<Arc<Watcher>>` with a `CoalescingQueue` (`closed`) per watcher; removed by `NamespaceEventReceiver::close` / `Drop` | `Active`, `Ended` (session end: drains pending), `Closed` (pending dropped) | [`namespace_watchers.qnt`](models/namespace_watchers.qnt) |

## Version layer — draft-14

| Machine | Encoding | Explicit states | Model |
| --- | --- | --- | --- |
| Outgoing request | `InflightRequests` (`Open(id → Entry)` / `Closed`) and `Entry` (`Waiting` / `Abandoned`) in `version/draft14.rs`, `RegisteredSender` / `ReceivedResponse` / `FailInflightRequests` drop guards | `Unregistered`, `Waiting`, `Abandoned`, `Delivered`, `Accepted`, `Withdrawing`, `Failed` | [`draft14_requests.qnt`](models/draft14_requests.qnt) |
| Outbound Request ID credit | `OutgoingRequestIds{next, blocked: Option<u64>}` in `version/draft14.rs`, `peer_request_id_limit`, reservation guard | `Free`, `WaitingForCredit`, `BlockedNotified`, `Reserved`, `Consumed`, `Closed` | [`draft14_requests.qnt`](models/draft14_requests.qnt) |
| Inbound Request ID window | `PeerRequests{next, limit, open}` in `version/draft14/peer_requests.rs` | `InWindow`, `NeedsRaise`, `Full` (accepting side only: one spare ID; a new request on it is refused), `Violation` | [`draft14_inbound_request_id.qnt`](models/draft14_inbound_request_id.qnt) |
| GOAWAY received | `Connection.go_away_received` | `NotReceived`, `Received`, `Violation` | [`draft14_goaway_received.qnt`](models/draft14_goaway_received.qnt) |

## Version layer — draft-18

| Machine | Encoding | Explicit states | Model |
| --- | --- | --- | --- |
| Outgoing request stream | `requests.outgoing[id]`; caller side `RequestCancel(CallerState)` (`AwaitingResponse` / `Delivered` / `Ended`) in `version/draft18/sent_requests.rs`; task side the first message in `OutgoingRequestTask::read` (`version/draft18/request_streams/outgoing.rs`) | `Opening`, `AwaitingResponse`, `Established`, `Rejected`, `Ended` | [`draft18_outgoing_request.qnt`](models/draft18_outgoing_request.qnt) |
| Incoming request stream | task locals `reading`, `watching_stop`, `go_away_received`, `kind`/`updated_kind`; `requests.incoming[id]` `answer_written`; `accept_request` waiting for a same-kind role in `wait_for_subscription` | `Accepting`, `WaitingForRole`, `Open`, `AnsweredReading`, `HalfClosed`, `Ended` | [`draft18_incoming_request.qnt`](models/draft18_incoming_request.qnt) |
| Serving FETCH | `ServedFetch{response, progress: FetchProgress}` in `version/draft18/served_fetch.rs`, entry presence | `Open`, `ResponseAttached`, `OkSent`, `ResponseEnded`, `Done`, `Cancelled`, `Rejected` | [`draft18_fetch.qnt`](models/draft18_fetch.qnt) |
| REQUEST_UPDATE | outbound `UpdateWaiters` queue (`enqueue` / `withdraw_unwritten` / `answer_front`) and per-update typestate `QueuedUpdate` → `UpdateAnswer` in `version/update_answer.rs`; inbound `FuturesOrdered` + `AnswerSlot` gated on the request's `answer_written` | per update: `Queued`, `Written`, `Answered`, `TimedOut` | [`draft18_request_update.qnt`](models/draft18_request_update.qnt) |
| Namespace subscription / advertisement | `held_namespaces`, `answer_written`, `advertised`, `blocked_tracks` | `Unanswered{held}`, `Accepted`, `Removed`; per track `Blocked` | [`namespace_subscription.qnt`](models/namespace_subscription.qnt) |
| Registry binding | `binding: OnceLock` | `Unbound`, `Bound` | — |

## Control plane

| Machine | Encoding | Explicit states | Model |
| --- | --- | --- | --- |
| Handler answer (`ResponseGuard`) | `Answer` enum in the shared `Arc<Request>`, whose `Drop` auto-rejects (`handler/response_guard.rs`) | `Unanswered`, `Answered` | [`response_guard.qnt`](models/response_guard.qnt) |

## Session, migration and client

| Machine | Encoding | Explicit states | Model |
| --- | --- | --- | --- |
| Migration router | `Router::route` locals `previous: Option<Previous>` and `moving: Option<Move>` (`Move{migrated, deadline}`; `deadline` is unset while the current connection is read) in `moqt/domains/session/migration_task.rs` | `Steady`, `Draining`, `Migrating`, `MigratingCurrentLost`, `Reconnecting`, `Ended` | [`migration.qnt`](models/migration.qnt) |
| Connection | `go_away_received`, `closed_locally`, `served`, membership in `connections` | `Live`, `GoAwayReceived`, `ClosedLocally`, `ClosedByPeer`, `Retired` | [`migration.qnt`](models/migration.qnt) |
| Group cutover | `GroupCutover{current_start, newest, cutover: Option<u64>}` (`None` is `Waiting`, `Some(c)` is `At(c)`; `changes()` wakes when `newest` or the cutover changes) in `moqt/domains/group_cutover.rs` | `newest` × `Waiting`, `At(c)` | [`group_cutover.qnt`](models/group_cutover.qnt) |
| Session close | `UnacknowledgedStreams`, no session flag | `Open`, `Closing`, `Closed` | [`unacknowledged_streams.qnt`](models/unacknowledged_streams.qnt) |
| Client event loop (`Routes`) | `EventLoopTask` handle, route tables | `Running`, `Ended`, `Closed` | [`client_routes.qnt`](models/client_routes.qnt) |
| `TrackFollower` | `Follow::run` local `follower: Follower` (`Idle` / `Following(Subscription)` / `FollowingWithHandover(Subscription)`) in `client/track_follower.rs` | `Idle`, `Following`, `FollowingWithHandover` | [`track_follower.qnt`](models/track_follower.qnt) |
| `TrackWriter` subscriber notifications (client) | `subscribers: Arc<Semaphore>` | `Open`, `Closed`, `Unregistered` | [`client_track_writer.qnt`](models/client_track_writer.qnt) |

## Data plane and transport

| Machine | Encoding | Explicit states | Model |
| --- | --- | --- | --- |
| `StreamOpenQueue` | `waiting` ordered by rank and arrival, one shared `in_flight` future, per-waiter wakers | `Unborn`, `Runnable`, `Sleeping`, `Opened`, `Cancelled` | [`stream_open_queue.qnt`](models/stream_open_queue.qnt) |
| `StreamDataSender<HeaderSent>` | `payload_remaining`, per-connection `streams` | `BetweenObjects`, `InPayload`, `Closed` | [`stream_data_sender.qnt`](models/stream_data_sender.qnt) |
| `StreamDataReceiver` | `header_returned`, `first_part`, `open`, `arriving`, `pending`, `failed` | `AwaitHeader`, `HeaderPeeked`, `Objects`, `InPayload`, `Failed`, `Ended` | [`stream_data_receiver.qnt`](models/stream_data_receiver.qnt) |
| `FetchDataReceiver` | `carry`, `request_end`, `ledger` | `Reading`, `Resumed`, `Ended`, `Failed` | [`fetch_data_receiver.qnt`](models/fetch_data_receiver.qnt) |
| `ObjectLedger` entry | map per `Location` | `Absent`, `Recorded` | [`object_ledger.qnt`](models/object_ledger.qnt) |
| QMux session / streams | `closed` watch, `ended`, `SendQuota`, receive counters | session `Handshaking`, `Open`, `Closed`; send `Open`, `Finished`, `Reset`, `Stopped`, `Lost`; receive derived from `final_size`/`reset_code` | [`qmux_session.qnt`](models/qmux_session.qnt), [`qmux_send_stream.qnt`](models/qmux_send_stream.qnt), [`qmux_receive_stream.qnt`](models/qmux_receive_stream.qnt) |

## Verification results

A model with an unfixed known defect keeps that fix off in its `*_current` instance and expects `violation`; every other `*_current` holds `safety`, and each `*_without_<switch>` instance turns one guard off and shows the defect it prevents. `check.sh` reproduces this.

`origin_sessions` models the connection's rule that a SUBSCRIBE and a PUBLISH of one track never share a role (draft-18 §5.1, `TrackSubscriptions`), so a session that is both a subscriber and a PUBLISH peer of one track never gets two serving outlets, even from a peer that SUBSCRIBEs to a track it takes by PUBLISH. Without the refusal of a SUBSCRIBE that meets the session's PUBLISH (`origin_sessions_without_subscribe_refusal`), a crossing SUBSCRIBE gets an outlet too; without the refusal to send a PUBLISH while the connection holds the session's SUBSCRIBE (`origin_sessions_without_publish_refusal`), a PUBLISH sent before `OriginalPublisher` handles that SUBSCRIBE does.

Refuted by the models: OriginalPublisher outlets surviving a disconnect (one `OriginalPublisher` per client session; `retire` releases them), Forward State demand drift, `group` and `abandoned` both set in `TrackWriter`, `ended` before a failing `close()` leaking a FETCH entry (quinn's `finish` does not fail there), and PUBLISH_NAMESPACE_DONE racing an in-flight PUBLISH_NAMESPACE (the peer sees them in order).

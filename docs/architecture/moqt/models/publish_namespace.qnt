// A model of one namespace this side announces with PUBLISH_NAMESPACE, on a
// session that follows GOAWAY (crates/moqt/src/modules/moqt):
// - `Publisher::announce` / `begin_publish_namespace` (domains/publisher.rs):
//   sends PUBLISH_NAMESPACE under the `carried` read lock, then
//   `PublishedNamespaceRecord::insert` (domains/session_context.rs) inserts the
//   record into `SessionContext::published_namespaces` and
//   `CarriedRequests::published_namespaces`, and the handle's
//   `NamespaceRecord` becomes `Recorded`.
// - `PendingPublishNamespace::accepted` (domains/pending_publish_namespace.rs):
//   moves the handle to `NamespaceRecord::Answered`; on Rejected / Timeout /
//   ProtocolViolation, `PublishedNamespaceRecord::forget` removes the `published_namespaces` entry, then
//   awaits the `carried` read lock, removes the carried entry and, while
//   still holding the lock, sends PUBLISH_NAMESPACE_DONE on the other live
//   connections that announced it (`forget_carried_namespaces`). A lost
//   connection keeps the record. Dropping the handle while `Recorded` drops
//   the `PublishedNamespaceRecord`, whose `Drop` removes the
//   `published_namespaces` entry and spawns the carried removal.
// - Dropping a `PendingPublishNamespace` before `accepted` cancels its request
//   stream, which ends the announcement at the peer of that connection; the
//   answer still in flight is never read.
// - `Publisher::publish_namespace_done` (domains/publisher.rs):
//   `SessionContext::withdraw_published_namespace` removes every local record
//   of the namespace, awaits the `carried` read lock and removes the carried
//   ones; then it ends the namespace's request on every live connection.
// - The peer ending the request stream
//   (`peer_ended` in version/draft18/request_streams/outgoing.rs, unless it
//   follows a GOAWAY) raises `SessionEvent::PublishNamespaceCancel` to the
//   application and removes the `published_namespaces` entries
//   (`forget_cancelled_namespace`: every one of the namespace;
//   `forget_ended_namespace_request`: the ended request's, the same here with
//   one request), then spawns the carried removal, which awaits the `carried`
//   read lock and withdraws the namespace from the other live connections as
//   `forget` does.
// - `migrate` (domains/session/migration_task.rs): under the `carried` write
//   lock, sends PUBLISH_NAMESPACE again on the new connection for every
//   carried namespace and awaits its answer; then the new connection becomes
//   current and the old one stays live until it is retired.
//
// One action is one critical section: one `std::sync::Mutex` hold, or one
// stretch of a task between two `.await`s. The peer of each connection
// answers a PUBLISH_NAMESPACE when it receives it, and a message's effect at
// the peer is applied when it is sent.
//
// Switches (`publish_namespace_current` turns on the fixes the code
// implements; `DONE_DURING_BEGIN` is a misuse `publish_namespace_done`'s doc
// rules out):
// - FORGET_ON_DROP: dropping a `PendingPublishNamespace` unanswered forgets
//   its record, as a rejection does.
// - FORGET_ON_CANCEL: an incoming end of the request by the peer
//   forgets the
//   records of the namespace.
// - WITHDRAW_ELSEWHERE: `forget`, once it holds the `carried` lock, sends
//   PUBLISH_NAMESPACE_DONE on the other live connections, where a migration
//   may have announced the namespace again meanwhile.
// - DONE_DURING_BEGIN: the application may call `publish_namespace_done`
//   before `begin_publish_namespace` returned.
//
// Check (from this directory, Java 21+ on PATH; `quint` is
// @informalsystems/quint 0.34):
//   quint typecheck publish_namespace.qnt
//   quint verify --backend tlc --main publish_namespace_current --invariant safety publish_namespace.qnt
// and likewise for the other instances at the end of the file.
//
// Model-based test (domains/pending_publish_namespace/model_based_tests.rs):
// replays `publish_namespace_current` on a real session that follows GOAWAY
// and its router, both connections on draft-18, and compares the state after
// every step. `NamespaceStep` (crates/moqt/src/modules/test_support/
// namespace_steps.rs) stops `announce` before `record`, each forget and
// `publish_namespace_done` before the `carried` read lock, and `migrate`
// holding the write lock, until the test takes the next action.
// - The peer answers the application's PUBLISH_NAMESPACE when `takeAnswer`
//   takes it, so that the answer is still in flight while the model says so.
// - `retireOld` stops serving a SUBSCRIBE the model does not have, which kept
//   the router from releasing the old connection.
// - The code starts one forget for each of a refusal, a dropped handle and a
//   cancel where the model starts one; the later ones find nothing to remove.
// - `carried` is not compared while `migrate` holds the write lock.
module publish_namespace {
  const FORGET_ON_DROP: bool
  const FORGET_ON_CANCEL: bool
  const WITHDRAW_ELSEWHERE: bool
  const DONE_DURING_BEGIN: bool

  pure val C1 = "c1"
  pure val C2 = "c2"
  pure val CONNS = Set(C1, C2)

  // The application's `PendingPublishNamespace` and what `accepted` told it.
  type Handle =
    | NoHandle // not announced yet
    | Sending  // PUBLISH_NAMESPACE written, `carried` read lock held, no record yet
    | Pending  // `begin_publish_namespace` returned; the answer is not taken
    | Accepted // `accepted` returned Ok
    | Lost     // `accepted` returned SessionClosed; the record stays for the migration
    | Refused  // `accepted` returned Rejected
    | WithdrawnRequest // `accepted` returned Withdrawn
    | Dropped  // dropped without `accepted`

  // What else the application did or heard about the namespace.
  type Intent =
    | Wanted         // nothing but the handle
    | CancelReceived // `SessionEvent::PublishNamespaceCancel`
    | Withdrawing    // `publish_namespace_done` removed the local records
    | Withdrawn      // `publish_namespace_done` returned

  // The answer to the application's PUBLISH_NAMESPACE, sent and not yet taken.
  type Answer =
    | NoAnswer
    | OkInFlight
    | ErrorInFlight
    | ClosedInFlight
    | WithdrawnInFlight // `publish_namespace_done` cancelled the request

  // `PublishedNamespaceRecord::forget` between its two steps, with the
  // connection whose answer or cancel started it.
  type Forget = NoForget | AwaitCarried(str)

  type Migration = NotMoved | Locked | Moved

  type State = {
    handle: Handle,
    intent: Intent,
    // The connection the application's PUBLISH_NAMESPACE went on.
    conn: str,
    answer: Answer,
    forget: Forget,
    // `SessionContext::published_namespaces` holds the record:
    // `Session::publishes_namespace` answers this.
    published: bool,
    // `CarriedRequests::published_namespaces` holds the record: a migration
    // announces it again.
    carried: bool,
    migration: Migration,
    current: str,
    live: Set[str],
    // Whether the peer of each connection considers the namespace announced.
    peer: str -> bool,
  }

  var s: State

  action init = s' = {
    handle: NoHandle,
    intent: Wanted,
    conn: C1,
    answer: NoAnswer,
    forget: NoForget,
    published: false,
    carried: false,
    migration: NotMoved,
    current: C1,
    live: Set(C1),
    peer: CONNS.mapBy(_ => false),
  }

  def withdrawnOn(conns: Set[str]): str -> bool =
    CONNS.mapBy(c => if (conns.contains(c)) false else s.peer.get(c))

  // `announce` up to `send_publish_namespace` returning: holds the `carried`
  // read lock, so no migration runs. The peer answers at once.
  action begin(accepts: bool): bool = all {
    s.handle == NoHandle,
    s.migration != Locked,
    s' = {
      ...s,
      handle: Sending,
      conn: s.current,
      answer: if (accepts) OkInFlight else ErrorInFlight,
      peer: if (accepts) s.peer.set(s.current, true) else s.peer,
    },
  }

  // `announce` after the send: inserts both records, drops the read lock.
  action record = all {
    s.handle == Sending,
    s' = { ...s, handle: Pending, published: true, carried: true },
  }

  // `forget`'s first step: the `published_namespaces` entry goes.
  def forgetting(from: str): State =
    { ...s, published: false, forget: AwaitCarried(from) }

  // `accepted` takes the answer.
  action takeAnswer = all {
    s.answer != NoAnswer,
    s.handle == Pending,
    val taken = { ...s, answer: NoAnswer }
    match s.answer {
      | OkInFlight => s' = { ...taken, handle: Accepted }
      | ErrorInFlight =>
        s' = { ...taken, handle: Refused, published: false, forget: AwaitCarried(s.conn) }
      | ClosedInFlight => s' = { ...taken, handle: Lost }
      | WithdrawnInFlight => s' = { ...taken, handle: WithdrawnRequest }
      | NoAnswer => s' = s
    },
  }

  // The application drops its `PendingPublishNamespace`, which cancels the
  // request.
  action dropHandle = all {
    s.handle == Pending,
    val kept =
      if (FORGET_ON_DROP and s.forget == NoForget) forgetting(s.conn) else s
    s' = { ...kept, handle: Dropped, answer: NoAnswer, peer: withdrawnOn(Set(s.conn)) },
  }

  // The connection `forget` started from, or "" when it is not running.
  def forgetFrom: str = match s.forget {
    | NoForget => ""
    | AwaitCarried(c) => c
  }

  // `forget`'s second step, under the `carried` read lock.
  action forgetCarried = all {
    s.forget != NoForget,
    s.migration != Locked,
    s' = {
      ...s,
      carried: false,
      forget: NoForget,
      peer: if (WITHDRAW_ELSEWHERE) withdrawnOn(s.live.exclude(Set(forgetFrom))) else s.peer,
    },
  }

  // `publish_namespace_done` up to `read_carried().await`.
  action done = all {
    s.handle != NoHandle,
    DONE_DURING_BEGIN or s.handle != Sending,
    s.intent == Wanted,
    s' = { ...s, intent: Withdrawing, published: false },
  }

  // `publish_namespace_done` after the read lock: removes the carried
  // records and sends PUBLISH_NAMESPACE_DONE on every live connection.
  action doneFinish = all {
    s.intent == Withdrawing,
    s.migration != Locked,
    s' = {
      ...s,
      intent: Withdrawn,
      carried: false,
      peer: withdrawnOn(s.live),
      answer:
        if (s.live.contains(s.conn) and s.answer != NoAnswer) WithdrawnInFlight
        else s.answer,
    },
  }

  // The peer of `c` sends PUBLISH_NAMESPACE_CANCEL; on the connection of the
  // application's request it follows any answer still in flight.
  action peerCancels(c: str): bool = all {
    s.live.contains(c),
    s.peer.get(c),
    c != s.conn or s.answer == NoAnswer,
    val heard = {
      ...s,
      peer: s.peer.set(c, false),
      intent: if (s.intent == Wanted) CancelReceived else s.intent,
    }
    s' = if (FORGET_ON_CANCEL and s.forget == NoForget)
      { ...heard, published: false, forget: AwaitCarried(c) }
    else heard,
  }

  // `migrate` takes the `carried` write lock once no request holds the read lock.
  action migrateLock = all {
    s.migration == NotMoved,
    s.handle != Sending,
    s' = { ...s, migration: Locked },
  }

  // `migrate` announces every carried namespace on the new connection, which
  // accepts, makes it current and drops the write lock.
  action migrateFinish = all {
    s.migration == Locked,
    s' = {
      ...s,
      migration: Moved,
      current: C2,
      live: Set(C1, C2),
      peer: s.peer.set(C2, s.carried),
    },
  }

  // The old connection closes; an answer still on it becomes SessionClosed.
  action retireOld = all {
    s.migration == Moved,
    s.live.contains(C1),
    s' = {
      ...s,
      live: Set(C2),
      peer: s.peer.set(C1, false),
      answer:
        if (s.conn == C1 and Set(OkInFlight, ErrorInFlight).contains(s.answer)) ClosedInFlight
        else s.answer,
    },
  }

  action step = any {
    nondet accepts = Set(true, false).oneOf()
    begin(accepts),
    record,
    takeAnswer,
    dropHandle,
    forgetCarried,
    done,
    doneFinish,
    nondet c = CONNS.oneOf()
    peerCancels(c),
    migrateLock,
    migrateFinish,
    retireOld,
  }

  // The application still holds the announcement: it has a handle that was
  // not refused or dropped, heard no cancel and did not withdraw it.
  val wanted: bool =
    Set(Pending, Accepted, Lost).contains(s.handle) and s.intent == Wanted

  // No message, answer, lock or two-step call is in flight.
  val settled: bool = and {
    s.answer == NoAnswer,
    s.forget == NoForget,
    s.handle != Sending,
    s.intent != Withdrawing,
    s.migration != Locked,
  }

  // `Session::publishes_namespace` is true exactly while the application
  // holds the announcement (its doc: "has neither withdrawn it nor had it
  // refused").
  val publishesWhatTheAppHolds: bool = settled implies (s.published == wanted)

  // A migration announces the namespace again exactly while the application
  // holds the announcement.
  val carriesWhatTheAppHolds: bool = settled implies (s.carried == wanted)

  // The peer of the current connection considers the namespace announced
  // exactly while the application holds the announcement.
  val peerAnnouncesWhatTheAppHolds: bool =
    settled implies (s.peer.get(s.current) == wanted)

  val safety: bool = and {
    publishesWhatTheAppHolds,
    carriesWhatTheAppHolds,
    peerAnnouncesWhatTheAppHolds,
  }
}

// expect: ok
// mbt: modules::moqt::domains::pending_publish_namespace::model_based_tests::the_namespace_follows_every_trace_of_the_model
module publish_namespace_current {
  import publish_namespace(
    FORGET_ON_DROP = true,
    FORGET_ON_CANCEL = true,
    WITHDRAW_ELSEWHERE = true,
    DONE_DURING_BEGIN = false,
  ).*
}


// Each fix but one: shows the remaining bug on its own.
// expect: violation
module publish_namespace_without_drop_fix {
  import publish_namespace(
    FORGET_ON_DROP = false,
    FORGET_ON_CANCEL = true,
    WITHDRAW_ELSEWHERE = true,
    DONE_DURING_BEGIN = false,
  ).*
}

// expect: violation
module publish_namespace_without_cancel_fix {
  import publish_namespace(
    FORGET_ON_DROP = true,
    FORGET_ON_CANCEL = false,
    WITHDRAW_ELSEWHERE = true,
    DONE_DURING_BEGIN = false,
  ).*
}

// expect: violation
module publish_namespace_without_withdraw_fix {
  import publish_namespace(
    FORGET_ON_DROP = true,
    FORGET_ON_CANCEL = true,
    WITHDRAW_ELSEWHERE = false,
    DONE_DURING_BEGIN = false,
  ).*
}

// With every fix, an application that withdraws the namespace before
// `begin_publish_namespace` returned still leaves a record behind.
// expect: violation
module publish_namespace_done_during_begin {
  import publish_namespace(
    FORGET_ON_DROP = true,
    FORGET_ON_CANCEL = true,
    WITHDRAW_ELSEWHERE = true,
    DONE_DURING_BEGIN = true,
  ).*
}

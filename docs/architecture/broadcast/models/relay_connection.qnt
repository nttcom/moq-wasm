// A model of one broadcast on a client session: `ConnectedRelay` and
// `RelayEvents` (crates/broadcast/src/relay_connection.rs), `CatalogTrack`
// (relay_connection/catalog_track.rs) and `CatalogRefreshTask`
// (relay_connection/catalog_refresh_task.rs).
//
// Track 0 is the catalog; 1 and 2 are tracks it lists, which one call may add
// or drop together, as a video brings its timeline and the chat. A catalog
// send publishes 1, then 2, then 0; a close ends 2, then 1, then 0 (the
// catalog order and the name order of the code differ in the same way).
//
// One action is one hold of a lock, or one stretch between two awaits:
// - `callUpdate` is the lock hold of `update_metadata`; an update that changes
//   nothing returns Ok without a send. `callRemove` is the one of
//   `end_removed_track`.
// - `startSend` takes `CatalogTrack::sending` and reads the metadata.
//   `register` joins two steps of the code, `register_track` and the
//   subscription to withdrawals in `OriginalPublisher::publish`: the model
//   misses a withdrawal between them, which the PUBLISH does not see.
//   `sendPublish` takes `publishing`, held until `publishAnswered` or
//   `publishFails`; `writeCatalog` writes the group and releases `sending`.
// - `withdrawRemoved` then `endRemoved`, and `withdrawClosed` then `endClosed`,
//   are `OriginalPublisher::end_track`: it withdraws a PUBLISH in flight, then
//   waits for `publishing` and ends the track.
// - `close`, `endClosed`, `endCatalog`, `withdrawNamespace` are
//   `ConnectedRelay::close`.
// - `checkSubscribe`, `registerSubscribe`, `acceptSubscribe` are
//   `RelayEvents::serve_subscribe`; `checkWrite` and `registerWrite` are
//   `BroadcastContext::origin_track` of a `send_object`.
// - `tick` and `seeMove` are the arms of `CatalogRefreshTask::refresh`.
// - `lose`, `move`, `endSession` and `seeDisconnect` stand for the session: a
//   reconnect or a GOAWAY both show as `move`. The session carries answered
//   subscriptions to the new connection (../../moqt/models/migration.qnt).
//   `closeLocally` is `client::Session::close`, which drops the handlers
//   without an event (../../moqt/models/client_routes.qnt).
//
// Switches on in the code (an instance without one must fail):
// - SENDING_LOCK: one catalog send at a time.
// - ANNOUNCING_LOCK: `withdraw_namespace` waits for an announce still running.
// - SEND_CHECKS_OPEN: a send started after the close or the disconnect fails.
// Switches off in the code, each a known defect and a fix for it:
// - FIX_CLOSE_WAITS: `close` withdraws the PUBLISHes in flight, then takes
//   `sending` before it ends the tracks, and a send checks before each track
//   that the broadcast is open.
// - FIX_REGISTER_OPEN: a SUBSCRIBE is refused once the broadcast is closed,
//   and a SUBSCRIBE or a write registers its track under the lock it checks
//   the state with.
// - FIX_RETRY: an update or a removal whose send failed is sent, and its
//   tracks are ended, by the next call.
// - FIX_REMOVE_HOLDS: a removal ends its tracks before it releases `sending`,
//   so that an update that lists them again publishes them after, and leaves
//   out those its own catalog lists again.
// - FIX_LOCAL_CLOSE: a broadcast learns that its session was closed locally.
//
// Every property but `endedStops` and `removalKeepsListed` is checked only once
// nothing runs, so a fix that deadlocks passes.
//
// Left out: `abandon` and the 10 s limit, keys, datagrams, on-demand tracks,
// `publish_track`, which checks and registers its track in two steps as a write
// does (FIX_REGISTER_OPEN), declared tracks, the stream ledger, FETCH, the
// peer's PUBLISH_NAMESPACE_CANCEL, two broadcasts of one namespace, and the
// order of waiters on a lock (any may go first here). Dropping the last clone
// aborts the refresh, which the type system ensures.
//
// Check (from docs/architecture/moqt/models, Java 21+):
//   ./check.sh ../../broadcast/models/relay_connection.qnt
//   ./test.sh ../../broadcast/models/relay_connection.qnt
//
// models: crates/broadcast/src/relay_connection.rs
// models: crates/broadcast/src/relay_connection/catalog_track.rs
// models: crates/broadcast/src/relay_connection/catalog_refresh_task.rs
module relay_connection {
  // Which of "update", "remove", "refresh", "close", "subscribe", "write",
  // "announce", "wait", "lose", "local" take part.
  const PARTS: Set[str]
  const SENDING_LOCK: bool
  const ANNOUNCING_LOCK: bool
  const SEND_CHECKS_OPEN: bool
  const FIX_CLOSE_WAITS: bool
  const FIX_REGISTER_OPEN: bool
  const FIX_RETRY: bool
  const FIX_REMOVE_HOLDS: bool
  const FIX_LOCAL_CLOSE: bool

  pure val CALLERS = Set("update", "remove", "refresh")
  pure val LISTABLE = Set(1, 2)
  pure val TRACKS = Set(0, 1, 2)
  pure val CHANGES = Set(Set(1), Set(1, 2))

  // An outlet of the session's PUBLISH. `Released` after the peer's
  // UNSUBSCRIBE, which the same connection is not sent a PUBLISH for again.
  type Outlet = NoOutlet | Serving | Released

  type Send =
    | NoSend
    | Wanted                       // waits for `sending`
    | Registering(int)             // about to register the track
    | Publishing(int)              // waits for `publishing`
    | AwaitingOk(int)              // holds `publishing`
    | Writing

  type Caller = {
    send: Send,
    names: Set[int],      // the metadata the send read
    withdrawn: bool,      // its PUBLISH was withdrawn
    ending: Set[int],     // tracks a removal still has to end
  }

  type Closing = Open | Ending(Set[int]) | WithdrawingNamespace | Closed

  type Handling = NoEvent | Checked(int) | Registered(int)

  type Broadcast = {
    listed: Set[int], hasCatalog: bool,
    unsent: bool,         // the metadata changed since it was last sent (FIX_RETRY)
    since: int,           // catalog_sent_since_tick: -1 None, 0 false, 1 true
    published: Set[int],
    announced: bool, closed: bool, disconnected: bool,
    callers: str -> Caller, closing: Closing,
    // The track a removal or the close withdrew and is about to end, or -1.
    removing: int, endingClosed: int,
    subscribe: Handling, write: Handling,
    announcing: bool,     // PUBLISH_NAMESPACE awaits its answer
    waiting: bool,        // a `wait_for_subscriber`
    refreshing: bool,
  }

  type Origin = { live: int -> bool, outlet: int -> Outlet, subscribed: int -> bool }

  type Session = {
    up: bool, ended: bool, moved: bool, eventQueued: bool,
    namespace: bool,      // the relay holds the namespace
    told: Set[int], everTold: bool, // the newest catalog the relay has
  }

  // What the callers were told, and nothing the code reads.
  type Seen = {
    updated: Set[int],    // listed by an update that returned Ok
    removed: Set[int],    // dropped by a removal that returned Ok
    cancelled: bool,      // a removal withdrew another caller's PUBLISH of a listed track
    failed: bool,         // a send failed, or the relay changed, since the last one that succeeded
  }

  var b: Broadcast
  var o: Origin
  var s: Session
  var seen: Seen

  pure val idle: Caller = { send: NoSend, names: Set(), withdrawn: false, ending: Set() }

  action start(running: bool): bool = all {
    b' = {
      listed: if (running) LISTABLE else Set(), hasCatalog: running or not(PARTS.contains("announce")), unsent: false, since: if (running) 1 else -1,
      published: if (running) TRACKS else Set(), announced: running or not(PARTS.contains("announce")), closed: false, disconnected: false,
      callers: CALLERS.mapBy(_ => idle), closing: Open,
      removing: -1, endingClosed: -1, subscribe: NoEvent, write: NoEvent,
      announcing: false, waiting: PARTS.contains("wait"), refreshing: true },
    o' = {
      live: TRACKS.mapBy(_ => running), outlet: TRACKS.mapBy(_ => if (running) Serving else NoOutlet),
      subscribed: TRACKS.mapBy(_ => false) },
    s' = { up: true, ended: false, moved: false, eventQueued: false, namespace: running or not(PARTS.contains("announce")),
      told: if (running) LISTABLE else Set(), everTold: running },
    seen' = { updated: Set(), removed: Set(), cancelled: false, failed: false },
  }
  action init = { nondet running = Set(false, true).oneOf() start(running) }

  val open = not(b.closed) and not(b.disconnected)
  // Holds `sending`.
  def sends(c: str): bool = {
    val caller = b.callers.get(c)
    if (caller.send == NoSend) FIX_REMOVE_HOLDS and caller.ending != Set() else caller.send != Wanted
  }
  val sending = CALLERS.exists(sends)
  val publishing = CALLERS.exists(c => match b.callers.get(c).send {
    | AwaitingOk(_) => true
    | _ => false })
  def idleCaller(c: str): bool = b.callers.get(c).send == NoSend and b.callers.get(c).ending == Set()
  def withCaller(c: str, caller: Caller): Broadcast = { ...b, callers: b.callers.set(c, caller) }

  // A withdrawal reaches a `publish` that waits for `publishing` or its answer.
  def withdraw(t: int): str -> Caller = CALLERS.mapBy(c => {
    val caller = b.callers.get(c)
    { ...caller, withdrawn: caller.withdrawn or caller.send == Publishing(t) or caller.send == AwaitingOk(t) }
  })
  pure def ended(x: Origin, t: int): Origin = { live: x.live.set(t, false),
    outlet: x.outlet.set(t, NoOutlet), subscribed: x.subscribed.set(t, false) }

  // For the states an action is not enabled in.
  action disabled = all { false, b' = b, o' = o, s' = s, seen' = seen }

  // ---- the callers of a send

  action callUpdate(change: Set[int]): bool = all {
    PARTS.contains("update"), idleCaller("update"), open, b.announced,
    o' = o, s' = s,
    if (change.subseteq(b.listed) and not(FIX_RETRY and b.unsent)) all {
      b' = b,
      seen' = { ...seen, updated: seen.updated.union(change) },
    } else all {
      b' = { ...b, listed: b.listed.union(change), hasCatalog: true, unsent: true,
        callers: b.callers.set("update", { ...idle, send: Wanted, names: change }) },
      seen' = { ...seen, updated: seen.updated.exclude(change), removed: seen.removed.exclude(change) },
    },
  }

  action callRemove(change: Set[int]): bool = {
    // With the fix, a removal that failed is taken up again.
    val dropped = if (FIX_RETRY) change.intersect(b.listed.union(b.published)) else change.intersect(b.listed)
    all {
      PARTS.contains("remove"), idleCaller("remove"), open,
      o' = o, s' = s,
      if (dropped == Set()) all {
        b' = b,
        seen' = { ...seen, removed: seen.removed.union(change.exclude(b.listed)) },
      } else all {
        b' = { ...b, listed: b.listed.exclude(dropped), unsent: true,
          callers: b.callers.set("remove", { ...idle, send: Wanted, ending: dropped }) },
        seen' = { ...seen, updated: seen.updated.exclude(dropped), removed: seen.removed.exclude(dropped) },
      },
    }
  }

  // The caller's view of a send that is done. A refresh has no one to tell.
  def finished(c: str, ok: bool): Seen = {
    val caller = b.callers.get(c)
    val now = { ...seen, failed: not(ok) }
    if (c == "update" and ok) { ...now, updated: seen.updated.union(caller.names.intersect(b.listed)) } else now
  }
  action failSend(c: str): bool = all {
    b' = { ...withCaller(c, idle), refreshing: b.refreshing and (c != "refresh" or open) },
    seen' = finished(c, false), o' = o, s' = s,
  }

  action startSend(c: str): bool = all {
    b.callers.get(c).send == Wanted,
    not(SENDING_LOCK and sending),
    if (SEND_CHECKS_OPEN and not(open)) failSend(c)
    else if (not(b.hasCatalog)) all { b' = withCaller(c, idle), o' = o, s' = s, seen' = seen }
    else all {
      b' = withCaller(c, { ...b.callers.get(c), names: b.listed, withdrawn: false,
        send: Registering(if (b.listed.contains(1)) 1 else if (b.listed.contains(2)) 2 else 0) }),
      o' = o, s' = s, seen' = seen },
  }

  action register(c: str): bool = match b.callers.get(c).send {
    | Registering(t) =>
      if (FIX_CLOSE_WAITS and SEND_CHECKS_OPEN and b.closed) failSend(c) else all {
        b' = { ...withCaller(c, { ...b.callers.get(c), send: Publishing(t), withdrawn: false }),
          published: b.published.union(Set(t)) },
        o' = { ...o, live: o.live.set(t, true) }, s' = s, seen' = seen }
    | _ => disabled
  }

  pure def after(t: int, names: Set[int]): Send =
    if (t == 0) Writing else if (t == 1 and names.contains(2)) Registering(2) else Registering(0)

  action sendPublish(c: str): bool = match b.callers.get(c).send {
    | Publishing(t) => all {
        not(publishing),
        if (o.outlet.get(t) != NoOutlet) all {
          b' = withCaller(c, { ...b.callers.get(c), send: after(t, b.callers.get(c).names) }),
          o' = o, s' = s, seen' = seen }
        else if (b.callers.get(c).withdrawn or not(s.up)) failSend(c)
        else all {
          b' = withCaller(c, { ...b.callers.get(c), send: AwaitingOk(t) }), o' = o, s' = s, seen' = seen } }
    | _ => disabled
  }

  action publishAnswered(c: str): bool = match b.callers.get(c).send {
    | AwaitingOk(t) => all {
        s.up, not(b.callers.get(c).withdrawn),
        b' = withCaller(c, { ...b.callers.get(c), send: after(t, b.callers.get(c).names) }),
        o' = { ...o, live: o.live.set(t, true), outlet: o.outlet.set(t, Serving) }, s' = s, seen' = seen }
    | _ => disabled
  }

  // Refused, timed out, withdrawn, or lost with its connection.
  action publishFails(c: str): bool = match b.callers.get(c).send {
    | AwaitingOk(_) => failSend(c)
    | _ => disabled
  }

  action writeCatalog(c: str): bool = all {
    b.callers.get(c).send == Writing,
    val caller = b.callers.get(c)
    val taken = s.up and o.outlet.get(0) == Serving
    val removal = if (c != "remove" or not(s.up)) Set()
      else if (FIX_REMOVE_HOLDS) caller.ending.exclude(caller.names) else caller.ending
    all {
      b' = { ...withCaller(c, { ...idle, ending: removal }), since: 1,
        unsent: b.unsent and not(s.up and caller.names == b.listed) },
      s' = if (taken) { ...s, told: caller.names, everTold: true } else s,
      seen' = { ...finished(c, s.up), failed: not(taken) }, o' = o,
    },
  }

  action withdrawRemoved(t: int): bool = all {
    b.callers.get("remove").send == NoSend, b.callers.get("remove").ending.contains(t), b.removing == -1,
    b' = { ...b, callers: withdraw(t), removing: t }, o' = o, s' = s,
    seen' = { ...seen, cancelled: seen.cancelled or (b.listed.contains(t) and withdraw(t) != b.callers) },
  }
  action endRemoved(t: int): bool = {
    val caller = b.callers.get("remove")
    all {
      b.removing == t, not(publishing),
      b' = { ...b, removing: -1,
        callers: b.callers.set("remove", { ...caller, ending: caller.ending.exclude(Set(t)) }),
        published: if (FIX_RETRY) b.published.exclude(Set(t)) else b.published },
      o' = ended(o, t), s' = s,
      seen' = { ...seen, removed: seen.removed.union(Set(t).exclude(b.listed)) },
    }
  }

  // ---- the refresh

  action tick = all {
    PARTS.contains("refresh"), b.refreshing, idleCaller("refresh"), b.since != -1,
    b' = { ...b, since: 0, callers: if (b.since == 0) b.callers.set("refresh", { ...idle, send: Wanted }) else b.callers },
    o' = o, s' = s, seen' = seen,
  }
  action seeMove = all {
    PARTS.contains("refresh"), b.refreshing, idleCaller("refresh"), s.moved,
    b' = if (b.since != -1) withCaller("refresh", { ...idle, send: Wanted }) else b,
    o' = o, s' = { ...s, moved: false }, seen' = seen,
  }

  // ---- close

  action close = all {
    PARTS.contains("close"), b.closing == Open, not(b.closed),
    b' = { ...b, closed: true, waiting: false, closing: Ending(b.listed.union(b.published).exclude(Set(0))),
      callers: if (FIX_CLOSE_WAITS) CALLERS.mapBy(c => { ...b.callers.get(c), withdrawn: true }) else b.callers },
    o' = o, s' = s, seen' = seen,
  }

  action withdrawClosed = match b.closing {
    | Ending(left) => {
        val t = if (left.contains(2)) 2 else 1
        all { left != Set(), b.endingClosed == -1, not(FIX_CLOSE_WAITS and sending),
          b' = { ...b, callers: withdraw(t), endingClosed: t }, o' = o, s' = s, seen' = seen } }
    | _ => disabled
  }
  action endClosed = match b.closing {
    | Ending(left) => all {
        b.endingClosed != -1, not(publishing),
        b' = { ...b, endingClosed: -1, closing: Ending(left.exclude(Set(b.endingClosed))) },
        o' = ended(o, b.endingClosed), s' = s, seen' = seen }
    | _ => disabled
  }
  action endCatalog = all {
    b.closing == Ending(Set()), not(sending) or not(SENDING_LOCK), not(publishing),
    b' = { ...b, closing: WithdrawingNamespace,
      hasCatalog: false, since: -1 },
    o' = ended(o, 0), s' = s, seen' = seen,
  }
  action withdrawNamespace = all {
    b.closing == WithdrawingNamespace, not(ANNOUNCING_LOCK and b.announcing),
    b' = { ...b, closing: Closed }, o' = o, s' = { ...s, namespace: false }, seen' = seen,
  }

  // ---- announce

  action announce = all {
    PARTS.contains("announce"), open, not(b.announced), not(b.announcing), s.up,
    b' = { ...b, announcing: true, hasCatalog: true }, o' = o, s' = s, seen' = seen,
  }
  action announceAnswered = all {
    b.announcing, s.up,
    b' = { ...b, announcing: false, announced: true }, o' = o, s' = { ...s, namespace: true }, seen' = seen,
  }
  action announceFails = all {
    b.announcing, b' = { ...b, announcing: false }, o' = o, s' = s, seen' = seen,
  }

  // ---- the relay's requests and the caller's writes

  action checkSubscribe(t: int): bool = all {
    PARTS.contains("subscribe"), s.up, b.closing != Closed, b.subscribe == NoEvent,
    not(o.subscribed.get(t)), b.listed.contains(t) or (t == 0 and b.hasCatalog),
    not(FIX_REGISTER_OPEN) or not(b.closed),
    b' = { ...b, subscribe: if (FIX_REGISTER_OPEN) Registered(t) else Checked(t) },
    o' = if (FIX_REGISTER_OPEN) { ...o, live: o.live.set(t, true) } else o, s' = s, seen' = seen,
  }
  action registerSubscribe = match b.subscribe {
    | Checked(t) => all { b' = { ...b, subscribe: Registered(t) },
        o' = { ...o, live: o.live.set(t, true) }, s' = s, seen' = seen }
    | _ => disabled
  }
  // An ended track leaves the SUBSCRIBE to be rejected.
  action acceptSubscribe = match b.subscribe {
    | Registered(t) => all {
        b' = { ...b, subscribe: NoEvent, waiting: b.waiting and not(o.live.get(t)) },
        o' = if (o.live.get(t) and s.up) { ...o, subscribed: o.subscribed.set(t, true) } else o,
        s' = s, seen' = seen }
    | _ => disabled
  }

  action checkWrite(t: int): bool = all {
    PARTS.contains("write"), b.write == NoEvent, open, b.listed.contains(t),
    b' = if (FIX_REGISTER_OPEN) b else { ...b, write: Checked(t) },
    o' = if (FIX_REGISTER_OPEN) { ...o, live: o.live.set(t, true) } else o, s' = s, seen' = seen,
  }
  action registerWrite = match b.write {
    | Checked(t) => all { b' = { ...b, write: NoEvent },
        o' = { ...o, live: o.live.set(t, true) }, s' = s, seen' = seen }
    | _ => disabled
  }

  // ---- the session

  action unsubscribe(t: int): bool = all {
    PARTS.contains("lose"), s.up, o.outlet.get(t) == Serving,
    o' = { ...o, outlet: o.outlet.set(t, Released) }, b' = b, s' = s, seen' = seen,
  }
  action lose = all {
    PARTS.contains("lose"), s.up, b' = b, o' = o, s' = { ...s, up: false }, seen' = seen,
  }
  // `publish` drops the Released outlets of an earlier connection.
  action move = all {
    not(s.up), not(s.ended), b' = b,
    o' = { ...o, outlet: TRACKS.mapBy(t => if (o.outlet.get(t) == Released) NoOutlet else o.outlet.get(t)) },
    s' = { ...s, up: true, moved: true, told: Set(), everTold: false },
    seen' = { ...seen, failed: true },
  }
  action endSession = all {
    not(s.up), not(s.ended), b' = b, o' = o, s' = { ...s, ended: true, eventQueued: true }, seen' = seen,
  }
  action seeDisconnect = all {
    s.eventQueued, b' = { ...b, disconnected: true, waiting: false },
    o' = o, s' = { ...s, eventQueued: false }, seen' = seen,
  }
  action closeLocally = all {
    PARTS.contains("local"), s.up,
    b' = if (FIX_LOCAL_CLOSE) { ...b, disconnected: true, waiting: false } else b,
    o' = o, s' = { ...s, up: false, ended: true }, seen' = seen,
  }

  action step = any {
    nondet change = CHANGES.oneOf() any { callUpdate(change), callRemove(change) },
    nondet c = CALLERS.oneOf()
    any { startSend(c), register(c), sendPublish(c), publishAnswered(c), publishFails(c), writeCatalog(c) },
    nondet t = LISTABLE.oneOf() any { withdrawRemoved(t), endRemoved(t), checkWrite(t) },
    nondet t = TRACKS.oneOf() any { checkSubscribe(t), unsubscribe(t) },
    tick, seeMove, close, withdrawClosed, endClosed, endCatalog, withdrawNamespace,
    announce, announceAnswered, announceFails, registerSubscribe, acceptSubscribe, registerWrite,
    lose, move, endSession, seeDisconnect, closeLocally,
  }

  // ---- properties

  val quiet = CALLERS.forall(idleCaller) and b.subscribe == NoEvent and b.write == NoEvent
    and not(b.announcing) and not(s.eventQueued) and (b.closing == Open or b.closing == Closed)

  // Once `close` returned and nothing runs, no track is served or takes a
  // SUBSCRIBE, and the relay does not hold the namespace.
  val closedEndsAll = (quiet and b.closing == Closed) implies
    TRACKS.forall(t => not(o.live.get(t)) and o.outlet.get(t) == NoOutlet and not(o.subscribed.get(t)))
  val closedWithdrawsNamespace = (quiet and b.closing == Closed) implies not(s.namespace)
  // The newest catalog of the relay lists exactly the tracks of the broadcast,
  // unless the last send failed or the relay changed since.
  val newestCatalog = (quiet and s.everTold and s.up and open and not(seen.failed)) implies s.told == b.listed
  // A track the relay's catalog lists was not ended, unless the last send
  // failed, which its caller was told and the refresh makes again.
  val listedIsLive = (quiet and s.up and open and not(seen.failed)) implies
    s.told.intersect(b.listed).forall(t => o.live.get(t))
  // A catalog that lists the track of a successful update was sent, or will
  // be by the refresh.
  val updatedIsSent = (quiet and s.up and open and not(s.everTold)) implies
    (seen.updated.intersect(b.listed) == Set() or b.since != -1)
  // A track a removal dropped successfully was ended.
  val removedIsEnded = (quiet and open) implies
    seen.removed.exclude(b.listed).forall(t => o.outlet.get(t) == NoOutlet)
  // A removal does not fail the send of another caller that lists its track.
  val removalKeepsListed = not(seen.cancelled)
  // A session that ended leaves no wait and tells the refresh to stop.
  val endedStops = (s.ended and not(s.eventQueued)) implies (not(b.waiting) and not(open))

  val safety = and {
    closedEndsAll, closedWithdrawsNamespace, newestCatalog, listedIsLive,
    updatedIsSent, removedIsEnded, removalKeepsListed, endedStops,
  }
}

// With every fix, by the parts that interleave.
// expect: ok
module relay_connection_fixed_close {
  import relay_connection(PARTS = Set("update", "refresh", "close", "announce"),
    SENDING_LOCK = true, ANNOUNCING_LOCK = true, SEND_CHECKS_OPEN = true,
    FIX_CLOSE_WAITS = true, FIX_REGISTER_OPEN = true, FIX_RETRY = true, FIX_REMOVE_HOLDS = true, FIX_LOCAL_CLOSE = true).*

  // The close withdraws the PUBLISH, so that the send ends before the tracks do.
  run closeDuringASendTest = start(false).then(announce).then(announceAnswered)
    .then(callUpdate(Set(1, 2))).then(startSend("update"))
    .then(register("update")).then(sendPublish("update")).then(close).then(publishFails("update"))
    .then(withdrawClosed).then(endClosed).then(withdrawClosed).then(endClosed).then(endCatalog).then(withdrawNamespace)
    .then(all { b' = b, o' = o, s' = s, seen' = seen,
      assert(quiet and safety) })
}

// expect: ok
module relay_connection_fixed_requests {
  import relay_connection(PARTS = Set("update", "close", "subscribe", "write"),
    SENDING_LOCK = true, ANNOUNCING_LOCK = true, SEND_CHECKS_OPEN = true,
    FIX_CLOSE_WAITS = true, FIX_REGISTER_OPEN = true, FIX_RETRY = true, FIX_REMOVE_HOLDS = true, FIX_LOCAL_CLOSE = true).*
}

// expect: ok
module relay_connection_fixed_remove {
  import relay_connection(PARTS = Set("update", "remove", "refresh"),
    SENDING_LOCK = true, ANNOUNCING_LOCK = true, SEND_CHECKS_OPEN = true,
    FIX_CLOSE_WAITS = true, FIX_REGISTER_OPEN = true, FIX_RETRY = true, FIX_REMOVE_HOLDS = true, FIX_LOCAL_CLOSE = true).*

  // A track listed again while its removal waits is published again after it.
  run listedAgainTest = start(true).then(callRemove(Set(1))).then(startSend("remove"))
    .then(register("remove")).then(sendPublish("remove")).then(register("remove")).then(sendPublish("remove")).then(callUpdate(Set(1))).then(writeCatalog("remove"))
    .then(withdrawRemoved(1)).then(endRemoved(1)).then(startSend("update")).then(register("update")).then(sendPublish("update")).then(publishAnswered("update"))
    .then(register("update")).then(sendPublish("update")).then(register("update")).then(sendPublish("update")).then(writeCatalog("update"))
    .then(all { b' = b, o' = o, s' = s, seen' = seen,
      assert(quiet and safety and o.outlet.get(1) == Serving and s.told == Set(1, 2)) })
}

// expect: ok
module relay_connection_fixed_session_update {
  import relay_connection(PARTS = Set("update", "refresh", "lose"),
    SENDING_LOCK = true, ANNOUNCING_LOCK = true, SEND_CHECKS_OPEN = true,
    FIX_CLOSE_WAITS = true, FIX_REGISTER_OPEN = true, FIX_RETRY = true, FIX_REMOVE_HOLDS = true, FIX_LOCAL_CLOSE = true).*
}

// expect: ok
module relay_connection_fixed_session_remove {
  import relay_connection(PARTS = Set("remove", "refresh", "lose"),
    SENDING_LOCK = true, ANNOUNCING_LOCK = true, SEND_CHECKS_OPEN = true,
    FIX_CLOSE_WAITS = true, FIX_REGISTER_OPEN = true, FIX_RETRY = true, FIX_REMOVE_HOLDS = true, FIX_LOCAL_CLOSE = true).*
}

// expect: ok
module relay_connection_fixed_session_both {
  import relay_connection(PARTS = Set("update", "remove", "lose"),
    SENDING_LOCK = true, ANNOUNCING_LOCK = true, SEND_CHECKS_OPEN = true,
    FIX_CLOSE_WAITS = true, FIX_REGISTER_OPEN = true, FIX_RETRY = true, FIX_REMOVE_HOLDS = true, FIX_LOCAL_CLOSE = true).*
}

// expect: ok
module relay_connection_fixed_wait {
  import relay_connection(PARTS = Set("update", "close", "subscribe", "wait", "lose", "local"),
    SENDING_LOCK = true, ANNOUNCING_LOCK = true, SEND_CHECKS_OPEN = true,
    FIX_CLOSE_WAITS = true, FIX_REGISTER_OPEN = true, FIX_RETRY = true, FIX_REMOVE_HOLDS = true, FIX_LOCAL_CLOSE = true).*
}

// The code.
// expect: violation
module relay_connection_current {
  import relay_connection(PARTS = Set("update", "remove", "refresh", "close", "subscribe", "write", "announce", "wait", "lose", "local"),
    SENDING_LOCK = true, ANNOUNCING_LOCK = true, SEND_CHECKS_OPEN = true,
    FIX_CLOSE_WAITS = false, FIX_REGISTER_OPEN = false, FIX_RETRY = false, FIX_REMOVE_HOLDS = false, FIX_LOCAL_CLOSE = false).*
}

// expect: violation
module relay_connection_without_close_waits {
  import relay_connection(PARTS = Set("update", "close"),
    SENDING_LOCK = true, ANNOUNCING_LOCK = true, SEND_CHECKS_OPEN = true,
    FIX_CLOSE_WAITS = false, FIX_REGISTER_OPEN = true, FIX_RETRY = true, FIX_REMOVE_HOLDS = true, FIX_LOCAL_CLOSE = true).*

  // The send publishes track 2 after the close ended it.
  run publishedAfterItsEndTest = start(false).then(callUpdate(Set(1, 2))).then(startSend("update"))
    .then(register("update")).then(sendPublish("update")).then(close).then(withdrawClosed).then(publishAnswered("update")).then(endClosed)
    .then(register("update")).then(sendPublish("update")).then(publishAnswered("update")).then(withdrawClosed).then(endClosed)
    .then(register("update")).then(sendPublish("update")).then(publishAnswered("update")).then(writeCatalog("update")).then(endCatalog).then(withdrawNamespace)
    .then(all { b' = b, o' = o, s' = s, seen' = seen,
      assert(quiet and not(closedEndsAll) and o.outlet.get(2) == Serving) })
}

// expect: violation
module relay_connection_without_register_open {
  import relay_connection(PARTS = Set("close", "subscribe"),
    SENDING_LOCK = true, ANNOUNCING_LOCK = true, SEND_CHECKS_OPEN = true,
    FIX_CLOSE_WAITS = true, FIX_REGISTER_OPEN = false, FIX_RETRY = true, FIX_REMOVE_HOLDS = true, FIX_LOCAL_CLOSE = true).*

  // The catalog still lists the track that the close has ended.
  run subscribedAfterItsEndTest = start(true).then(close).then(withdrawClosed).then(endClosed)
    .then(checkSubscribe(2)).then(registerSubscribe).then(acceptSubscribe)
    .then(withdrawClosed).then(endClosed).then(endCatalog).then(withdrawNamespace)
    .then(all { b' = b, o' = o, s' = s, seen' = seen,
      assert(quiet and not(closedEndsAll) and o.subscribed.get(2)) })
}

// expect: violation
module relay_connection_without_register_open_write {
  import relay_connection(PARTS = Set("close", "write"),
    SENDING_LOCK = true, ANNOUNCING_LOCK = true, SEND_CHECKS_OPEN = true,
    FIX_CLOSE_WAITS = true, FIX_REGISTER_OPEN = false, FIX_RETRY = true, FIX_REMOVE_HOLDS = true, FIX_LOCAL_CLOSE = true).*

  // The write checks before the close and registers after it.
  run registeredAfterItsEndTest = start(true).then(checkWrite(2)).then(close)
    .then(withdrawClosed).then(endClosed).then(withdrawClosed).then(endClosed).then(endCatalog).then(withdrawNamespace).then(registerWrite)
    .then(all { b' = b, o' = o, s' = s, seen' = seen,
      assert(quiet and not(closedEndsAll) and o.live.get(2)) })
}

// expect: violation
module relay_connection_without_retry_update {
  import relay_connection(PARTS = Set("update", "refresh"),
    SENDING_LOCK = true, ANNOUNCING_LOCK = true, SEND_CHECKS_OPEN = true,
    FIX_CLOSE_WAITS = true, FIX_REGISTER_OPEN = true, FIX_RETRY = false, FIX_REMOVE_HOLDS = true, FIX_LOCAL_CLOSE = true).*

  // The second call finds the track listed and returns Ok; no catalog was sent.
  run unsentUpdateTest = start(false).then(callUpdate(Set(1))).then(startSend("update"))
    .then(register("update")).then(sendPublish("update")).then(publishFails("update")).then(callUpdate(Set(1)))
    .then(all { b' = b, o' = o, s' = s, seen' = seen,
      assert(quiet and not(updatedIsSent)) })
}

// expect: violation
module relay_connection_without_retry_remove {
  import relay_connection(PARTS = Set("remove", "lose"),
    SENDING_LOCK = true, ANNOUNCING_LOCK = true, SEND_CHECKS_OPEN = true,
    FIX_CLOSE_WAITS = true, FIX_REGISTER_OPEN = true, FIX_RETRY = false, FIX_REMOVE_HOLDS = true, FIX_LOCAL_CLOSE = true).*

  // The second call finds the track gone and returns Ok; it was never ended.
  run unendedRemovalTest = start(true).then(callRemove(Set(1))).then(startSend("remove"))
    .then(register("remove")).then(sendPublish("remove")).then(register("remove")).then(sendPublish("remove")).then(lose).then(writeCatalog("remove"))
    .then(move).then(callRemove(Set(1)))
    .then(all { b' = b, o' = o, s' = s, seen' = seen,
      assert(quiet and not(removedIsEnded) and o.outlet.get(1) == Serving) })
}

// expect: violation
module relay_connection_without_remove_holds {
  import relay_connection(PARTS = Set("update", "remove"),
    SENDING_LOCK = true, ANNOUNCING_LOCK = true, SEND_CHECKS_OPEN = true,
    FIX_CLOSE_WAITS = true, FIX_REGISTER_OPEN = true, FIX_RETRY = true, FIX_REMOVE_HOLDS = false, FIX_LOCAL_CLOSE = true).*

  // The removal ends a track the update listed again in between.
  run endedWhileListedTest = start(true).then(callRemove(Set(1))).then(startSend("remove"))
    .then(register("remove")).then(sendPublish("remove")).then(register("remove")).then(sendPublish("remove")).then(writeCatalog("remove"))
    .then(callUpdate(Set(1))).then(startSend("update"))
    .then(register("update")).then(sendPublish("update")).then(register("update")).then(sendPublish("update")).then(register("update")).then(sendPublish("update"))
    .then(writeCatalog("update")).then(withdrawRemoved(1)).then(endRemoved(1))
    .then(all { b' = b, o' = o, s' = s, seen' = seen,
      assert(quiet and not(listedIsLive) and s.told == Set(1, 2)) })

  // Track 2 was listed but never published. The removal withdraws the PUBLISH
  // of an update that lists it again.
  run cancelledUpdateTest = start(false).then(callUpdate(Set(1, 2))).then(startSend("update"))
    .then(register("update")).then(sendPublish("update")).then(publishAnswered("update"))
    .then(register("update")).then(sendPublish("update")).then(publishFails("update"))
    .then(callRemove(Set(1, 2))).then(startSend("remove"))
    .then(register("remove")).then(sendPublish("remove")).then(publishAnswered("remove")).then(writeCatalog("remove"))
    .then(callUpdate(Set(1, 2))).then(startSend("update"))
    .then(register("update")).then(sendPublish("update")).then(register("update")).then(sendPublish("update"))
    .then(withdrawRemoved(2)).then(publishFails("update"))
    .then(all { b' = b, o' = o, s' = s, seen' = seen,
      assert(not(removalKeepsListed) and seen.failed and b.listed == Set(1, 2)) })
}

// expect: violation
module relay_connection_without_local_close {
  import relay_connection(PARTS = Set("wait", "local"),
    SENDING_LOCK = true, ANNOUNCING_LOCK = true, SEND_CHECKS_OPEN = true,
    FIX_CLOSE_WAITS = true, FIX_REGISTER_OPEN = true, FIX_RETRY = true, FIX_REMOVE_HOLDS = true, FIX_LOCAL_CLOSE = false).*

  run waitingWithoutASessionTest = start(true).then(closeLocally)
    .then(all { b' = b, o' = o, s' = s, seen' = seen,
      assert(quiet and not(endedStops) and b.waiting) })
}

// The guards the code relies on.
// expect: violation
module relay_connection_without_sending_lock {
  import relay_connection(PARTS = Set("update", "refresh"),
    SENDING_LOCK = false, ANNOUNCING_LOCK = true, SEND_CHECKS_OPEN = true,
    FIX_CLOSE_WAITS = true, FIX_REGISTER_OPEN = true, FIX_RETRY = true, FIX_REMOVE_HOLDS = true, FIX_LOCAL_CLOSE = true).*
}

// expect: violation
module relay_connection_without_announcing_lock {
  import relay_connection(PARTS = Set("close", "announce"),
    SENDING_LOCK = true, ANNOUNCING_LOCK = false, SEND_CHECKS_OPEN = true,
    FIX_CLOSE_WAITS = true, FIX_REGISTER_OPEN = true, FIX_RETRY = true, FIX_REMOVE_HOLDS = true, FIX_LOCAL_CLOSE = true).*
}

// expect: violation
module relay_connection_without_send_checks_open {
  import relay_connection(PARTS = Set("refresh", "close"),
    SENDING_LOCK = true, ANNOUNCING_LOCK = true, SEND_CHECKS_OPEN = false,
    FIX_CLOSE_WAITS = true, FIX_REGISTER_OPEN = true, FIX_RETRY = true, FIX_REMOVE_HOLDS = true, FIX_LOCAL_CLOSE = true).*
}

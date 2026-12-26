// A model of the carried record of a SUBSCRIBE_NAMESPACE / SUBSCRIBE_TRACKS
// interest on a client session that follows GOAWAY
// (crates/moqt/src/modules/moqt/domains/subscriber/namespace.rs:
// `subscribe_namespace_request`, `subscribe_namespace_answered`,
// `unsubscribe_namespace`, `withdraw_namespace_request`; the migration
// re-sends `carried.namespaces` from domains/session/migration_task.rs).
//
// One namespace and one interest are modeled; each id in IDS is a logical
// subscription for that same `(namespace, interest)` pair with its carried
// record `carried[id]`. Two logical subscriptions for the pair share one
// merged subscription on the new connection, which `migrateSubscribe` sends
// once and `peerActive[1]` counts as one. `subscribe(id)` is
// `subscribe_namespace_request` up to `subscribe_namespace_ok`: under the
// carried read lock it inserts the record and sends the request on the
// current connection; while waiting it is `InFlight`. `peerOk` /
// `peerReject` are the peer's answer arriving;
// `lose(conn)` closes a connection and turns a pending answer into
// `SessionClosed`. `timeOut(id)` is a request timing out after the peer
// accepted it; its SUBSCRIBE_NAMESPACE_OK is still on the way, and
// `lateOkArrives(id)` is the draft-14 receive side withdrawing it on that
// connection (`withdraw_late_subscribe_namespace`). The peer keys draft-14
// namespace subscriptions by prefix alone, so that UNSUBSCRIBE_NAMESPACE ends
// every subscription for the namespace there.
// `handleAnswer(id)` runs the code after `subscribe_namespace_ok`:
// - Ok: the caller gets Ok and the record stays (`Carried`).
// - SessionClosed/Send after the session moved past the request's connection
//   (`moved_after_loss`): the caller gets Ok and the record stays.
// - any other error, or a loss before the move: the record is removed
//   (`Removed`) and the caller gets Err.
// `unsubscribe` is `unsubscribe_namespace(namespace)` on idle records: it
// drops the namespace's records and sends UNSUBSCRIBE_NAMESPACE on every
// live connection.
// A withdrawal (a failure's or `unsubscribe`'s) decides from the records
// which live connections to withdraw from; `withdrawWrite(id)` /
// `unsubscribeWrite` write those UNSUBSCRIBE_NAMESPACEs when the decision and
// the write are separate steps (FIX_SERIALIZED_WITHDRAW off).
// `migrateLock` / `migrateSubscribe` / `migrateFinish` are `migrate`: it holds
// the carried write lock, re-sends one namespace interest per namespace on
// connection 1 (the new peer answers OK), then moves to it and releases the
// lock. Only one migration (0 -> 1) is modeled; the peer accepts namespace
// subscriptions on connection 1, a namespace rejection on the new connection
// and the migration retry/timeout are left out. Range Filters are not modeled:
// a record whose filters the new server does not take is dropped instead of
// re-sent. The peer's answer to a request on connection 0 may arrive after the
// move and while migration holds the lock; `handleAnswer` waits for the lock as
// `read_carried().await` does.
//
// Switches:
// - FIX_MOVED_FAILURE_WITHDRAWS: when a request fails (e.g. on an old
//   connection after the session moved past it), remove its carried record
//   and, if no carried record of the same `(namespace, interest)` remains,
//   withdraw the namespace subscription on the live connections. The removal
//   and the decision are one action under the carried lock. Off leaves the
//   migrated subscription live and uncarried.
// - FIX_LATE_OK_CHECKS_RECORDS: a late SUBSCRIBE_NAMESPACE_OK removes its
//   request's record and is withdrawn only when no carried record remains,
//   as one step under `namespace_writes`. Off, it is withdrawn unchecked and
//   ends a subscription sent after the timeout.
// - FIX_SERIALIZED_WITHDRAW: a withdrawal's decision and its
//   UNSUBSCRIBE_NAMESPACE writes are one step, as `forget_and_withdraw` holds
//   `namespace_writes` from removing the records through the writes and
//   `subscribe` holds it from recording itself through its own write. Off,
//   the writes are a later action, so a `subscribe` recorded and sent after
//   the decision can be withdrawn by it.
// - WITHDRAW_ONLY_WHEN_MOVED: gate the withdraw on the session having moved
//   past the failing connection (off in the fix).
// - CHECK_REMAINING_BEFORE_WITHDRAW: with FIX_MOVED_FAILURE_WITHDRAWS on,
//   withdraw only when no other carried record remains (true in the fix).
//   Off models a naive withdraw that breaks another logical subscription
//   sharing the new connection's subscription.
// - MIGRATE_RESUBSCRIBES: `migrate` re-sends every carried namespace on the
//   new connection (true in the code). Off leaves the new connection without
//   the subscription.
// - FORGET_ON_FAILURE: a rejected/failed request removes its carried record
//   (true in the code).
// - UNSUBSCRIBE_CLEARS_CARRIED: `unsubscribe_namespace` removes the
//   namespace's carried records (true in the code).
//
// Check (from docs/architecture/moqt/models, Java 21+):
//   npx -y @informalsystems/quint@0.34.0 typecheck subscribe_namespace_carried.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main=subscribe_namespace_carried_tests subscribe_namespace_carried.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main=subscribe_namespace_carried_current --invariant=safety --max-samples=10000 --seed=1 subscribe_namespace_carried.qnt
//   ./check.sh subscribe_namespace_carried.qnt
// models: crates/moqt/src/modules/moqt/domains/subscriber/namespace.rs
module subscribe_namespace_carried {
  const FIX_MOVED_FAILURE_WITHDRAWS: bool
  const FIX_LATE_OK_CHECKS_RECORDS: bool
  const FIX_SERIALIZED_WITHDRAW: bool
  const CHECK_REMAINING_BEFORE_WITHDRAW: bool
  const WITHDRAW_ONLY_WHEN_MOVED: bool
  const MIGRATE_RESUBSCRIBES: bool
  const FORGET_ON_FAILURE: bool
  const UNSUBSCRIBE_CLEARS_CARRIED: bool

  pure val IDS = Set(0, 1)
  pure val CONNS = Set(0, 1)

  // An answer the peer has not sent yet, or the one its connection gave.
  type Answer = Pending | GotOk | GotErr | GotLost | GotTimeout

  type Req =
    | RIdle
    | RWaiting({ conn: int, answer: Answer })
    | ROk
    // Failed and decided to withdraw from these connections; not yet written.
    | RWithdrawing(Set[int])
    | RFailed
    | RUnsubscribed

  // An `unsubscribe` that decided to withdraw from these connections and has
  // not written yet.
  type Unsubscribing = UIdle | UDecided(Set[int])

  type Migration = MIdle | MLocked | MSent

  type State = {
    reqs: int -> Req,
    // `carried.namespaces` has this logical id's record.
    carried: int -> bool,
    // The peer's accepted namespace subscription on each connection.
    peerActive: int -> int,
    current: int,
    live: Set[int],
    migration: Migration,
    unsubscribing: Unsubscribing,
    // The connection a timed-out request's SUBSCRIBE_NAMESPACE_OK is still
    // to arrive on, or -1.
    lateOk: int -> int,
  }

  var s: State

  action init = s' = {
    reqs: IDS.mapBy(_ => RIdle),
    carried: IDS.mapBy(_ => false),
    peerActive: CONNS.mapBy(_ => 0),
    current: 0,
    live: Set(0),
    migration: MIdle,
    unsubscribing: UIdle,
    lateOk: IDS.mapBy(_ => -1),
  }

  pure def movedPast(st: State, conn: int): bool =
    st.current != conn

  // `subscribe_namespace_request` has sent its request and recorded itself
  // under the carried read lock; the caller awaits its answer.
  action subscribe(id) = all {
    IDS.contains(id),
    s.reqs.get(id) == RIdle,
    s.migration == MIdle,
    s' = {
      ...s,
      carried: s.carried.set(id, true),
      reqs: s.reqs.set(id, RWaiting({ conn: s.current, answer: Pending })),
    },
  }

  pure def waiting(st: State, id: int): bool =
    match st.reqs.get(id) {
    | RWaiting(_) => true
    | _ => false
    }

  pure def waitConn(st: State, id: int): int =
    match st.reqs.get(id) {
    | RWaiting(r) => r.conn
    | _ => -1
    }

  pure def waitAnswer(st: State, id: int): Answer =
    match st.reqs.get(id) {
    | RWaiting(r) => r.answer
    | _ => Pending
    }

  action peerOk(id) = all {
    IDS.contains(id),
    waiting(s, id),
    waitAnswer(s, id) == Pending,
    s.live.contains(waitConn(s, id)),
    s' = {
      ...s,
      reqs: s.reqs.set(id, RWaiting({ conn: waitConn(s, id), answer: GotOk })),
    },
  }

  action peerReject(id) = all {
    IDS.contains(id),
    waiting(s, id),
    waitAnswer(s, id) == Pending,
    s.live.contains(waitConn(s, id)),
    s' = {
      ...s,
      reqs: s.reqs.set(id, RWaiting({ conn: waitConn(s, id), answer: GotErr })),
    },
  }

  // The request times out although the peer accepted it: its
  // SUBSCRIBE_NAMESPACE_OK arrives late.
  action timeOut(id) = all {
    IDS.contains(id),
    waiting(s, id),
    waitAnswer(s, id) == Pending,
    s.live.contains(waitConn(s, id)),
    val conn = waitConn(s, id)
    s' = {
      ...s,
      reqs: s.reqs.set(id, RWaiting({ conn: conn, answer: GotTimeout })),
      peerActive: s.peerActive.set(conn, s.peerActive.get(conn) + 1),
      lateOk: s.lateOk.set(id, conn),
    },
  }

  // The connection closes: its peer subscription ends and every request
  // waiting for an answer on it becomes SessionClosed.
  action lose(conn) = all {
    CONNS.contains(conn),
    s.live.contains(conn),
    s' = {
      ...s,
      live: s.live.exclude(Set(conn)),
      peerActive: s.peerActive.set(conn, 0),
      reqs: IDS.fold(s.reqs, (m, id) =>
        match m.get(id) {
        | RWaiting(r) =>
            if (r.conn == conn and r.answer == Pending)
              m.set(id, RWaiting({ conn: r.conn, answer: GotLost }))
            else m
        | _ => m
        }),
    },
  }

  // The peer subscriptions left after UNSUBSCRIBE_NAMESPACE is written on
  // those of `conns` that are still live.
  pure def withdrawn(st: State, conns: Set[int]): int -> int =
    CONNS.mapBy(c =>
      if (conns.contains(c) and st.live.contains(c)) 0 else st.peerActive.get(c))

  pure def failedState(st: State, id: int, conn: int): State = {
    val carriedAfter = if (FORGET_ON_FAILURE) st.carried.set(id, false) else st.carried
    // Removing the record and checking whether another logical subscription
    // for the same `(namespace, interest)` still carries it are one action,
    // as they run under the carried lock.
    val remaining = IDS.exists(other => carriedAfter.get(other))
    val withdraw = (FIX_MOVED_FAILURE_WITHDRAWS) and
      (not(WITHDRAW_ONLY_WHEN_MOVED) or movedPast(st, conn)) and
      (not(CHECK_REMAINING_BEFORE_WITHDRAW) or not(remaining))
    if (withdraw and not(FIX_SERIALIZED_WITHDRAW))
      { ...st, reqs: st.reqs.set(id, RWithdrawing(st.live)), carried: carriedAfter }
    else
      {
        ...st,
        reqs: st.reqs.set(id, RFailed),
        carried: carriedAfter,
        peerActive: if (withdraw) withdrawn(st, st.live) else st.peerActive,
      }
  }

  pure def answerFinished(st: State, id: int): State =
    match st.reqs.get(id) {
    | RWaiting(r) =>
        match r.answer {
        | GotOk =>
            {
              ...st,
              reqs: st.reqs.set(id, ROk),
              peerActive: if (st.live.contains(r.conn))
                st.peerActive.set(r.conn, st.peerActive.get(r.conn) + 1)
              else st.peerActive,
            }
        | GotLost =>
            if (movedPast(st, r.conn))
              // `moved_after_loss` reports the request as successful: the
              // migration already re-sent it on the new connection.
              { ...st, reqs: st.reqs.set(id, ROk) }
            else failedState(st, id, r.conn)
        | _ => failedState(st, id, r.conn)
        }
    | _ => st
    }

  action handleAnswer(id) = all {
    IDS.contains(id),
    waiting(s, id),
    waitAnswer(s, id) != Pending,
    s.migration == MIdle,
    s' = answerFinished(s, id),
  }

  pure def withdrawingFrom(st: State, id: int): Set[int] =
    match st.reqs.get(id) {
    | RWithdrawing(conns) => conns
    | _ => Set()
    }

  pure def withdrawing(st: State, id: int): bool =
    match st.reqs.get(id) {
    | RWithdrawing(_) => true
    | _ => false
    }

  // FIX_SERIALIZED_WITHDRAW off: a failed request writes the withdrawal it
  // decided.
  action withdrawWrite(id) = all {
    IDS.contains(id),
    withdrawing(s, id),
    s' = {
      ...s,
      reqs: s.reqs.set(id, RFailed),
      peerActive: withdrawn(s, withdrawingFrom(s, id)),
    },
  }

  action unsubscribe = all {
    s.migration == MIdle,
    s.unsubscribing == UIdle,
    IDS.exists(id => s.reqs.get(id) == ROk),
    IDS.forall(id => match s.reqs.get(id) {
    | RWaiting(_) => false
    | _ => true
    }),
    s' = {
      ...s,
      carried: if (UNSUBSCRIBE_CLEARS_CARRIED) s.carried.keys().mapBy(_ => false) else s.carried,
      reqs: IDS.fold(s.reqs, (m, id) =>
        if (m.get(id) == ROk) m.set(id, RUnsubscribed) else m),
      peerActive: if (FIX_SERIALIZED_WITHDRAW) withdrawn(s, s.live) else s.peerActive,
      unsubscribing: if (FIX_SERIALIZED_WITHDRAW) UIdle else UDecided(s.live),
    },
  }

  pure def unsubscribingFrom(st: State): Set[int] =
    match st.unsubscribing {
    | UDecided(conns) => conns
    | UIdle => Set()
    }

  // FIX_SERIALIZED_WITHDRAW off: `unsubscribe` writes the withdrawal it
  // decided.
  action unsubscribeWrite = all {
    s.unsubscribing != UIdle,
    s' = {
      ...s,
      peerActive: withdrawn(s, unsubscribingFrom(s)),
      unsubscribing: UIdle,
    },
  }

  // A timed-out request's SUBSCRIBE_NAMESPACE_OK arrives and is withdrawn
  // on its connection; with FIX_LATE_OK_CHECKS_RECORDS under the carried
  // read lock.
  action lateOkArrives(id) = all {
    IDS.contains(id),
    s.lateOk.get(id) >= 0,
    not(FIX_LATE_OK_CHECKS_RECORDS) or s.migration == MIdle,
    val carriedAfter = if (FIX_LATE_OK_CHECKS_RECORDS) s.carried.set(id, false) else s.carried
    val withdraw = not(FIX_LATE_OK_CHECKS_RECORDS) or
      not(IDS.exists(other => carriedAfter.get(other)))
    s' = {
      ...s,
      carried: carriedAfter,
      lateOk: s.lateOk.set(id, -1),
      peerActive: if (withdraw) withdrawn(s, Set(s.lateOk.get(id))) else s.peerActive,
    },
  }

  action migrateLock = all {
    s.migration == MIdle,
    s.current == 0,
    s' = { ...s, migration: MLocked },
  }

  action migrateSubscribe = all {
    s.migration == MLocked,
    val anyCarried = IDS.exists(id => s.carried.get(id))
    s' = {
      ...s,
      migration: MSent,
      peerActive: if (MIGRATE_RESUBSCRIBES and anyCarried)
        s.peerActive.set(1, 1)
      else s.peerActive,
    },
  }

  action migrateFinish = all {
    s.migration == MSent,
    s' = { ...s, migration: MIdle, current: 1, live: s.live.union(Set(1)) },
  }

  action step = any {
    nondet id = IDS.oneOf()
    subscribe(id),
    nondet id = IDS.oneOf()
    peerOk(id),
    nondet id = IDS.oneOf()
    peerReject(id),
    nondet id = IDS.oneOf()
    timeOut(id),
    nondet id = IDS.oneOf()
    lateOkArrives(id),
    nondet conn = CONNS.oneOf()
    lose(conn),
    nondet id = IDS.oneOf()
    handleAnswer(id),
    nondet id = IDS.oneOf()
    withdrawWrite(id),
    unsubscribe,
    unsubscribeWrite,
    migrateLock,
    migrateSubscribe,
    migrateFinish,
  }

  pure def settled(st: State): bool =
    st.migration == MIdle and
    st.unsubscribing == UIdle and
    IDS.forall(id => match st.reqs.get(id) {
    | RWaiting(_) => false
    | RWithdrawing(_) => false
    | _ => true
    })

  pure def carriedAny(st: State): bool =
    IDS.exists(id => st.carried.get(id))

  // At rest, the current connection holds the namespace subscription exactly
  // while a carried record asks for it. A failed request on an old
  // connection must not leave the migrated subscription behind.
  val currentMatchesCarried: bool =
    not(settled(s) and s.live.contains(s.current)) or
    ((s.peerActive.get(s.current) > 0) == carriedAny(s))

  // A logical subscription that returned Ok (and was not unsubscribed) has
  // its carried record; a failed, idle or unsubscribed one does not.
  val statusMatchesCarried: bool =
    not(settled(s)) or
    IDS.forall(id => match s.reqs.get(id) {
    | ROk => s.carried.get(id)
    | RFailed => not(s.carried.get(id))
    | RUnsubscribed => not(s.carried.get(id))
    | RIdle => not(s.carried.get(id))
    | RWaiting(_) => true
    | RWithdrawing(_) => true
    })

  val safety: bool = and {
    currentMatchesCarried,
    statusMatchesCarried,
  }
}

// expect: ok
module subscribe_namespace_carried_current {
  import subscribe_namespace_carried(
    FIX_MOVED_FAILURE_WITHDRAWS = true,
    FIX_LATE_OK_CHECKS_RECORDS = true,
    FIX_SERIALIZED_WITHDRAW = true,
    CHECK_REMAINING_BEFORE_WITHDRAW = true,
    WITHDRAW_ONLY_WHEN_MOVED = false,
    MIGRATE_RESUBSCRIBES = true,
    FORGET_ON_FAILURE = true,
    UNSUBSCRIBE_CLEARS_CARRIED = true,
  ).*
}

// expect: violation
// Negative control: a withdrawal writes its UNSUBSCRIBE_NAMESPACE after the
// decision as a separate step, so it ends a subscription recorded and sent
// in between.
module subscribe_namespace_carried_without_serialized_withdraw {
  import subscribe_namespace_carried(
    FIX_MOVED_FAILURE_WITHDRAWS = true,
    FIX_LATE_OK_CHECKS_RECORDS = true,
    FIX_SERIALIZED_WITHDRAW = false,
    CHECK_REMAINING_BEFORE_WITHDRAW = true,
    WITHDRAW_ONLY_WHEN_MOVED = false,
    MIGRATE_RESUBSCRIBES = true,
    FORGET_ON_FAILURE = true,
    UNSUBSCRIBE_CLEARS_CARRIED = true,
  ).*
}

// expect: violation
// Negative control: a late SUBSCRIBE_NAMESPACE_OK is withdrawn without
// checking the records, so it ends a subscription sent after its timeout.
module subscribe_namespace_carried_without_late_ok_check {
  import subscribe_namespace_carried(
    FIX_MOVED_FAILURE_WITHDRAWS = true,
    FIX_LATE_OK_CHECKS_RECORDS = false,
    FIX_SERIALIZED_WITHDRAW = true,
    CHECK_REMAINING_BEFORE_WITHDRAW = true,
    WITHDRAW_ONLY_WHEN_MOVED = false,
    MIGRATE_RESUBSCRIBES = true,
    FORGET_ON_FAILURE = true,
    UNSUBSCRIBE_CLEARS_CARRIED = true,
  ).*
}

// expect: violation
// Negative control: a failed request drops its carried record but leaves the
// migrated subscription live.
module subscribe_namespace_carried_without_failure_withdraws {
  import subscribe_namespace_carried(
    FIX_MOVED_FAILURE_WITHDRAWS = false,
    FIX_LATE_OK_CHECKS_RECORDS = true,
    FIX_SERIALIZED_WITHDRAW = true,
    CHECK_REMAINING_BEFORE_WITHDRAW = true,
    WITHDRAW_ONLY_WHEN_MOVED = false,
    MIGRATE_RESUBSCRIBES = true,
    FORGET_ON_FAILURE = true,
    UNSUBSCRIBE_CLEARS_CARRIED = true,
  ).*
}

// expect: violation
// Negative control: only a failure on a connection the session moved past
// withdraws, so the last record failing on the current connection leaves the
// migrated subscription live.
module subscribe_namespace_carried_withdraw_only_when_moved {
  import subscribe_namespace_carried(
    FIX_MOVED_FAILURE_WITHDRAWS = true,
    FIX_LATE_OK_CHECKS_RECORDS = true,
    FIX_SERIALIZED_WITHDRAW = true,
    CHECK_REMAINING_BEFORE_WITHDRAW = true,
    WITHDRAW_ONLY_WHEN_MOVED = true,
    MIGRATE_RESUBSCRIBES = true,
    FORGET_ON_FAILURE = true,
    UNSUBSCRIBE_CLEARS_CARRIED = true,
  ).*
}

// expect: violation
// Negative control: a moved request's failure withdraws the new
// connection's subscription even while another logical subscription for the
// same namespace and interest still carries it.
module subscribe_namespace_carried_without_check_remaining {
  import subscribe_namespace_carried(
    FIX_MOVED_FAILURE_WITHDRAWS = true,
    FIX_LATE_OK_CHECKS_RECORDS = true,
    FIX_SERIALIZED_WITHDRAW = true,
    CHECK_REMAINING_BEFORE_WITHDRAW = false,
    WITHDRAW_ONLY_WHEN_MOVED = false,
    MIGRATE_RESUBSCRIBES = true,
    FORGET_ON_FAILURE = true,
    UNSUBSCRIBE_CLEARS_CARRIED = true,
  ).*
}

// expect: violation
// Negative control: migration does not re-send carried namespaces.
module subscribe_namespace_carried_without_migrate_resubscribes {
  import subscribe_namespace_carried(
    FIX_MOVED_FAILURE_WITHDRAWS = true,
    FIX_LATE_OK_CHECKS_RECORDS = true,
    FIX_SERIALIZED_WITHDRAW = true,
    CHECK_REMAINING_BEFORE_WITHDRAW = true,
    WITHDRAW_ONLY_WHEN_MOVED = false,
    MIGRATE_RESUBSCRIBES = false,
    FORGET_ON_FAILURE = true,
    UNSUBSCRIBE_CLEARS_CARRIED = true,
  ).*
}

// expect: violation
// Negative control: a failed request leaves its carried record behind.
module subscribe_namespace_carried_without_forget_on_failure {
  import subscribe_namespace_carried(
    FIX_MOVED_FAILURE_WITHDRAWS = true,
    FIX_LATE_OK_CHECKS_RECORDS = true,
    FIX_SERIALIZED_WITHDRAW = true,
    CHECK_REMAINING_BEFORE_WITHDRAW = true,
    WITHDRAW_ONLY_WHEN_MOVED = false,
    MIGRATE_RESUBSCRIBES = true,
    FORGET_ON_FAILURE = false,
    UNSUBSCRIBE_CLEARS_CARRIED = true,
  ).*
}

// expect: violation
// Negative control: unsubscribing leaves the namespace's carried record.
module subscribe_namespace_carried_without_unsubscribe_clears {
  import subscribe_namespace_carried(
    FIX_MOVED_FAILURE_WITHDRAWS = true,
    FIX_LATE_OK_CHECKS_RECORDS = true,
    FIX_SERIALIZED_WITHDRAW = true,
    CHECK_REMAINING_BEFORE_WITHDRAW = true,
    WITHDRAW_ONLY_WHEN_MOVED = false,
    MIGRATE_RESUBSCRIBES = true,
    FORGET_ON_FAILURE = true,
    UNSUBSCRIBE_CLEARS_CARRIED = false,
  ).*
}

module subscribe_namespace_carried_tests {
  import subscribe_namespace_carried(
    FIX_MOVED_FAILURE_WITHDRAWS = true,
    FIX_LATE_OK_CHECKS_RECORDS = true,
    FIX_SERIALIZED_WITHDRAW = true,
    CHECK_REMAINING_BEFORE_WITHDRAW = true,
    WITHDRAW_ONLY_WHEN_MOVED = false,
    MIGRATE_RESUBSCRIBES = true,
    FORGET_ON_FAILURE = true,
    UNSUBSCRIBE_CLEARS_CARRIED = true,
  ).*

  action check(p) = all { assert(p), s' = s }

  // A request answered Ok is carried and active on its connection.
  run acceptedIsCarriedTest = init
    .then(subscribe(0))
    .then(peerOk(0))
    .then(handleAnswer(0))
    .then(check(s.reqs.get(0) == ROk and s.carried.get(0) and
                s.peerActive.get(0) == 1 and safety))

  // A rejection on the current connection is removed; nothing is left.
  run currentRejectionRemovesTest = init
    .then(subscribe(0))
    .then(peerReject(0))
    .then(handleAnswer(0))
    .then(check(s.reqs.get(0) == RFailed and not(s.carried.get(0)) and
                s.peerActive.get(0) == 0 and safety))

  // The old peer's rejection after the migration withdraws the new
  // connection's subscription and removes the carried record.
  run movedRejectionWithdrawsTest = init
    .then(subscribe(0))
    .then(migrateLock)
    .then(migrateSubscribe)
    .then(peerReject(0))
    .then(migrateFinish)
    .then(check(s.reqs.get(0) == RWaiting({ conn: 0, answer: GotErr }) and
                s.peerActive.get(1) == 1 and safety))
    .then(handleAnswer(0))
    .then(check(s.reqs.get(0) == RFailed and not(s.carried.get(0)) and
                s.peerActive.get(1) == 0 and safety))

  // Two logical subscriptions for the same namespace and interest share the
  // migrated subscription: one failure after the move leaves the other one
  // carried and the new connection subscribed.
  run movedRejectionKeepsSharedCarriedTest = init
    .then(subscribe(0))
    .then(subscribe(1))
    .then(migrateLock)
    .then(migrateSubscribe)
    .then(migrateFinish)
    .then(peerReject(0))
    .then(handleAnswer(0))
    .then(check(s.reqs.get(0) == RFailed and not(s.carried.get(0)) and
                s.carried.get(1) and s.peerActive.get(1) == 1))
    .then(peerOk(1))
    .then(handleAnswer(1))
    .then(check(s.reqs.get(1) == ROk and s.carried.get(1) and
                s.peerActive.get(1) == 1 and safety))

  // Once the last logical subscription for the namespace and interest fails
  // after the move, the new connection's subscription is withdrawn.
  run movedRejectionWithdrawsLastCarriedTest = init
    .then(subscribe(0))
    .then(subscribe(1))
    .then(migrateLock)
    .then(migrateSubscribe)
    .then(peerReject(0))
    .then(peerReject(1))
    .then(migrateFinish)
    .then(handleAnswer(0))
    .then(check(s.reqs.get(0) == RFailed and not(s.carried.get(0)) and
                s.carried.get(1) and s.peerActive.get(1) == 1))
    .then(handleAnswer(1))
    .then(check(s.reqs.get(1) == RFailed and not(s.carried.get(1)) and
                s.peerActive.get(1) == 0 and safety))

  // After an old connection's failure kept the new subscription for a
  // remaining carried record, failing the last record on the current
  // connection withdraws the new connection's subscription too.
  run currentFailureAfterMovedFailureWithdrawsTest = init
    .then(subscribe(0))
    .then(migrateLock)
    .then(migrateSubscribe)
    .then(peerReject(0))
    .then(migrateFinish)
    .then(subscribe(1))
    .then(handleAnswer(0))
    .then(check(s.reqs.get(0) == RFailed and not(s.carried.get(0)) and
                s.carried.get(1) and s.peerActive.get(1) == 1))
    .then(peerReject(1))
    .then(handleAnswer(1))
    .then(check(s.reqs.get(1) == RFailed and not(s.carried.get(1)) and
                s.peerActive.get(1) == 0 and safety))

  // A lost connection after the move reports the re-subscribed request as
  // successful and keeps it carried.
  run movedLossKeepsCarriedTest = init
    .then(subscribe(0))
    .then(migrateLock)
    .then(migrateSubscribe)
    .then(lose(0))
    .then(migrateFinish)
    .then(handleAnswer(0))
    .then(check(s.reqs.get(0) == ROk and s.carried.get(0) and
                s.peerActive.get(1) == 1 and s.live == Set(1) and safety))

  // Unsubscribing clears the records and the live subscriptions.
  run unsubscribeClearsTest = init
    .then(subscribe(0))
    .then(peerOk(0))
    .then(handleAnswer(0))
    .then(migrateLock)
    .then(migrateSubscribe)
    .then(migrateFinish)
    .then(unsubscribe)
    .then(check(s.reqs.get(0) == RUnsubscribed and not(s.carried.get(0)) and
                s.peerActive.get(0) == 0 and s.peerActive.get(1) == 0 and safety))

  // A migration with nothing carried does not subscribe on the new
  // connection.
  run emptyMigrationTest = init
    .then(migrateLock)
    .then(migrateSubscribe)
    .then(migrateFinish)
    .then(check(s.current == 1 and s.peerActive.get(1) == 0 and
                not(carriedAny(s)) and safety))

  // A subscription sent after a rejection decided to withdraw the prefix
  // follows that withdrawal's write and stays.
  run subscribeAfterWithdrawalStaysTest = init
    .then(subscribe(0))
    .then(peerReject(0))
    .then(handleAnswer(0))
    .then(subscribe(1))
    .then(peerOk(1))
    .then(handleAnswer(1))
    .then(check(s.carried.get(1) and s.peerActive.get(0) == 1 and safety))

  // A timed-out request's late OK, arriving after another subscription for
  // the prefix was accepted, leaves that subscription.
  run lateOkKeepsNewSubscriptionTest = init
    .then(subscribe(0))
    .then(timeOut(0))
    .then(handleAnswer(0))
    .then(check(s.reqs.get(0) == RFailed and s.peerActive.get(0) == 0 and safety))
    .then(subscribe(1))
    .then(peerOk(1))
    .then(handleAnswer(1))
    .then(lateOkArrives(0))
    .then(check(s.carried.get(1) and s.peerActive.get(0) == 1 and safety))

  // With no other record, the late OK is withdrawn.
  run lateOkAloneIsWithdrawnTest = init
    .then(subscribe(0))
    .then(timeOut(0))
    .then(lateOkArrives(0))
    .then(check(not(s.carried.get(0)) and s.peerActive.get(0) == 0))
    .then(handleAnswer(0))
    .then(check(s.reqs.get(0) == RFailed and s.peerActive.get(0) == 0 and safety))
}

module subscribe_namespace_carried_without_late_ok_check_tests {
  import subscribe_namespace_carried(
    FIX_MOVED_FAILURE_WITHDRAWS = true,
    FIX_LATE_OK_CHECKS_RECORDS = false,
    FIX_SERIALIZED_WITHDRAW = true,
    CHECK_REMAINING_BEFORE_WITHDRAW = true,
    WITHDRAW_ONLY_WHEN_MOVED = false,
    MIGRATE_RESUBSCRIBES = true,
    FORGET_ON_FAILURE = true,
    UNSUBSCRIBE_CLEARS_CARRIED = true,
  ).*

  action check(p) = all { assert(p), s' = s }

  // The unchecked late OK ends the subscription sent after the timeout
  // while its record stays.
  run lateOkEndsNewSubscriptionTest = init
    .then(subscribe(0))
    .then(timeOut(0))
    .then(handleAnswer(0))
    .then(subscribe(1))
    .then(peerOk(1))
    .then(handleAnswer(1))
    .then(lateOkArrives(0))
    .then(check(s.carried.get(1) and s.peerActive.get(0) == 0 and not(safety)))
}

module subscribe_namespace_carried_without_serialized_withdraw_tests {
  import subscribe_namespace_carried(
    FIX_MOVED_FAILURE_WITHDRAWS = true,
    FIX_LATE_OK_CHECKS_RECORDS = true,
    FIX_SERIALIZED_WITHDRAW = false,
    CHECK_REMAINING_BEFORE_WITHDRAW = true,
    WITHDRAW_ONLY_WHEN_MOVED = false,
    MIGRATE_RESUBSCRIBES = true,
    FORGET_ON_FAILURE = true,
    UNSUBSCRIBE_CLEARS_CARRIED = true,
  ).*

  action check(p) = all { assert(p), s' = s }

  // The rejection's withdrawal, written after another subscription for the
  // prefix was sent and accepted, ends it while its record stays.
  run lateWithdrawalEndsNewSubscriptionTest = init
    .then(subscribe(0))
    .then(peerReject(0))
    .then(handleAnswer(0))
    .then(subscribe(1))
    .then(peerOk(1))
    .then(handleAnswer(1))
    .then(withdrawWrite(0))
    .then(check(s.carried.get(1) and s.peerActive.get(0) == 0 and not(safety)))

  // The same for an `unsubscribe` written after a new subscription.
  run lateUnsubscribeEndsNewSubscriptionTest = init
    .then(subscribe(0))
    .then(peerOk(0))
    .then(handleAnswer(0))
    .then(unsubscribe)
    .then(subscribe(1))
    .then(peerOk(1))
    .then(handleAnswer(1))
    .then(unsubscribeWrite)
    .then(check(s.carried.get(1) and s.peerActive.get(0) == 0 and not(safety)))
}

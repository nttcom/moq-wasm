// A model of a subscriber's Forward / SUBSCRIBE_UPDATE state and the carried
// option on one subscription.
//
// The subscription's effective update state is `Original(initial)` before any
// update and `Updated(option)` from `last_update` after one. One action is one
// stretch of a task between two awaits, or one lock hold:
// - `computeForward` / `computePriority` / `computeEndGroup`: `repeated_update`
//   reads the effective state into a caller slot, before `setLastUpdate`.
//   With `FIX_SERIALIZED_UPDATES` on, a caller slot that starts while another
//   update holds `last_update` parks in `SWaiting(request)` and computes when
//   the lock is released; off, it computes at once from the stale state.
// - `setLastUpdate`: `read_carried().await` (waits while a migration holds or
//   waits for the carried write lock), then `last_update().set(option)`.
// - `acquireCarried`: updates the carried option and snapshots open
//   connections.
// - `sendOne`: one connection's SUBSCRIBE_UPDATE write; the read guard is held
//   until the last connection is sent.
// - `migrateBegin` / `migrateAcquire` / `migrateRead` / `migrateResubscribe` /
//   `migrateFinish`: `migrate()` waits for the carried write lock, reads the
//   carried subscriptions, subscribes the new connection `b` from that
//   snapshot, and releases the lock. A migration waits for readers (writers
//   sending).
// - `unsubscribe`: removes the carried record on an idle subscription.
//
// `subscriber_forward_update_current` serializes whole updates
// (`FIX_SERIALIZED_UPDATES`, the per-subscription `last_update` mutex).
// Without it (`subscriber_forward_update_without_serialized_updates`), two
// updates can leave `last_update`, the carried option, and the last update
// written on each connection disagreeing; a later update then repeats fields
// the peer did not last receive. Turning off the carried-filter guard
// (`end_group > 0`) fails `carriedFilterConsistent`.
//
// Simplification: the original start location is the constant 0 in
// `INITIAL_OPTION`, while Rust derives it from `content_exists().largest()`.
// Limits: at most MAX_UPDATES computed options and two caller slots; one
// migration creates connection `b`; answer waits, connection loss, failed
// writes, NEW_GROUP_REQUEST and unsubscribe racing an in-flight update are not
// modeled, nor is the wait for the update credit, which holds no lock and comes
// before `read_carried`.
//
// From docs/architecture/moqt/models (Java 21+ for TLC):
//   npx -y @informalsystems/quint@0.34.0 typecheck subscriber_forward_update.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main subscriber_forward_update_tests subscriber_forward_update.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main subscriber_forward_update_current --invariant=safety --max-samples=10000 --seed=1 subscriber_forward_update.qnt
//   ./check.sh subscriber_forward_update.qnt
module subscriber_forward_update {
  const FIX_SERIALIZED_UPDATES: bool
  const CHECK_CARRIED_FILTER: bool

  pure val CALLERS = Set(0, 1)
  pure val MAX_UPDATES = 3

  type Last = NoUpdate | LastUpdate(Opt)

  type Opt = {
    forward: bool,
    priority: int,
    start: int,
    endGroup: int,
  }

  type Config = {
    forward: bool,
    priority: int,
    endGroup: int,
  }

  type Stage =
    | NeedCarried
    | Sending(Set[str])

  type Request =
    | RForward(bool)
    | RPriority(int)
    | REndGroup(int)

  type Slot =
    | SIdle
    | SWaiting(Request)
    | SComputed(Opt)
    | SWriter({ opt: Opt, stage: Stage })

  type Migration = MIdle | MWaiting | MHolding | MRead

  type Carried = {
    present: bool,
    forward: bool,
    priority: int,
    filterEnd: int,
    filterStart: int,
  }

  type State = {
    lastUpdate: Last,
    slots: int -> Slot,
    updatesStarted: int,
    migration: Migration,
    carriedSnapshot: Carried,
    conns: Set[str],
    connConfig: str -> Config,
    connCarriedStart: str -> int,
    wireLog: str -> List[Opt],
    carried: Carried,
    subscriptionEnded: bool,
  }

  var s: State

  pure val INITIAL_OPTION: Opt = {
    forward: true,
    priority: 0,
    start: 0,
    endGroup: 0,
  }

  pure val INITIAL_CARRIED: Carried = {
    present: true,
    forward: true,
    priority: 0,
    filterEnd: 0,
    filterStart: 0,
  }

  pure def configOf(o: Opt): Config = {
    forward: o.forward,
    priority: o.priority,
    endGroup: o.endGroup,
  }

  pure def carriedConfig(c: Carried): Config = {
    forward: c.forward,
    priority: c.priority,
    endGroup: c.filterEnd,
  }

  pure def effectiveOpt(st: State): Opt =
    match st.lastUpdate {
      | NoUpdate => INITIAL_OPTION
      | LastUpdate(o) => o
    }

  pure def desiredConfig(st: State): Config =
    configOf(effectiveOpt(st))

  pure def slotIdle(sl: Slot): bool =
    match sl {
      | SIdle => true
      | _ => false
    }

  pure def slotHoldsLock(sl: Slot): bool =
    match sl {
      | SIdle => false
      | SWaiting(_) => false
      | _ => true
    }

  pure def holdsLock(st: State): bool =
    CALLERS.exists(c => slotHoldsLock(st.slots.get(c)))

  pure def isWaiting(sl: Slot): bool =
    match sl {
      | SWaiting(_) => true
      | _ => false
    }

  pure def anyWaiting(st: State): bool =
    CALLERS.exists(c => isWaiting(st.slots.get(c)))

  pure def applyRequest(base: Opt, req: Request): Opt =
    match req {
      | RForward(fwd) => { ...base, forward: fwd }
      | RPriority(p) => { ...base, priority: p }
      | REndGroup(g) => { ...base, endGroup: g }
    }

  pure def waitingRequest(sl: Slot): Request =
    match sl {
      | SWaiting(req) => req
      | _ => RForward(true)
    }

  // When the holder releases `last_update`, the parked caller acquires it and
  // computes from the effective state the holder left.
  // `live_connections` visits the current connection before the previous one:
  // `a` alone before migration, then `b` before `a`.
  pure def nextConn(remaining: Set[str]): str =
    if (remaining.contains("b")) "b" else "a"

  pure def promoteOne(st: State): State =
    if (holdsLock(st)) st
    else if (isWaiting(st.slots.get(0))) {
      val opt = applyRequest(effectiveOpt(st), waitingRequest(st.slots.get(0)))
      { ...st, slots: st.slots.set(0, SComputed(opt)) }
    } else if (isWaiting(st.slots.get(1))) {
      val opt = applyRequest(effectiveOpt(st), waitingRequest(st.slots.get(1)))
      { ...st, slots: st.slots.set(1, SComputed(opt)) }
    } else st

  pure def stageHoldsRead(stage: Stage): bool =
    match stage {
      | Sending(_) => true
      | NeedCarried => true
    }

  pure def slotHoldsRead(sl: Slot): bool =
    match sl {
      | SWriter(w) => stageHoldsRead(w.stage)
      | _ => false
    }

  pure def allSlotsIdle(st: State): bool =
    CALLERS.forall(c => slotIdle(st.slots.get(c)))

  pure def noReader(st: State): bool =
    CALLERS.forall(c => not(slotHoldsRead(st.slots.get(c))))

  pure def updatedCarried(c: Carried, opt: Opt): Carried = {
    ...c,
    forward: opt.forward,
    priority: opt.priority,
    filterEnd:
      if ((CHECK_CARRIED_FILTER) and opt.endGroup > 0)
        opt.endGroup
      else c.filterEnd,
    filterStart:
      if ((CHECK_CARRIED_FILTER) and opt.endGroup > 0)
        opt.start
      else c.filterStart,
  }

  action init = s' = {
    lastUpdate: NoUpdate,
    slots: CALLERS.mapBy(_ => SIdle),
    updatesStarted: 0,
    migration: MIdle,
    carriedSnapshot: INITIAL_CARRIED,
    conns: Set("a"),
    connConfig: Set("a", "b").mapBy(_ => configOf(INITIAL_OPTION)),
    connCarriedStart: Set("a", "b").mapBy(c => if (c == "b") 1 else 0),
    wireLog: Set("a", "b").mapBy(_ => List()),
    carried: INITIAL_CARRIED,
    subscriptionEnded: false,
  }

  action computeForward(c, fwd) = {
    val req = RForward(fwd)
    all {
      s.slots.get(c) == SIdle,
      s.updatesStarted < MAX_UPDATES,
      if (FIX_SERIALIZED_UPDATES and (holdsLock(s) or anyWaiting(s)))
        s' = {
          ...s,
          slots: s.slots.set(c, SWaiting(req)),
          updatesStarted: s.updatesStarted + 1,
        }
      else
        s' = {
          ...s,
          slots: s.slots.set(c, SComputed(applyRequest(effectiveOpt(s), req))),
          updatesStarted: s.updatesStarted + 1,
        },
    }
  }

  action computePriority(c, p) = {
    val req = RPriority(p)
    all {
      s.slots.get(c) == SIdle,
      s.updatesStarted < MAX_UPDATES,
      if (FIX_SERIALIZED_UPDATES and (holdsLock(s) or anyWaiting(s)))
        s' = {
          ...s,
          slots: s.slots.set(c, SWaiting(req)),
          updatesStarted: s.updatesStarted + 1,
        }
      else
        s' = {
          ...s,
          slots: s.slots.set(c, SComputed(applyRequest(effectiveOpt(s), req))),
          updatesStarted: s.updatesStarted + 1,
        },
    }
  }

  action computeEndGroup(c, g) = {
    val req = REndGroup(g)
    all {
      s.slots.get(c) == SIdle,
      s.updatesStarted < MAX_UPDATES,
      if (FIX_SERIALIZED_UPDATES and (holdsLock(s) or anyWaiting(s)))
        s' = {
          ...s,
          slots: s.slots.set(c, SWaiting(req)),
          updatesStarted: s.updatesStarted + 1,
        }
      else
        s' = {
          ...s,
          slots: s.slots.set(c, SComputed(applyRequest(effectiveOpt(s), req))),
          updatesStarted: s.updatesStarted + 1,
        },
    }
  }

  // Blocked while a migration holds or waits for the carried write lock; the
  // read guard is kept until the last send.
  action setLastUpdate(c) = all {
    s.migration == MIdle,
    match s.slots.get(c) {
      | SComputed(opt) =>
        all {
          s' = {
            ...s,
            lastUpdate: LastUpdate(opt),
            slots: s.slots.set(c, SWriter({ opt: opt, stage: NeedCarried })),
          }
        }
      | _ => all { false, s' = s }
    },
  }

  action acquireCarried(c) = all {
    match s.slots.get(c) {
      | SWriter(w) =>
        match w.stage {
          | NeedCarried =>
            all {
              val b = {
                ...s,
                carried: if (s.carried.present)
                  updatedCarried(s.carried, w.opt)
                else s.carried,
              }
              val remaining = if (s.subscriptionEnded) Set() else s.conns
              s' = if (remaining == Set())
                promoteOne({ ...b, slots: b.slots.set(c, SIdle) })
              else
                { ...b,
                  slots: b.slots.set(c, SWriter({
                    opt: w.opt,
                    stage: Sending(remaining),
                  })) }
            }
          | _ => all { false, s' = s }
        }
      | _ => all { false, s' = s }
    },
  }

  // One connection's send in the snapshot; clears the read guard when done.
  action sendOne(c, conn) = all {
    match s.slots.get(c) {
      | SWriter(w) =>
        match w.stage {
          | Sending(remaining) =>
            all {
              remaining.contains(conn),
              conn == nextConn(remaining),
              val carriedStart = s.connCarriedStart.get(conn)
              val sentOpt = {
                ...w.opt,
                start: if (w.opt.start > carriedStart) w.opt.start else carriedStart,
              }
              s' = promoteOne({
                ...s,
                connConfig: s.connConfig.set(conn, configOf(w.opt)),
                wireLog: s.wireLog.set(conn, s.wireLog.get(conn).append(sentOpt)),
                slots: if (remaining == Set(conn))
                  s.slots.set(c, SIdle)
                else
                  s.slots.set(c, SWriter({
                    opt: w.opt,
                    stage: Sending(remaining.exclude(Set(conn))),
                  }))
              })
            }
          | _ => all { false, s' = s }
        }
      | _ => all { false, s' = s }
    },
  }

  // `migrate()` waits for the carried write lock.
  action migrateBegin = all {
    s.migration == MIdle,
    s.carried.present,
    not(s.conns.contains("b")),
    s' = { ...s, migration: MWaiting },
  }

  action migrateAcquire = all {
    s.migration == MWaiting,
    noReader(s),
    s' = { ...s, migration: MHolding },
  }

  // `migrate()` reads the carried subscriptions while holding the write lock.
  action migrateRead = all {
    s.migration == MHolding,
    s.carried.present,
    s' = { ...s, migration: MRead, carriedSnapshot: s.carried },
  }

  // `carry_subscription` subscribes connection `b` from the snapshot.
  action migrateResubscribe = all {
    s.migration == MRead,
    s.carriedSnapshot.present,
    not(s.conns.contains("b")),
    s' = {
      ...s,
      conns: s.conns.union(Set("b")),
      connConfig: s.connConfig.set("b", carriedConfig(s.carriedSnapshot)),
    },
  }

  action migrateFinish = all {
    s.migration == MRead,
    s.conns.contains("b"),
    s' = { ...s, migration: MIdle },
  }

  // `Subscriber::unsubscribe` on an idle subscription: removes the carried
  // record and ends it on the connections.
  action unsubscribe = all {
    s.migration == MIdle,
    allSlotsIdle(s),
    not(s.subscriptionEnded),
    s' = {
      ...s,
      subscriptionEnded: true,
      carried: { ...s.carried, present: false },
    },
  }

  action step = any {
    nondet c = oneOf(CALLERS)
    nondet fwd = oneOf(Set(true, false))
    computeForward(c, fwd),
    nondet c = oneOf(CALLERS)
    nondet p = oneOf(Set(0, 1))
    computePriority(c, p),
    nondet c = oneOf(CALLERS)
    nondet g = oneOf(Set(2))
    computeEndGroup(c, g),
    nondet c = oneOf(CALLERS)
    setLastUpdate(c),
    nondet c = oneOf(CALLERS)
    acquireCarried(c),
    nondet c = oneOf(CALLERS)
    nondet conn = oneOf(s.conns)
    sendOne(c, conn),
    migrateBegin,
    migrateAcquire,
    migrateRead,
    migrateResubscribe,
    migrateFinish,
    unsubscribe,
  }

  // `step` for the model-based test: starting updates is frequent so a
  // second caller parks on `last_update` while the first is in flight, and
  // ending the subscription stays rare.
  action traceStep = any {
    nondet c = oneOf(CALLERS)
    nondet fwd = oneOf(Set(true, false))
    computeForward(c, fwd),
    nondet c = oneOf(CALLERS)
    nondet fwd = oneOf(Set(true, false))
    computeForward(c, fwd),
    nondet c = oneOf(CALLERS)
    nondet fwd = oneOf(Set(true, false))
    computeForward(c, fwd),
    nondet c = oneOf(CALLERS)
    nondet p = oneOf(Set(0, 1))
    computePriority(c, p),
    nondet c = oneOf(CALLERS)
    nondet p = oneOf(Set(0, 1))
    computePriority(c, p),
    nondet c = oneOf(CALLERS)
    nondet p = oneOf(Set(0, 1))
    computePriority(c, p),
    nondet c = oneOf(CALLERS)
    nondet g = oneOf(Set(2))
    computeEndGroup(c, g),
    nondet c = oneOf(CALLERS)
    nondet g = oneOf(Set(2))
    computeEndGroup(c, g),
    nondet c = oneOf(CALLERS)
    nondet g = oneOf(Set(2))
    computeEndGroup(c, g),
    nondet c = oneOf(CALLERS)
    setLastUpdate(c),
    nondet c = oneOf(CALLERS)
    setLastUpdate(c),
    nondet c = oneOf(CALLERS)
    acquireCarried(c),
    nondet c = oneOf(CALLERS)
    acquireCarried(c),
    nondet c = oneOf(CALLERS)
    nondet conn = oneOf(s.conns)
    sendOne(c, conn),
    nondet c = oneOf(CALLERS)
    nondet conn = oneOf(s.conns)
    sendOne(c, conn),
    nondet c = oneOf(CALLERS)
    nondet conn = oneOf(s.conns)
    sendOne(c, conn),
    migrateBegin,
    migrateAcquire,
    migrateRead,
    migrateResubscribe,
    migrateFinish,
    unsubscribe,
  }

  // Independent observable assertions.

  val quiescent: bool =
    allSlotsIdle(s) and s.migration == MIdle

  // At rest, the carried option's forward/priority match the effective
  // subscription state (the last set update, or original).
  val carriedMatchesEffective: bool =
    not(quiescent) or
    not(s.carried.present) or
    (s.carried.forward == desiredConfig(s).forward and
      s.carried.priority == desiredConfig(s).priority)

  // At rest, every open connection last received the effective configuration
  // (its SUBSCRIBE for a new connection, or its last update).
  val connectionsMatchEffective: bool =
    not(quiescent) or s.subscriptionEnded or
    s.conns.forall(c => s.connConfig.get(c) == desiredConfig(s))

  // Follows `end_group > 0` updates: at rest the carried filter's end matches
  // the effective end group and an open subscription leaves no stale range.
  val carriedFilterConsistent: bool =
    not(quiescent) or not(s.carried.present) or
    s.carried.filterEnd == desiredConfig(s).endGroup

  // Updates sent on a connection started at or after that connection's
  // carried start location (write_repeat's `start_on`).
  val startsRaisedByCarriedStart: bool =
    s.conns.forall(c =>
      s.wireLog.get(c).indices().forall(i =>
        s.wireLog.get(c)[i].start >= s.connCarriedStart.get(c)))

  // Unsubscribing removes the carried record and it is never reinserted by
  // later updates.
  val unsubscribeClearsCarried: bool =
    not(s.subscriptionEnded) or not(s.carried.present)

  // At most MAX_UPDATES updates, bounded log entries, and a writer's
  // remaining connections are always a subset of the open connections.
  val updateBounds: bool =
    s.updatesStarted <= MAX_UPDATES and
    CALLERS.forall(c => match s.slots.get(c) {
      | SWriter(w) => match w.stage {
        | Sending(rem) => rem.subseteq(s.conns)
        | _ => true
      }
      | _ => true
    }) and
    s.conns.forall(c => s.wireLog.get(c).length() <= s.updatesStarted)

  // A parked caller waits only while another slot holds the lock.
  val waitingOnlyWhileLockHeld: bool =
    not(anyWaiting(s)) or holdsLock(s)

  // A migration holds the carried write lock only while no writer holds the
  // read guard.
  val migrationExcludesReaders: bool =
    (s.migration != MHolding and s.migration != MRead) or noReader(s)

  val safety: bool = and {
    carriedMatchesEffective,
    connectionsMatchEffective,
    carriedFilterConsistent,
    startsRaisedByCarriedStart,
    unsubscribeClearsCarried,
    updateBounds,
    waitingOnlyWhileLockHeld,
    migrationExcludesReaders,
  }
}

// expect: ok
// mbt: modules::moqt::domains::subscriber::update::model_based_tests::the_code_follows_every_trace_of_the_model --step traceStep
module subscriber_forward_update_current {
  import subscriber_forward_update(
    FIX_SERIALIZED_UPDATES = true,
    CHECK_CARRIED_FILTER = true,
  ).*
}

// Negative control: concurrent updates not serialized.
// expect: violation
module subscriber_forward_update_without_serialized_updates {
  import subscriber_forward_update(
    FIX_SERIALIZED_UPDATES = false,
    CHECK_CARRIED_FILTER = true,
  ).*
}

// Negative control: without updating the carried
// filter on a narrowing update, the carried option stays open while the
// effective option narrows.
// expect: violation
module subscriber_forward_update_without_carried_filter {
  import subscriber_forward_update(
    FIX_SERIALIZED_UPDATES = true,
    CHECK_CARRIED_FILTER = false,
  ).*
}

// Deterministic run tests on the current model.
module subscriber_forward_update_tests {
  import subscriber_forward_update(
    FIX_SERIALIZED_UPDATES = true,
    CHECK_CARRIED_FILTER = true,
  ).*

  action check(p) = all { assert(p), s' = s }

  // The first update computes from Original, repeats priority/filter, sets
  // last_update, updates carried and sends Forward=false.
  run forwardThenPriorityTest = init
    .then(computeForward(0, false))
    .then(setLastUpdate(0))
    .then(acquireCarried(0))
    .then(sendOne(0, "a"))
    .then(check(safety and quiescent and
      s.connConfig.get("a") == { forward: false, priority: 0, endGroup: 0 } and
      carriedConfig(s.carried) == { forward: false, priority: 0, endGroup: 0 }))
    .then(computePriority(0, 1))
    .then(setLastUpdate(0))
    .then(acquireCarried(0))
    .then(sendOne(0, "a"))
    .then(check(safety and quiescent and
      s.connConfig.get("a") == { forward: false, priority: 1, endGroup: 0 } and
      s.carried.forward == false and s.carried.priority == 1 and
      s.carried.filterEnd == 0))

  // end_before_group narrows the carried filter; a later update_forward
  // repeats the narrowed range because repeated_update reads last_update.
  run endBeforeGroupRepeatsTest = init
    .then(computeEndGroup(0, 2))
    .then(setLastUpdate(0))
    .then(acquireCarried(0))
    .then(sendOne(0, "a"))
    .then(check(safety and quiescent and s.carried.filterEnd == 2 and
      s.carried.filterStart == 0))
    .then(computeForward(0, false))
    .then(setLastUpdate(0))
    .then(acquireCarried(0))
    .then(sendOne(0, "a"))
    .then(check(safety and quiescent and s.carried.filterEnd == 2 and
      effectiveOpt(s).forward == false and effectiveOpt(s).endGroup == 2))

  // Migration carries the current option to connection b; a later update
  // raises its start to b's carried_start and sends to both connections.
  run migrationAndStartTest = init
    .then(migrateBegin)
    .then(migrateAcquire)
    .then(migrateRead)
    .then(migrateResubscribe)
    .then(migrateFinish)
    .then(check(safety and quiescent and
      s.connConfig.get("b") == { forward: true, priority: 0, endGroup: 0 }))
    .then(computeForward(0, false))
    .then(setLastUpdate(0))
    .then(acquireCarried(0))
    .then(sendOne(0, "b"))
    .then(check(safety and not(quiescent)))
    .then(sendOne(0, "a"))
    .then(check(safety and quiescent and
      s.connConfig.get("a").forward == false and
      s.connConfig.get("b").forward == false and
      s.wireLog.get("b")[0].start == 1 and s.wireLog.get("a")[0].start == 0))

  // An update computed while migration holds the carried write lock waits for
  // it, records nothing meanwhile, then updates carried and sends to the new
  // connection too.
  run blockedByMigrationTest = init
    .then(migrateBegin)
    .then(migrateAcquire)
    .then(computeForward(0, false))
    .then(check(safety and s.lastUpdate == NoUpdate and
      s.migration == MHolding))
    .then(migrateRead)
    .then(migrateResubscribe)
    .then(migrateFinish)
    .then(setLastUpdate(0))
    .then(acquireCarried(0))
    .then(sendOne(0, "b"))
    .then(sendOne(0, "a"))
    .then(check(safety and quiescent and s.carried.forward == false and
      s.connConfig.get("a").forward == false and
      s.connConfig.get("b").forward == false))

  // Unsubscribing removes the carried entry; a later update sends to no
  // connection and leaves the carried record absent.
  run unsubscribeUpdateTest = init
    .then(unsubscribe)
    .then(check(safety and quiescent and not(s.carried.present)))
    .then(computeForward(0, false))
    .then(setLastUpdate(0))
    .then(acquireCarried(0))
    .then(check(safety and quiescent and s.slots.get(0) == SIdle and
      s.wireLog.get("a").length() == 0 and not(s.carried.present)))
}

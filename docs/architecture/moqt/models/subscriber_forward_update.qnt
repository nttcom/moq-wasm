// A model of a subscriber's Forward / SUBSCRIBE_UPDATE state and the carried
// option on one subscription (crates/moqt/src/modules/moqt/domains/
// subscriber/update.rs `Subscriber::update_forward`, `send_forward_update`,
// `update_priority`, `end_before_group`, `write_update`, `write_repeat`,
// `repeated_update`; domains/subscription.rs `Subscription.forward`,
// `LastSubscribeUpdate`; domains/session_context.rs `CarriedSubscription`
// `option.forward`; domains/session/migration_task.rs `carry_subscription`).
//
// The subscription's effective update state is `Original(initial)` before any
// update and `Updated(option)` from `last_update` after one. `repeated_update`
// reads `last_update` under its mutex (or the Subscription's original fields)
// and fills the fields the update does not change; `write_update` then:
//  1. `last_update().set(option)` — a separate lock hold with no carried
//     lock;
//  2. `read_carried().await`: if a migration holds the carried write lock
//     this blocks; otherwise it takes the read guard (held across all sends
//     below, so migration's write lock waits for every send);
//  3. updates the carried `option`: forward and subscriber priority always,
//     and `filter_type` to an AbsoluteRange with `start_location` and
//     `endGroup - 1` only when `end_group > 0` (an open end leaves the
//     carried filter as it was);
//  4. snapshots `on_open_subscription_connections` and, for each, sends the
//     update with `start_on`: the subscription's start, raised to the
//     connection's `carried_start` when one exists (the new connection after
//     migration);
//  5. drops the read guard; a waiting `update_forward` then awaits answers
//     (answer waiters are modeled by draft18_request_update.qnt).
//
// Actions:
// - `computeForward` / `computePriority` / `computeEndGroup`: `repeated_update`
//   reads the effective state and computes the option; a caller slot holds
//   the computed option before setting it. Splitting compute and set models
//   concurrent callers (shared `&Subscriber`): one thread can read before
//   another sets. With SERIALIZED_UPDATES on, compute is enabled only when
//   every slot is idle, serializing whole update writes.
// - `setLastUpdate`: step 1 (`last_update().set`); the writer needs the
//   carried read guard next.
// - `acquireCarried`: step 2/3; blocked while a migration holds or waits for
//   the carried lock; updates carried and snapshots the open connections.
// - `sendOne`: one connection's step 4 send and its stream write; the slot
//   releases the read guard when its snapshot is empty.
// - `migrateBegin` / `migrateAcquire` / `migrateResubscribe` /
//   `migrateFinish`: `migrate()` takes the carried write lock, subscribes the
//   new connection `b` from the carried option (with `carried_start = 1`),
//   and releases the lock. A migration waits for readers (writers sending).
// - `unsubscribe`: removes the carried record and marks the subscription
//   ended so later updates send to no connection (modeled only when idle).
//
// `UPDATE_CARRIED_FILTER` is the code's `end_group > 0` guard on the carried
// filter (negative control); `SERIALIZED_UPDATES` is not in the code: it is
// the switch that turns the concurrent-update race off. The implementation
// (`subscriber_forward_update_current`, SERIALIZED_UPDATES = false) violates
// the quiescent consistency assertions below: two concurrent updates can
// leave `last_update`, the carried option, and the last update written on
// each connection disagreeing (for the same connection or across the
// previous and new connections after migration), so a later update repeats
// fields the peer did not last receive. `subscriber_forward_update_serialized`
// has the fix switch on and passes; turning off UPDATE_CARRIED_FILTER there
// fails the carried filter assertion.
//
// Limits: at most MAX_UPDATES computed options and two caller slots; one
// migration creates connection `b`; answer waits, connection loss, failed
// writes, NEW_GROUP_REQUEST, new_group_request and unsubscribe racing an
// in-flight update are not modeled; updates after unsubscribing still run
// the write path but send to no connection.
//
// From docs/architecture/moqt/models (Java 21+ for TLC):
//   npx -y @informalsystems/quint@0.34.0 typecheck subscriber_forward_update.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main subscriber_forward_update_tests subscriber_forward_update.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main subscriber_forward_update_serialized --invariant safety --max-samples 10000 subscriber_forward_update.qnt
//   docs/architecture/moqt/models/check.sh subscriber_forward_update.qnt
// models: crates/moqt/src/modules/moqt/domains/subscriber/update.rs
// models: crates/moqt/src/modules/moqt/domains/subscription.rs
module subscriber_forward_update {
  const SERIALIZED_UPDATES: bool
  const UPDATE_CARRIED_FILTER: bool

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

  type Slot =
    | SIdle
    | SComputed(Opt)
    | SWriter({ opt: Opt, stage: Stage })

  type Migration = MIdle | MWaiting | MHolding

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

  pure def stageHoldsRead(stage: Stage): bool =
    match stage {
      | Sending(_) => true
      | _ => false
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
      if ((UPDATE_CARRIED_FILTER) and opt.endGroup > 0)
        opt.endGroup
      else c.filterEnd,
    filterStart:
      if ((UPDATE_CARRIED_FILTER) and opt.endGroup > 0)
        opt.start
      else c.filterStart,
  }

  action init = s' = {
    lastUpdate: NoUpdate,
    slots: CALLERS.mapBy(_ => SIdle),
    updatesStarted: 0,
    migration: MIdle,
    conns: Set("a"),
    connConfig: Set("a", "b").mapBy(_ => configOf(INITIAL_OPTION)),
    connCarriedStart: Set("a", "b").mapBy(c => if (c == "b") 1 else 0),
    wireLog: Set("a", "b").mapBy(_ => List()),
    carried: INITIAL_CARRIED,
    subscriptionEnded: false,
  }

  action computeForward(c, fwd) = all {
    s.slots.get(c) == SIdle,
    s.updatesStarted < MAX_UPDATES,
    not(SERIALIZED_UPDATES) or allSlotsIdle(s),
    s' = {
      ...s,
      slots: s.slots.set(c, SComputed({
        ...effectiveOpt(s),
        forward: fwd,
      })),
      updatesStarted: s.updatesStarted + 1,
    },
  }

  action computePriority(c, p) = all {
    s.slots.get(c) == SIdle,
    s.updatesStarted < MAX_UPDATES,
    not(SERIALIZED_UPDATES) or allSlotsIdle(s),
    s' = {
      ...s,
      slots: s.slots.set(c, SComputed({
        ...effectiveOpt(s),
        priority: p,
      })),
      updatesStarted: s.updatesStarted + 1,
    },
  }

  action computeEndGroup(c, g) = all {
    s.slots.get(c) == SIdle,
    s.updatesStarted < MAX_UPDATES,
    not(SERIALIZED_UPDATES) or allSlotsIdle(s),
    s' = {
      ...s,
      slots: s.slots.set(c, SComputed({
        ...effectiveOpt(s),
        endGroup: g,
      })),
      updatesStarted: s.updatesStarted + 1,
    },
  }

  // `subscription.last_update().set(option)`.
  action setLastUpdate(c) = all {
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

  // `read_carried().await` + step 3: blocked while a migration holds or waits
  // for the carried write lock; the read guard is kept during all sends.
  action acquireCarried(c) = all {
    s.migration == MIdle,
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
                { ...b, slots: b.slots.set(c, SIdle) }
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
              val carriedStart = s.connCarriedStart.get(conn)
              val sentOpt = {
                ...w.opt,
                start: if (w.opt.start > carriedStart) w.opt.start else carriedStart,
              }
              s' = {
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
              }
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

  // `carry_subscription` subscribes connection `b` with the carried option.
  action migrateResubscribe = all {
    s.migration == MHolding,
    s.carried.present,
    not(s.conns.contains("b")),
    s' = {
      ...s,
      conns: s.conns.union(Set("b")),
      connConfig: s.connConfig.set("b", carriedConfig(s.carried)),
    },
  }

  action migrateFinish = all {
    s.migration == MHolding,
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

  val safety: bool = and {
    carriedMatchesEffective,
    connectionsMatchEffective,
    carriedFilterConsistent,
    startsRaisedByCarriedStart,
    unsubscribeClearsCarried,
    updateBounds,
  }
}

// The implementation today: concurrent updates are not serialized, and the
// quiescent consistency assertions have an honest counterexample.
// expect: violation
module subscriber_forward_update_current {
  import subscriber_forward_update(
    SERIALIZED_UPDATES = false,
    UPDATE_CARRIED_FILTER = true,
  ).*
}

// The fix shape: updates serialized from compute through sends.
// expect: ok
module subscriber_forward_update_serialized {
  import subscriber_forward_update(
    SERIALIZED_UPDATES = true,
    UPDATE_CARRIED_FILTER = true,
  ).*
}

// Negative control on the serialized model: without updating the carried
// filter on a narrowing update, the carried option stays open while the
// effective option narrows.
// expect: violation
module subscriber_forward_update_serialized_without_carried_filter {
  import subscriber_forward_update(
    SERIALIZED_UPDATES = true,
    UPDATE_CARRIED_FILTER = false,
  ).*
}

// Deterministic run tests on the serialized model.
module subscriber_forward_update_tests {
  import subscriber_forward_update(
    SERIALIZED_UPDATES = true,
    UPDATE_CARRIED_FILTER = true,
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
    .then(migrateResubscribe)
    .then(migrateFinish)
    .then(check(safety and quiescent and
      s.connConfig.get("b") == { forward: true, priority: 0, endGroup: 0 }))
    .then(computeForward(0, false))
    .then(setLastUpdate(0))
    .then(acquireCarried(0))
    .then(sendOne(0, "a"))
    .then(check(safety and not(quiescent)))
    .then(sendOne(0, "b"))
    .then(check(safety and quiescent and
      s.connConfig.get("a").forward == false and
      s.connConfig.get("b").forward == false and
      s.wireLog.get("b")[0].start == 1 and s.wireLog.get("a")[0].start == 0))

  // An update computed while migration holds the carried write lock sets
  // last_update immediately, waits for the lock, then updates carried and
  // sends to the new connection too.
  run blockedByMigrationTest = init
    .then(migrateBegin)
    .then(migrateAcquire)
    .then(computeForward(0, false))
    .then(setLastUpdate(0))
    .then(check(safety and s.slots.get(0) == SWriter({
      opt: effectiveOpt(s), stage: NeedCarried }) and s.migration == MHolding))
    .then(migrateResubscribe)
    .then(migrateFinish)
    .then(acquireCarried(0))
    .then(sendOne(0, "a"))
    .then(sendOne(0, "b"))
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

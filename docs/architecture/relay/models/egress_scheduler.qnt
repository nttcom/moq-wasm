// One subscription in services/relay/src/modules/data_plane/
// egress/scheduler.rs (EgressScheduler::run, SchedulePosition::follow,
// schedule_cached_objects, ScheduledRuns::record and schedule), with
// domain/delivery_control.rs (DeliveryControl::apply_update).
//
// Two stream keys, one per group. Runs 1,2 and 3,4 are successive
// generations of each key. Each arrival caches one object and supersedes
// the previous run, which a scan still takes up from the scan's position.
// Locations encode (group, object) as 4*g+o.
// The subscription is open-ended (`end` 2) or ends with group 0 (`end` 1).
// An update marks the delivery as resuming while it is applied: `take` marks
// it and reads the Largest Object, `resume` applies the update with it,
// `giveUp` drops the mark without applying. `update` is both in one step, with
// no scheduler wake between. The scheduler waits for the mark to be dropped
// before it handles an opened or updated wake it took, so those are enabled
// only without the mark. The publisher may end the track at any time, which
// the scheduler notices on a later wake. The control channel closes once the
// subscription is gone and no update holds the mark; a value still unread
// then is read before the closure. The End Group ends the subscription only
// once no opened run is unread.
// An Opened wake can enqueue a cursor beyond the last cached object,
// unlike a cache scan.
// No eviction/pruning, datagram history, overflow, closure of the
// subgroup-opened channel, failed sends or downstream delivery. Check task admission and exits only.
//
// A capacity-one broadcast retains the newest event after Lagged. The
// watch can coalesce updates. A dirty restart bit represents inequality
// of the (restarts, resumes) pair. A scan snapshots all keys together
// (Rust reads each group separately), then sends a key's runs in order and
// the keys in arbitrary order, with arrivals and updates between sends. Its
// control is frozen at wake time.
// Startup subscribes before the initial scan. The initial control has no
// Largest Object at restart. Pre-start control updates are out of scope.
// Run 1 may arrive between subscription acceptance and receiver creation.
//
// From this directory (Apalache needs Java 21+):
// npx -y @informalsystems/quint test --main relay_egress_scheduler egress_scheduler.qnt
// npx -y @informalsystems/quint run --main relay_egress_scheduler --invariant safety egress_scheduler.qnt
// npx -y @informalsystems/quint verify --main relay_egress_scheduler --server-endpoint localhost:19103 --invariant safety --max-steps 6 egress_scheduler.qnt
//
// Model-based test: mbt.sh replays traces on an EgressScheduler task
// (egress/scheduler/model_based_tests.rs) over a TrackCache whose
// subgroup-opened channel holds one run. `arrive` opens the run's subgroup,
// caches its object and resets the stream; `take` is Consumer::mark_resuming,
// `resume` is Consumer::update_delivery and the drop of the mark, `update` is
// all three. The scheduler stops before each `select!` until the test picks
// the source of the wake (`SchedulerSteps`); a scan sends every task before
// the scheduler stops again, and `send` takes the task of its run from the
// channel.
// expect: ok
// mbt: modules::data_plane::egress::scheduler::model_based_tests::the_code_follows_every_trace_of_the_model --max-steps 30
module relay_egress_scheduler {
  pure val groups = Set(0, 1)
  pure def key(r: int): int = if (r <= 2) 0 else 1
  pure def loc(r: int): int = if (r <= 2) r - 1 else r + 1
  pure def higher(a: int, b: int): int = if (a > b) a else b

  type Sub = {
    cache: int -> int, largest: int, opened: int, lag: bool,
    forward: bool, start: int, floor: int, changed: bool, restart: bool,
    position: int, work: Set[int], recorded: int -> int,
    enabled: bool, lower: int, observed: Set[int], duplicate: bool, invalid: bool,
    resuming: bool, taken: int, end: int,
    ended: bool, noticed: bool, exited: bool, lost: bool,
    closed: bool, open: bool, seen: int
  }
  var s: Sub

  action begin(f: bool, at: int, seeded: bool, end: int): bool = {
    val empty = groups.mapBy(_ => 0)
    s' = {
      cache: if (seeded) empty.set(0, 1) else empty, largest: if (seeded) 0 else -1, opened: 0, lag: false,
      forward: f, start: at, floor: -1, changed: false, restart: false,
      position: at, work: if (seeded and f and at == 0) Set(1) else Set(), recorded: empty,
      enabled: f, lower: at, observed: Set(), duplicate: false, invalid: false,
      resuming: false, taken: -1, end: end,
      ended: false, noticed: false, exited: end == 1 and at >= 4, lost: false,
      closed: false, open: true, seen: end
    }
  }
  action init = {
    nondet f = Set(false, true).oneOf()
    nondet at = Set(0, 1, 4).oneOf()
    nondet seeded = Set(false, true).oneOf()
    nondet end = Set(1, 2).oneOf()
    begin(f, at, seeded, end)
  }

  action arrive(k: int): bool = {
    val r = if (s.cache.get(k) == 0) 2*k + 1 else s.cache.get(k) + 1
    all {
      not(s.exited),
      r <= 2*k + 2,
      s' = { ...s, cache: s.cache.set(k, r), largest: higher(s.largest, loc(r)),
        opened: r, lag: s.lag or s.opened != 0 }
    }
  }

  // Taking the mark, and clearing it, notify the scheduler even when the
  // update changes nothing else.
  pure def apply(t: Sub, f: bool, at: int, end: int, largest: int): Sub = {
    val reset = at < t.start or (f and not(t.forward))
    { ...t, forward: f, start: at, end: end, resuming: false, changed: true,
      restart: reset or t.restart, floor: if (reset) largest else t.floor }
  }

  action update(f: bool, at: int, end: int): bool = all {
    not(s.exited), not(s.resuming), not(s.closed),
    s' = apply(s, f, at, end, s.largest),
  }

  action take = all {
    not(s.exited), not(s.resuming), not(s.closed),
    s' = { ...s, resuming: true, taken: s.largest, changed: true },
  }

  // What arrived since the take is past the Largest Object told.
  action resume(f: bool, at: int, end: int): bool = all {
    not(s.exited), s.resuming,
    s' = apply(s, f, at, end, s.taken),
  }

  action giveUp = all {
    not(s.exited), s.resuming,
    s' = { ...s, resuming: false, changed: true },
  }

  action close = all {
    not(s.exited), not(s.resuming), not(s.closed),
    s' = { ...s, closed: true },
  }

  action endUpstream = all {
    not(s.exited), not(s.ended),
    s' = { ...s, ended: true },
  }

  // Whether an object in range is left without a task as the scheduler exits.
  pure def left(t: Sub): bool = t.forward and Set(0, 1).exists(k =>
    k < t.end and (2*k + 1).to(t.cache.get(k)).exists(r =>
      loc(r) >= t.start and loc(r) > t.floor
        and not(t.observed.contains(r)) and not(t.work.contains(r))))

  // The top of the loop, after every wake.
  pure def leave(t: Sub): Sub = {
    // `has_changed` fails once closed, so an open arm blocks the exit then.
    val drained = t.noticed and t.opened == 0 and not(t.lag)
      and not(t.open and (t.changed or t.closed)) and not(t.resuming)
    if (drained) { ...t, exited: true, lost: left(t) } else t
  }

  type Wake = Opened | Lagged | Updated | Ended | Closed
  action wake(w: Wake): bool = {
    val consumed = { ...s,
      noticed: s.noticed or w == Ended,
      opened: if (w == Opened) 0 else s.opened,
      lag: s.lag and w != Lagged, changed: s.changed and w != Updated }
    val pos = higher(s.start, if (s.restart) s.floor + 1 else s.position)
    // The End Group moved out since the scheduler's last wake, past group 1,
    // the only one that can lie beyond it.
    val widened = s.seen < s.end and s.cache.get(1) != 0
    val scan = s.restart or w == Lagged or widened
    val cached = groups.filter(k => k < s.end)
      .map(k => (2*k + 1).to(s.cache.get(k))).flatten().filter(r => loc(r) >= pos)
    val live = if (w == Opened and key(s.opened) < s.end and 4*key(s.opened) + 3 >= pos)
      Set(s.opened) else Set()
    val woken = { ...consumed, position: pos, restart: false,
      work: if (not(s.forward)) Set() else if (scan) cached else live,
      enabled: s.forward, lower: higher(s.start, s.floor + 1), seen: s.end }
    // `range_ended`, once the receiver is empty.
    val rangeEnded = s.end < 2 and woken.opened == 0 and not(woken.lag)
      and (pos >= 4*s.end
        or groups.exists(k => k >= s.end and s.cache.get(k) != 0))
    all {
      not(s.exited),
      s.work == Set(),
      match w {
        | Opened => not(s.lag) and s.opened != 0 and not(s.resuming)
        | Lagged => s.lag and not(s.resuming)
        | Updated => s.open and s.changed and not(s.resuming)
        | Closed => s.open and s.closed and not(s.changed)
        | Ended => s.ended and not(s.noticed)
      },
      s' = if (w == Ended) leave(consumed)
        else if (w == Closed) leave({ ...consumed, open: false })
        else if (rangeEnded) { ...woken, exited: true, lost: left(woken) }
        else leave(woken),
    }
  }

  // Observe every successful enqueue independently of the high-water marks.
  action send(r: int): bool = {
    val k = key(r)
    val cursor = higher(loc(r), s.position)
    val fresh = r > s.recorded.get(k)
    val bad = not(s.enabled) or cursor < s.lower or cursor < loc(r)
      or cursor >= 4*k + 4 or (cursor > s.lower and cursor > loc(r))
    all {
      s.work.contains(r),
      not(s.work.exists(o => key(o) == k and o < r)),
      s' = { ...s, work: s.work.exclude(Set(r)),
        recorded: if (fresh) s.recorded.set(k, r) else s.recorded,
        observed: if (fresh) s.observed.union(Set(r)) else s.observed,
        duplicate: s.duplicate or (fresh and s.observed.contains(r)),
        invalid: s.invalid or (fresh and bad) }
    }
  }

  action wakeOpened = wake(Opened)
  action wakeLagged = wake(Lagged)
  action wakeUpdated = wake(Updated)
  action wakeEnded = wake(Ended)
  action wakeClosed = wake(Closed)

  action step = any {
    nondet k = groups.oneOf()
    arrive(k),
    nondet f = Set(false, true).oneOf()
    nondet at = Set(0, 1, 4).oneOf()
    nondet end = Set(1, 2).oneOf()
    update(f, at, end),
    take,
    nondet f = Set(false, true).oneOf()
    nondet at = Set(0, 1, 4).oneOf()
    nondet end = Set(1, 2).oneOf()
    resume(f, at, end),
    giveUp,
    endUpstream,
    close,
    wakeOpened, wakeLagged, wakeUpdated, wakeEnded, wakeClosed,
    nondet r = s.work.oneOf()
    send(r),
  }

  val quiescent = s.work == Set() and s.opened == 0 and not(s.lag) and not(s.changed)
    and not(s.resuming)
  val complete = (quiescent and s.forward and not(s.exited)) implies groups.forall(k =>
    k < s.end implies (2*k + 1).to(s.cache.get(k)).forall(r =>
      (loc(r) >= s.start and loc(r) > s.floor) implies s.observed.contains(r)))
  val safety = not(s.duplicate) and not(s.invalid) and complete
    and not(s.exited and s.resuming) and not(s.lost)

  run startupTest = begin(true, 0, true, 2)
    .then(arrive(1)).then(send(1)).then(wake(Opened)).then(send(3))
    .then(all { s' = s, assert(quiescent and safety and s.observed == Set(1, 3)) })

  run lagTest = begin(true, 0, false, 2)
    .then(arrive(0)).then(arrive(1)).then(wake(Lagged))
    .then(send(1)).then(arrive(0)).then(send(3))
    .then(wake(Lagged)).then(send(1)).then(send(2)).then(send(3))
    .then(wake(Opened)).then(send(2))
    .then(all { s' = s, assert(quiescent and safety and s.observed == Set(1, 2, 3)) })

  run reopenedLagTest = begin(true, 0, false, 2)
    .then(arrive(0)).then(arrive(0)).then(wake(Lagged))
    .then(send(1)).then(send(2)).then(wake(Opened)).then(send(2))
    .then(all { s' = s, assert(quiescent and safety and s.observed == Set(1, 2)) })

  run resumeTest = begin(true, 0, false, 2)
    .then(update(false, 0, 2)).then(arrive(0)).then(wake(Opened))
    .then(all { s' = s, assert(s.observed == Set() and s.work == Set()) })
    .then(update(true, 0, 2)).then(arrive(1)).then(wake(Opened))
    .then(send(3)).then(wake(Updated))
    .then(all { s' = s, assert(quiescent and safety and s.position == 1 and s.observed == Set(3)) })

  run rewindTest = begin(true, 4, false, 2)
    .then(arrive(0)).then(wake(Opened)).then(update(true, 0, 2))
    .then(arrive(0)).then(wake(Updated)).then(send(2))
    .then(wake(Opened)).then(send(2))
    .then(all { s' = s, assert(quiescent and safety and s.position == 1 and s.observed == Set(2)) })

  // Runs that open during the wait are taken up once it ends.
  run resumeAfterTheWaitTest = begin(false, 0, false, 2)
    .then(take).then(arrive(0)).then(resume(true, 0, 2))
    .then(wake(Updated)).then(send(1)).then(wake(Opened)).then(send(1))
    .then(all { s' = s, assert(quiescent and safety and s.observed == Set(1)) })

  // So is one that opens during an update that restarts nothing, without a
  // scan.
  run openDuringUpdateTest = begin(true, 0, false, 2)
    .then(take).then(arrive(0)).then(resume(true, 0, 2))
    .then(wake(Updated)).then(wake(Opened)).then(send(1))
    .then(all { s' = s, assert(quiescent and safety and s.observed == Set(1)) })

  // Neither a group past the End Group nor the upstream ending decides while
  // the update is not applied.
  run heldExitsTest = begin(false, 0, false, 1)
    .then(take).then(arrive(0)).then(arrive(1)).then(endUpstream).then(wake(Ended))
    .then(all { s' = s, assert(not(s.exited)) })
    .then(resume(true, 0, 1)).then(wake(Updated)).then(send(1))
    .then(wake(Lagged)).then(send(1)).then(wake(Opened))
    .then(all { s' = s, assert(s.exited and safety and s.observed == Set(1)) })

  run movedEndTest = begin(false, 0, false, 1)
    .then(take).then(arrive(1)).then(resume(true, 0, 2))
    .then(wake(Updated)).then(send(3))
    .then(all { s' = s, assert(not(s.exited) and safety and s.observed == Set(3)) })

  // An update applied just before the closure is read before the exit.
  run closedUnreadTest = begin(false, 0, false, 2)
    .then(take).then(arrive(0)).then(resume(true, 0, 2)).then(close)
    .then(wake(Opened)).then(send(1)).then(endUpstream).then(wake(Ended))
    .then(all { s' = s, assert(not(s.exited)) })
    .then(wake(Updated)).then(wake(Closed))
    .then(all { s' = s, assert(s.exited and safety and s.observed == Set(1)) })

  // Neither the update that sets the End Group nor a run past it ends the
  // subscription while a run is unread.
  run narrowedWithUnreadRunsTest = begin(true, 0, false, 2)
    .then(arrive(0)).then(arrive(1)).then(update(true, 0, 1)).then(wake(Updated))
    .then(all { s' = s, assert(not(s.exited)) })
    .then(wake(Lagged)).then(send(1)).then(wake(Opened))
    .then(all { s' = s, assert(s.exited and safety and s.observed == Set(1)) })

  // A group a scan left out is scheduled once an update moves the End Group
  // out, also before the queue is empty.
  run widenedAfterScanTest = begin(true, 0, false, 1)
    .then(arrive(1)).then(arrive(0)).then(wake(Lagged)).then(send(1))
    .then(update(true, 0, 2)).then(wake(Updated)).then(send(1)).then(send(3))
    .then(wake(Opened)).then(send(1))
    .then(all { s' = s, assert(not(s.exited) and safety and s.observed == Set(1, 3)) })

  run givenUpTest = begin(false, 0, false, 1)
    .then(take).then(endUpstream).then(wake(Ended))
    .then(giveUp).then(wake(Updated))
    .then(all { s' = s, assert(s.exited and safety) })
}

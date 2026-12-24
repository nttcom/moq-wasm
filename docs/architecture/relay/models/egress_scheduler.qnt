// One open-ended subscription in services/relay/src/modules/data_plane/
// egress/scheduler.rs (EgressScheduler::run, SchedulePosition::follow,
// schedule_cached_objects, ScheduledRuns::record and schedule), with
// domain/delivery_control.rs (DeliveryControl::apply_update).
//
// Two stream keys, one per group. Runs 1,2 and 3,4 are successive
// generations of each key. Each arrival caches one object and supersedes
// the previous run, which a scan still takes up from the scan's position.
// Locations encode (group, object) as 4*g+o.
// An Opened wake can enqueue a cursor beyond the last cached object,
// unlike a cache scan.
// No eviction/pruning, datagram history, range end, overflow, channel
// closure, failed sends or downstream delivery. Check task admission only.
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
// caches its object and resets the stream; `update` is
// Consumer::update_delivery. The scheduler stops before each `select!` until
// the test picks the source of the wake (`SchedulerSteps`); a scan sends every
// task before the scheduler stops again, and `send` takes the task of its run
// from the channel.
// mbt: modules::data_plane::egress::scheduler::model_based_tests::the_code_follows_every_trace_of_the_model --max-steps 30
module relay_egress_scheduler {
  pure val groups = Set(0, 1)
  pure def key(r: int): int = if (r <= 2) 0 else 1
  pure def loc(r: int): int = if (r <= 2) r - 1 else r + 1
  pure def higher(a: int, b: int): int = if (a > b) a else b

  var s: {
    cache: int -> int, largest: int, opened: int, lag: bool,
    forward: bool, start: int, floor: int, changed: bool, restart: bool,
    position: int, work: Set[int], recorded: int -> int,
    enabled: bool, lower: int, observed: Set[int], duplicate: bool, invalid: bool
  }

  action begin(f: bool, at: int, seeded: bool): bool = {
    val empty = groups.mapBy(_ => 0)
    s' = {
      cache: if (seeded) empty.set(0, 1) else empty, largest: if (seeded) 0 else -1, opened: 0, lag: false,
      forward: f, start: at, floor: -1, changed: false, restart: false,
      position: at, work: if (seeded and f and at == 0) Set(1) else Set(), recorded: empty,
      enabled: f, lower: at, observed: Set(), duplicate: false, invalid: false
    }
  }
  action init = {
    nondet f = Set(false, true).oneOf()
    nondet at = Set(0, 1, 4).oneOf()
    nondet seeded = Set(false, true).oneOf()
    begin(f, at, seeded)
  }

  action arrive(k: int): bool = {
    val r = if (s.cache.get(k) == 0) 2*k + 1 else s.cache.get(k) + 1
    all {
      r <= 2*k + 2,
      s' = { ...s, cache: s.cache.set(k, r), largest: higher(s.largest, loc(r)),
        opened: r, lag: s.lag or s.opened != 0 }
    }
  }

  // Consumer::update_delivery notifies the scheduler only when the update
  // changes the control.
  action update(f: bool, at: int): bool = {
    val reset = at < s.start or (f and not(s.forward))
    s' = { ...s, forward: f, start: at, changed: s.changed or f != s.forward or at != s.start,
      restart: reset or s.restart, floor: if (reset) s.largest else s.floor }
  }

  type Wake = Opened | Lagged | Updated
  action wake(w: Wake): bool = {
    val pos = higher(s.start, if (s.restart) s.floor + 1 else s.position)
    val scan = s.restart or w == Lagged
    val cached = groups.map(k => (2*k + 1).to(s.cache.get(k))).flatten().filter(r => loc(r) >= pos)
    val live = if (w == Opened and 4*key(s.opened) + 3 >= pos) Set(s.opened) else Set()
    all {
      s.work == Set(),
      match w {
        | Opened => not(s.lag) and s.opened != 0
        | Lagged => s.lag
        | Updated => s.changed
      },
      s' = { ...s, position: pos, restart: false,
        opened: if (w == Opened) 0 else s.opened,
        lag: s.lag and w != Lagged, changed: s.changed and w != Updated,
        work: if (not(s.forward)) Set() else if (scan) cached else live,
        enabled: s.forward, lower: higher(s.start, s.floor + 1) }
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

  action step = any {
    nondet k = groups.oneOf()
    arrive(k),
    nondet f = Set(false, true).oneOf()
    nondet at = Set(0, 1, 4).oneOf()
    update(f, at),
    wakeOpened, wakeLagged, wakeUpdated,
    nondet r = s.work.oneOf()
    send(r),
  }

  val quiescent = s.work == Set() and s.opened == 0 and not(s.lag) and not(s.changed)
  val complete = (quiescent and s.forward) implies groups.forall(k =>
    (2*k + 1).to(s.cache.get(k)).forall(r =>
      (loc(r) >= s.start and loc(r) > s.floor) implies s.observed.contains(r)))
  val safety = not(s.duplicate) and not(s.invalid) and complete

  run startupTest = begin(true, 0, true)
    .then(arrive(1)).then(send(1)).then(wake(Opened)).then(send(3))
    .then(all { s' = s, assert(quiescent and safety and s.observed == Set(1, 3)) })

  run lagTest = begin(true, 0, false)
    .then(arrive(0)).then(arrive(1)).then(wake(Lagged))
    .then(send(1)).then(arrive(0)).then(send(3))
    .then(wake(Lagged)).then(send(1)).then(send(2)).then(send(3))
    .then(wake(Opened)).then(send(2))
    .then(all { s' = s, assert(quiescent and safety and s.observed == Set(1, 2, 3)) })

  run reopenedLagTest = begin(true, 0, false)
    .then(arrive(0)).then(arrive(0)).then(wake(Lagged))
    .then(send(1)).then(send(2)).then(wake(Opened)).then(send(2))
    .then(all { s' = s, assert(quiescent and safety and s.observed == Set(1, 2)) })

  run resumeTest = begin(true, 0, false)
    .then(update(false, 0)).then(arrive(0)).then(wake(Opened))
    .then(all { s' = s, assert(s.observed == Set() and s.work == Set()) })
    .then(update(true, 0)).then(arrive(1)).then(wake(Opened))
    .then(send(3)).then(wake(Updated))
    .then(all { s' = s, assert(quiescent and safety and s.position == 1 and s.observed == Set(3)) })

  run rewindTest = begin(true, 4, false)
    .then(arrive(0)).then(wake(Opened)).then(update(true, 0))
    .then(arrive(0)).then(wake(Updated)).then(send(2))
    .then(wake(Opened)).then(send(2))
    .then(all { s' = s, assert(quiescent and safety and s.position == 1 and s.observed == Set(2)) })
}

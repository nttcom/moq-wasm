// A model of `StreamOpenQueue` and `RankedOpen`
// (crates/moqt/src/modules/moqt/data_plane/stream/stream_open_queue.rs):
// one shared queue per connection, one transport `open_uni` in flight.
//
// Each action is one atomic step under the queue's state lock, except
// `grantCredit`, which stands for the transport returning stream credit and
// waking the waker registered on the in-flight open:
// - `enqueue`: `open` inserts a waiter with key `(Reverse(rank), arrival)`
//   and the initial `Waker::noop()`. Rust registers the waiter in `open()`
//   (`stream_open_queue.rs:41-44`), not at its first poll; the model treats
//   the new waiter's task as runnable for its first poll, which relies on
//   callers awaiting immediately (`stream_data_sender_factory.rs:27`).
// - `pollWaiter`: `RankedOpen::poll` registers the caller's real waker, lets
//   only the first waiting place poll the shared in-flight future, inserts
//   the future with the head's `open` closure when absent, consumes one
//   credit and completes the waiter when the future returns Ready, then
//   wakes the new first waiter. A non-head poll returns Pending even when
//   credit is available. A sleeping waiter may be polled again spuriously.
// - `dropWaiter`: `Drop` removes a non-completed waiter. Dropping the first
//   waiter wakes the new first; dropping the last waiter drops the shared
//   in-flight future (for raw QUIC it consumes no credit and yields no
//   stream).
// - `grantCredit`: adds one unit of transport credit and wakes the waker
//   last registered on the shared in-flight future, if one exists. Only a
//   used stream credit is consumed by a completed poll.
//
// Executor assumption: each waiter is a distinct task with a stable waker
// identity. Waking a waiter's real waker schedules that waiter's task and no
// other, even when another waiter has become the head. A waiter whose last
// poll returned Pending runs again when its own waker is woken, but the model
// also allows a spurious poll while Sleeping. The initial `Waker::noop()`
// wake is lost, but the waiter is still runnable for its mandatory first
// poll. A sleeping waiter has a real registered waker. Dropping a waiter
// cancels its task, so waking a stale future waker owned by a dropped waiter
// does nothing. `poll` uses the executor's real waker; no-op only appears
// before the first poll.
//
// Transport assumption: wakeups are delivered only through the waker last
// passed to the in-flight future's poll (the current or previous head), and
// that waker belongs to the task that passed it. Multiple credits may arrive
// at once; at most two unused credits are available at once (a consumed
// credit allows another to be granted later). Opening consumes one only when
// the poll observes Ready. For raw QUIC, dropping the in-flight future
// before Ready cancels the open without consuming credit or producing a
// stream. For WebTransport that does not hold: `TransportConnection::open_uni`
// (`wt_connection.rs:119`) calls web-transport-quinn `open_uni_owned`, which
// first takes a quinn stream credit via `open_uni`, then writes the session
// header with `write_full`, which can wait on flow control; dropping the
// future there loses the credit and no waiter gets a stream (the peer
// tolerates a header-less stream end, `uni_stream_receive_task.rs:59-66`).
// Streams returned to completed waiters are unique and never lost.
//
// Switches:
// - ORDER_BY_RANK (guard): `keyLess` prefers the higher rank. Off reverses
//   the rank comparison (`priorityAndFifo`).
// - WAKE_NEXT_ON_DROP (guard): dropping the head wakes the new head
//   (`noStrandedWork`).
// - CREDIT_WAKES (guard): `grantCredit` wakes the in-flight future's waker
//   (`noStrandedWork`).
//
// Bounds: three waiters (ids 0..2), ranks -1, 0, 1, arrival numbers 0..2,
// and at most two unused credits. Each waiter opens once. Poisoned mutex,
// producer failures, actual payloads and reprioritisation are out of scope.
//
// Observations are ghost state: the enqueue log records `(rank, arrival)`
// independently of the queue's key maps and the `nextArrival` counter (its
// arrival is the count of waiters already enqueued), and the safety oracle
// checks the head and winner against that log using its own `forall`
// comparison rather than the queue's ordering helper. Opened/credit/attempt
// counters are also compared against the queue state.
//
// Check (from docs/architecture/moqt/models, Java 21+):
//   npx -y @informalsystems/quint@0.34.0 typecheck stream_open_queue.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main=stream_open_queue_current stream_open_queue.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main=stream_open_queue_current --invariant=safety --max-samples=10000 --max-steps=20 --seed=1 stream_open_queue.qnt
//   npx -y @informalsystems/quint@0.34.0 verify --backend=tlc --main=stream_open_queue_current --invariant=safety stream_open_queue.qnt
// and likewise for the other instances at the end of the file.
//
// models: crates/moqt/src/modules/moqt/data_plane/stream/stream_open_queue.rs

module stream_open_queue {
  const ORDER_BY_RANK: bool
  const WAKE_NEXT_ON_DROP: bool
  const CREDIT_WAKES: bool

  pure val WAITERS = Set(0, 1, 2)
  pure val RANKS = Set(-1, 0, 1)
  pure val MAX_CREDIT = 2

  type Waker = Noop | Real

  type Phase =
    | Unborn
    | Runnable   // scheduled for a poll (first poll, or woken again)
    | Sleeping   // last poll returned Pending; waits for its real waker
    | Opened     // returned the stream
    | Cancelled  // dropped before completion

  // One entry of the BTreeMap key, and of its independent enqueue log.
  type Entry = { waiter: int, rank: int, arrival: int }

  type OpenObservation = { waiter: int, stream: int }

  type State = {
    phases: int -> Phase,
    // Waker stored in the waiting map: Noop before first poll, Real after.
    wakers: int -> Waker,
    // Actual BTreeMap key fields.
    ranks: int -> int,
    arrivals: int -> int,
    waiting: Set[int],
    nextArrival: int,
    credit: int,
    // Shared in-flight open: -1 when none, otherwise the waiter whose task
    // waker is currently registered on the in-flight future.
    flight: int,
    results: int -> int,
    nextStream: int,
    // Independent ghost observations.
    logged: int -> Entry,
    opened: List[OpenObservation],
    grantedTotal: int,
    openStarts: int,
    cancelledOpens: int,
    wrongOrder: bool,
  }

  var s: State

  action init = s' = {
    phases: WAITERS.mapBy(a => Unborn),
    wakers: WAITERS.mapBy(a => Noop),
    ranks: WAITERS.mapBy(a => 0),
    arrivals: WAITERS.mapBy(a => -1),
    waiting: Set(),
    nextArrival: 0,
    credit: 0,
    flight: -1,
    results: WAITERS.mapBy(a => -1),
    nextStream: 1,
    logged: WAITERS.mapBy(a => { waiter: a, rank: 0, arrival: 0 }),
    opened: List(),
    grantedTotal: 0,
    openStarts: 0,
    cancelledOpens: 0,
    wrongOrder: false,
  }

  // `(Reverse(rank), arrival)` ordering: higher rank first, earliest tie.
  pure def keyLess(r1: int, a1: int, r2: int, a2: int): bool =
    (if (ORDER_BY_RANK) r1 > r2 else r1 < r2) or
      (r1 == r2 and a1 < a2)

  pure def headOf(st: State): int =
    st.waiting.fold(-1, (best, a) =>
      if (best == -1) a
      else if (keyLess(st.ranks.get(a), st.arrivals.get(a),
                      st.ranks.get(best), st.arrivals.get(best))) a
      else best)

  // Independent oracle over the ghost enqueue log. It compares recorded
  // rank and arrival directly rather than reusing keyLess or headOf's fold.
  pure def loggedPrecedes(a: int, b: int, st: State): bool = {
    val ea = st.logged.get(a)
    val eb = st.logged.get(b)
    ea.rank > eb.rank or (ea.rank == eb.rank and ea.arrival < eb.arrival)
  }

  // The actual queue head is minimal in the logged order: no other waiting
  // waiter has a higher logged rank, or an equal rank and earlier arrival.
  pure def headRespectsLog(st: State): bool = {
    val h = headOf(st)
    if (h == -1) true
    else st.waiting.forall(a => a == h or not(loggedPrecedes(a, h, st)))
  }

  // Winner `a` may complete only if no other waiting waiter precedes it in
  // the logged order.
  pure def winnerRespectsLog(a: int, st: State): bool =
    st.waiting.forall(b => b == a or not(loggedPrecedes(b, a, st)))

  // Deliver a wake to a waiter's stored waker. Noop wakes are dropped; a
  // real wake makes a sleeping task runnable. Completed/dropped tasks ignore
  // stale wakes.
  pure def wake(a: int, st: State): State =
    if (a == -1) st
    else match st.phases.get(a) {
      | Sleeping =>
        if (st.wakers.get(a) == Real)
          { ...st, phases: st.phases.set(a, Runnable) }
        else st
      | _ => st
    }

  pure def wakeFirst(st: State): State =
    if (st.waiting == Set()) st
    else wake(headOf(st), st)

  // The head poll returned Ready: consume one credit, remove the waiter,
  // clear the in-flight future, record the stream, and wake the next head.
  pure def finishOpen(a: int, st: State): State = {
    val after = {
      ...st,
      waiting: st.waiting.exclude(Set(a)),
      phases: st.phases.set(a, Opened),
      results: st.results.set(a, st.nextStream),
      nextStream: st.nextStream + 1,
      credit: st.credit - 1,
      flight: -1,
      opened: st.opened.append({ waiter: a, stream: st.nextStream }),
      wrongOrder: st.wrongOrder or not(winnerRespectsLog(a, st)),
    }
    wakeFirst(after)
  }

  action enqueue(id: int, rank: int): bool = {
    val arrival = WAITERS.filter(a => s.phases.get(a) != Unborn).size()
    all {
      WAITERS.contains(id),
      RANKS.contains(rank),
      s.phases.get(id) == Unborn,
      s' = {
        ...s,
        phases: s.phases.set(id, Runnable),
        wakers: s.wakers.set(id, Noop),
        ranks: s.ranks.set(id, rank),
        arrivals: s.arrivals.set(id, s.nextArrival),
        waiting: s.waiting.union(Set(id)),
        nextArrival: s.nextArrival + 1,
        logged: s.logged.set(id, { waiter: id, rank: rank, arrival: arrival }),
      },
    }
  }

  // `grantCredit` wakes only the in-flight future's registered waker. If no
  // future exists yet, the next head poll will find the credit directly.
  action grantCredit: bool = {
    val granted = { ...s, credit: s.credit + 1, grantedTotal: s.grantedTotal + 1 }
    all {
      s.credit < MAX_CREDIT,
      s' = if (s.flight == -1 or not(CREDIT_WAKES)) granted
        else wake(s.flight, granted),
    }
  }

  action pollWaiter(id: int): bool = {
    val first = headOf(s)
    val base = { ...s, wakers: s.wakers.set(id, Real) }
    val starts = base.openStarts + (if (base.flight == -1) 1 else 0)
    all {
      Set(Runnable, Sleeping).contains(s.phases.get(id)),
      s.waiting.contains(id),
      if (first != id)
        // Not first: register the waker and stay Pending.
        s' = { ...base, phases: base.phases.set(id, Sleeping) }
      else if (s.credit > 0)
        // Head: create the shared future if absent, poll it Ready, complete.
        s' = finishOpen(id, { ...base, openStarts: starts })
      else
        // Head: create or adopt the shared future, poll it Pending, sleep
        // with this waiter's waker registered on the in-flight future.
        s' = {
          ...base,
          phases: base.phases.set(id, Sleeping),
          flight: id,
          openStarts: starts,
        },
    }
  }

  action dropWaiter(id: int): bool = {
    val first = headOf(s)
    val removed = {
      ...s,
      phases: s.phases.set(id, Cancelled),
      waiting: s.waiting.exclude(Set(id)),
    }
    all {
      Set(Runnable, Sleeping).contains(s.phases.get(id)),
      s.waiting.contains(id),
      if (removed.waiting == Set())
        s' = {
          ...removed,
          flight: -1,
          cancelledOpens: removed.cancelledOpens + (if (removed.flight == -1) 0 else 1),
        }
      else if (first == id)
        s' = if (WAKE_NEXT_ON_DROP) wakeFirst(removed) else removed
      else
        s' = removed,
    }
  }

  // All waiters finished or cancelled with no unused credit left: the
  // absorbing terminal state. Stutter so TLC does not call it a deadlock.
  def terminal: bool = and {
    WAITERS.forall(a =>
      Set(Opened, Cancelled).contains(s.phases.get(a))),
    s.credit == MAX_CREDIT,
  }

  action stutter = all {
    terminal,
    s' = s,
  }

  action step = {
    nondet id = WAITERS.oneOf()
    nondet rank = RANKS.oneOf()
    any {
      enqueue(id, rank),
      pollWaiter(id),
      dropWaiter(id),
      grantCredit,
      stutter,
    }
  }

  def waitingEmpty: bool = s.waiting == Set()
  def headSleeping: bool =
    if (waitingEmpty) false else s.phases.get(headOf(s)) == Sleeping
  def headRunnable: bool =
    if (waitingEmpty) false else s.phases.get(headOf(s)) == Runnable

  val waitingConsistent: bool =
    WAITERS.forall(a =>
      s.waiting.contains(a) ==
        (s.phases.get(a) == Runnable or s.phases.get(a) == Sleeping))

  // Queue keys remain the enqueue log's values, and the queue head and every
  // completion follow logged priority and arrival order.
  val loggedKeysMatch: bool =
    WAITERS.forall(a =>
      s.waiting.contains(a) implies
        (s.ranks.get(a) == s.logged.get(a).rank and
         s.arrivals.get(a) == s.logged.get(a).arrival))

  val arrivalsDistinct: bool =
    WAITERS.forall(a =>
      WAITERS.forall(b =>
        (s.waiting.contains(a) and s.waiting.contains(b) and a != b)
          implies s.arrivals.get(a) != s.arrivals.get(b)))

  val priorityAndFifo: bool = and {
    not(s.wrongOrder),
    headRespectsLog(s),
    loggedKeysMatch,
    arrivalsDistinct,
  }

  // Every granted credit is either unused or consumed by exactly one open.
  val creditConservation: bool =
    s.grantedTotal == s.credit + s.opened.length()

  // One shared in-flight open: every started attempt either completed,
  // was cancelled when the last waiter dropped, or is the current flight.
  // Handoffs with remaining waiters preserve it without a new start.
  val singleOutstandingOpen: bool =
    s.openStarts == s.opened.length() + s.cancelledOpens +
      (if (s.flight == -1) 0 else 1)

  val streamResults: bool = and {
    s.nextStream == s.opened.length() + 1,
    s.opened.indices().forall(i => s.opened[i].stream == i + 1),
    s.opened.indices().forall(i =>
      s.opened.indices().forall(j =>
        i != j implies s.opened[i].waiter != s.opened[j].waiter)),
    WAITERS.forall(a =>
      (s.phases.get(a) == Opened) == (s.results.get(a) != -1)),
    WAITERS.forall(a =>
      s.results.get(a) != -1 implies
        (s.results.get(a) >= 1 and s.results.get(a) < s.nextStream)),
  }

  // No progress is stranded: a sleeping head registered its waker on the
  // shared in-flight open, which receives the next credit notification;
  // with credit available the head is already runnable; no-op wakers are
  // only on never-polled runnable waiters; and the flight dies with its last
  // waiter.
  val noStrandedWork: bool = and {
    WAITERS.forall(a =>
      s.phases.get(a) == Sleeping implies s.wakers.get(a) == Real),
    (headSleeping implies
      (s.flight == headOf(s) and s.wakers.get(headOf(s)) == Real)),
    (s.credit > 0 and not(waitingEmpty)) implies headRunnable,
    s.flight != -1 implies not(waitingEmpty),
  }

  val safety: bool = and {
    waitingConsistent,
    priorityAndFifo,
    creditConservation,
    singleOutstandingOpen,
    streamResults,
    noStrandedWork,
  }

  // Equal rank: the earlier arrival opens first even when the later one is
  // polled first; the completer wakes the next real sleeper.
  run tieTest = init
    .then(enqueue(1, 0)).then(enqueue(2, 0))
    .then(pollWaiter(2)).then(grantCredit)
    .expect(s.phases.get(2) == Sleeping and s.credit == 1 and
            s.opened == List() and safety)
    .then(pollWaiter(1))
    .expect(s.opened == List({ waiter: 1, stream: 1 }) and
            s.phases.get(1) == Opened and s.phases.get(2) == Runnable and
            s.flight == -1 and safety)
    .then(pollWaiter(2))
    .expect(s.phases.get(2) == Sleeping and s.flight == 2 and safety)
    .then(grantCredit)
    .expect(s.phases.get(2) == Runnable and safety)
    .then(pollWaiter(2))
    .expect(s.opened == List({ waiter: 1, stream: 1 }, { waiter: 2, stream: 2 }) and
            s.credit == 0 and s.flight == -1 and safety)

  // Higher rank overtakes a sleeping head and reuses its shared in-flight
  // open without starting another attempt; the lower waiter opens later.
  run overtakingTest = init
    .then(enqueue(0, -1)).then(pollWaiter(0))
    .expect(s.flight == 0 and s.openStarts == 1 and
            s.phases.get(0) == Sleeping and safety)
    .then(enqueue(1, 1)).then(pollWaiter(1))
    .expect(s.flight == 1 and s.openStarts == 1 and
            s.phases.get(1) == Sleeping and safety)
    .then(grantCredit)
    .expect(s.credit == 1 and s.phases.get(1) == Runnable and
            s.phases.get(0) == Sleeping and safety)
    .then(pollWaiter(1))
    .expect(s.opened == List({ waiter: 1, stream: 1 }) and
            s.openStarts == 1 and s.flight == -1 and
            s.phases.get(0) == Runnable and s.credit == 0 and safety)
    .then(pollWaiter(0))
    .expect(s.flight == 0 and s.openStarts == 2 and
            s.phases.get(0) == Sleeping and safety)
    .then(grantCredit).then(pollWaiter(0))
    .expect(s.opened == List({ waiter: 1, stream: 1 }, { waiter: 0, stream: 2 }) and
            s.openStarts == 2 and s.cancelledOpens == 0 and safety)

  // Dropping the sleeping head wakes the next waiter; the shared in-flight
  // open survives the handoff, including its stale waker, and completes for
  // the new head.
  run dropHeadTest = init
    .then(enqueue(0, 0)).then(pollWaiter(0))
    .then(enqueue(1, 0)).then(pollWaiter(1))
    .expect(s.flight == 0 and s.phases.get(0) == Sleeping and
            s.phases.get(1) == Sleeping and s.openStarts == 1 and safety)
    .then(dropWaiter(0))
    .expect(s.phases.get(0) == Cancelled and s.phases.get(1) == Runnable and
            s.flight == 0 and s.openStarts == 1 and s.cancelledOpens == 0 and safety)
    .then(grantCredit)
    .expect(s.credit == 1 and s.phases.get(1) == Runnable and safety)
    .then(pollWaiter(1))
    .expect(s.opened == List({ waiter: 1, stream: 1 }) and
            s.openStarts == 1 and s.flight == -1 and s.cancelledOpens == 0 and safety)

  // Dropping a non-head removes only that waiter; the head's wake and
  // in-flight open are untouched.
  run dropNonHeadTest = init
    .then(enqueue(0, 0)).then(enqueue(1, 0))
    .then(pollWaiter(0)).then(pollWaiter(1))
    .expect(s.flight == 0 and s.phases.get(0) == Sleeping and
            s.phases.get(1) == Sleeping and safety)
    .then(grantCredit)
    .expect(s.credit == 1 and s.phases.get(0) == Runnable and
            s.phases.get(1) == Sleeping and safety)
    .then(dropWaiter(1))
    .expect(s.phases.get(1) == Cancelled and s.phases.get(0) == Runnable and
            s.flight == 0 and s.openStarts == 1 and s.cancelledOpens == 0 and safety)
    .then(pollWaiter(0))
    .expect(s.opened == List({ waiter: 0, stream: 1 }) and
            s.credit == 0 and s.flight == -1 and safety)

  // Dropping the last waiter cancels the in-flight open without consuming
  // the granted credit; a later waiter starts a fresh open attempt.
  run dropLastTest = init
    .then(enqueue(0, 0)).then(pollWaiter(0))
    .expect(s.flight == 0 and s.openStarts == 1 and
            s.phases.get(0) == Sleeping and safety)
    .then(grantCredit)
    .expect(s.credit == 1 and s.phases.get(0) == Runnable and safety)
    .then(dropWaiter(0))
    .expect(s.phases.get(0) == Cancelled and s.flight == -1 and
            s.credit == 1 and s.cancelledOpens == 1 and s.openStarts == 1 and
            s.opened == List() and safety)
    .then(enqueue(1, 0)).then(pollWaiter(1))
    .expect(s.opened == List({ waiter: 1, stream: 1 }) and
            s.openStarts == 2 and s.cancelledOpens == 1 and
            s.credit == 0 and s.flight == -1 and safety)

  // A woken head delays its next poll; a higher priority waiter takes the
  // credit first, and the delayed head remains runnable for the next credit.
  run delayedPollTest = init
    .then(enqueue(0, -1)).then(pollWaiter(0))
    .expect(s.flight == 0 and s.phases.get(0) == Sleeping and safety)
    .then(grantCredit)
    .expect(s.credit == 1 and s.phases.get(0) == Runnable and safety)
    .then(enqueue(1, 1)).then(pollWaiter(1))
    .expect(s.opened == List({ waiter: 1, stream: 1 }) and
            s.credit == 0 and s.phases.get(0) == Runnable and
            s.phases.get(1) == Opened and s.flight == -1 and safety)
    .then(pollWaiter(0))
    .expect(s.phases.get(0) == Sleeping and s.flight == 0 and
            s.openStarts == 2 and safety)
    .then(grantCredit).then(pollWaiter(0))
    .expect(s.opened == List({ waiter: 1, stream: 1 }, { waiter: 0, stream: 2 }) and
            s.openStarts == 2 and safety)

  // A woken head drops before its delayed poll; Drop hands the wake to the
  // next sleeping waiter, which reuses the same in-flight open.
  run wakeHandoffTest = init
    .then(enqueue(0, 0)).then(enqueue(1, 0))
    .then(pollWaiter(0)).then(pollWaiter(1))
    .then(grantCredit)
    .expect(s.credit == 1 and s.phases.get(0) == Runnable and
            s.phases.get(1) == Sleeping and safety)
    .then(dropWaiter(0))
    .expect(s.phases.get(0) == Cancelled and s.phases.get(1) == Runnable and
            s.flight == 0 and s.openStarts == 1 and s.cancelledOpens == 0 and
            s.credit == 1 and safety)
    .then(pollWaiter(1))
    .expect(s.opened == List({ waiter: 1, stream: 1 }) and
            s.openStarts == 1 and s.flight == -1 and s.credit == 0 and safety)

  // A never-polled waiter has the noop waker; wakeFirst drops that wake, but
  // its mandatory first poll still runs (the task starts runnable).
  run noopWakerTest = init
    .then(enqueue(0, 0)).then(enqueue(1, 0))
    .then(pollWaiter(0)).then(grantCredit).then(pollWaiter(0))
    .expect(s.opened == List({ waiter: 0, stream: 1 }) and
            s.phases.get(1) == Runnable and s.wakers.get(1) == Noop and
            s.waiting == Set(1) and safety)
    .then(pollWaiter(1))
    .expect(s.phases.get(1) == Sleeping and s.wakers.get(1) == Real and
            s.flight == 1 and s.openStarts == 2 and safety)
    .then(grantCredit).then(pollWaiter(1))
    .expect(s.opened == List({ waiter: 0, stream: 1 }, { waiter: 1, stream: 2 }) and
            safety)

  // A high-priority waiter enqueues before credit, so the original head is
  // woken and re-polls while outranked. The new head drops before its first
  // poll; Drop still wakes the original head (whose real waker was refreshed
  // by its Pending poll), which then finishes with the credit.
  run outrankedRepollDropTest = init
    .then(enqueue(0, 0)).then(pollWaiter(0))
    .expect(s.flight == 0 and s.openStarts == 1 and
            s.phases.get(0) == Sleeping and safety)
    .then(enqueue(1, 1))
    .expect(s.phases.get(1) == Runnable and s.wakers.get(1) == Noop and
            headOf(s) == 1 and safety)
    .then(grantCredit)
    .expect(s.credit == 1 and s.flight == 0 and
            s.phases.get(0) == Runnable and s.phases.get(1) == Runnable and safety)
    .then(pollWaiter(0))
    .expect(s.phases.get(0) == Sleeping and s.wakers.get(0) == Real and
            s.phases.get(1) == Runnable and s.flight == 0 and s.credit == 1 and
            s.openStarts == 1 and safety)
    .then(dropWaiter(1))
    .expect(s.phases.get(1) == Cancelled and s.waiting == Set(0) and
            s.phases.get(0) == Runnable and s.flight == 0 and s.credit == 1 and
            s.openStarts == 1 and s.cancelledOpens == 0 and safety)
    .then(pollWaiter(0))
    .expect(s.opened == List({ waiter: 0, stream: 1 }) and
            s.phases.get(0) == Opened and s.flight == -1 and s.credit == 0 and
            s.openStarts == 1 and safety)
}

// expect: ok
module stream_open_queue_current {
  import stream_open_queue(
    ORDER_BY_RANK = true,
    WAKE_NEXT_ON_DROP = true,
    CREDIT_WAKES = true,
  ).*
}

// expect: violation
module stream_open_queue_without_order_by_rank {
  import stream_open_queue(
    ORDER_BY_RANK = false,
    WAKE_NEXT_ON_DROP = true,
    CREDIT_WAKES = true,
  ).*
}

// expect: violation
module stream_open_queue_without_wake_next_on_drop {
  import stream_open_queue(
    ORDER_BY_RANK = true,
    WAKE_NEXT_ON_DROP = false,
    CREDIT_WAKES = true,
  ).*
}

// expect: violation
module stream_open_queue_without_credit_wake {
  import stream_open_queue(
    ORDER_BY_RANK = true,
    WAKE_NEXT_ON_DROP = true,
    CREDIT_WAKES = false,
  ).*
}

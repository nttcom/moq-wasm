// A model of `NamespaceWatchers` and `NamespaceEventReceiver`
// (crates/moqt/src/modules/moqt/domains/namespace_watchers.rs).
//
// Code mapping (actions are one lock hold / one stretch between awaits):
// - `watch`: `NamespaceWatchers::watch` creates a `Watcher` with an empty
//   queue. If the registry's sticky `closed` flag is set, it marks the
//   queue closed and leaves the watcher unregistered; otherwise it appends
//   the watcher to the watcher list.
// - `notify(active)`: `NamespaceWatchers::handle` for PUBLISH_NAMESPACE
//   (after `handler.ok().await`, which is not modeled) or
//   PUBLISH_NAMESPACE_DONE. It iterates the registered watchers, and for
//   each matching prefix calls `CoalescingQueue::push` and
//   `Notify::notify_waiters`. `push` updates the pending state in place when
//   the namespace is already queued (first-pending order, latest `active`),
//   appends it otherwise, and ignores a closed queue.
// - `recv`: one iteration of `NamespaceEventReceiver::recv`: creates the
//   `Notified` future before locking the queue, pops one event if any,
//   returns `None` (`Ended`) if closed and empty, otherwise awaits. The
//   Tokio `notify_waiters` guarantee captured by the model is that a future
//   created before the check sees any later `notify_waiters` call, even if
//   it has not been polled yet; a notification between the check and the
//   future's creation would be lost. This is modeled by `recv` moving a
//   waiting receiver to `Waiting` (current code) or, with
//   `CAPTURE_BEFORE_CHECK = false`, to `Uncaptured` first, with
//   `recvCapture` creating the future afterwards. `recvResume` is the loop
//   iteration after a wakeup.
// - `sessionEnd`: `NamespaceWatchers::close` (called by `Routes::end`): sets
//   the sticky registry `closed` flag, drains the registered list, sets each
//   queue's `closed` flag and calls `notify_waiters`. It keeps pending
//   events (`order`/`active`), which a receiver still drains in order before
//   `recv` returns `None`.
// - `closeReceiver`: `NamespaceEventReceiver::close`: unregisters the
//   watcher, replaces its queue with a closed empty one (dropping pending
//   events) and calls `notify_waiters`. It can be called after a session
//   end and then drops the events the session end preserved.
// - `dropReceiver`: `Drop for NamespaceEventReceiver`: removes the watcher
//   from the list. The receiver is gone, so its queue is unreachable; the
//   model clears it without setting `closed` and without a wakeup. Dropping
//   while a `recv` borrow is live is impossible in Rust, so `dropReceiver`
//   only runs while the receiver is idle.
//
//
// Prefixes: watcher 0 watches ["room"] and receives namespaces 0
// ["room", "alice"] and 1 ["room", "bob"]; watcher 1 watches ["other"] and
// receives namespace 2 ["other", "x"]. A notification before `watch` or to a
// nonmatching watcher queues nothing.
//
// Bounds and abstractions: at most two watcher instances (one registration
// each; no re-registration after Drop), three namespaces, and at most
// `MAX_OUTPUTS` recorded `recv` results per watcher so TLC stays finite.
// The mutex poisoning, the `handler.ok().await` before notifying,
// `AnnouncedNamespaces` keeping back an end that leaves the namespace
// announced, the
// client `NamespaceWatch`/`TrackWatch` UNSUBSCRIBE on drop, two concurrent
// `recv` calls on one receiver, and a cancelled `recv` future are not
// modeled.
//
// Check (from docs/architecture/moqt/models, Java 21+):
//   npx -y @informalsystems/quint@0.34.0 typecheck namespace_watchers.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main=namespace_watchers_current namespace_watchers.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main=namespace_watchers_current --invariant=safety --max-samples=10000 --max-steps=20 --seed=1 namespace_watchers.qnt
//   ./check.sh namespace_watchers.qnt
// and likewise for the other instances at the end of the file.

module namespace_watchers {
  // Guard the code relies on: capture the Notify generation before checking
  // the queue. Off models moving `notified()` after the check.
  const CAPTURE_BEFORE_CHECK: bool
  // Guard: `CoalescingQueue::push` updates an already pending namespace
  // instead of appending it again.
  const COALESCE_PENDING: bool
  // Guard: `notify` only queues for matching prefixes.
  const MATCH_PREFIX: bool

  pure val WATCHERS = Set(0, 1)
  pure val NAMESPACES = Set(0, 1, 2)
  pure val MAX_OUTPUTS = 2

  // Namespace 0 = ["room", "alice"], 1 = ["room", "bob"], 2 = ["other", "x"].
  // Watcher 0 prefix ["room"], watcher 1 prefix ["other"].
  pure def matches(w: int, n: int): bool =
    (w == 0 and (n == 0 or n == 1)) or (w == 1 and n == 2)

  pure def key(w: int, n: int): int = w * 10 + n

  pure def ofWatcher(key: int, w: int): bool =
    key >= w * 10 and key < w * 10 + 10

  pure def removeWatcherKeys(m: int -> bool, w: int): int -> bool =
    m.keys().filter(k => not(ofWatcher(k, w))).mapBy(k => m.get(k))

  type Receiver = Absent | Live | Dropped

  type Recv =
    | Idle
    | Uncaptured // checked empty/open, notified() not yet created
    | Waiting   // awaiting the future created before the check
    | Runnable  // woken by notify_waiters

  type Output =
    | Got({ ns: int, active: bool })
    | Ended

  type State = {
    receiver: int -> Receiver,
    // NamespaceWatchers.registry.closed, sticky once close runs.
    registryClosed: bool,
    // in NamespaceWatchers.watchers
    registered: int -> bool,
    // CoalescingQueue.closed
    closed: int -> bool,
    // CoalescingQueue.order (namespace IDs)
    order: int -> List[int],
    // CoalescingQueue.active, keyed by key(w, namespace)
    active: int -> bool,
    recv: int -> Recv,
    // Observable results of recv calls.
    outputs: int -> List[Output],
    // Ghost: latest `active` notified for each matching namespace while
    // this watcher was registered, keyed by key(w, namespace).
    latest: int -> bool,
    // Ghost: expected pending namespaces in first-pending order.
    pendingGhost: int -> List[int],
    // Ghost: Got outputs expected so far, in delivery order.
    deliveredGhost: int -> List[Output],
  }

  var s: State

  action init = s' = {
    receiver: WATCHERS.mapBy(_ => Absent),
    registryClosed: false,
    registered: WATCHERS.mapBy(_ => false),
    closed: WATCHERS.mapBy(_ => false),
    order: WATCHERS.mapBy(_ => List()),
    active: Map(),
    recv: WATCHERS.mapBy(_ => Idle),
    outputs: WATCHERS.mapBy(_ => List()),
    latest: Map(),
    pendingGhost: WATCHERS.mapBy(_ => List()),
    deliveredGhost: WATCHERS.mapBy(_ => List()),
  }

  pure def inList(xs: List[int], x: int): bool =
    xs.indices().exists(i => xs[i] == x)

  pure def distinctList(xs: List[int]): bool =
    xs.indices().forall(i =>
      xs.indices().forall(j => i != j implies xs[i] != xs[j]))

  pure def popFront(st: State, w: int): State = {
    val ord = st.order.get(w)
    val ns = ord.head()
    val k = key(w, ns)
    val act = st.active
    val flag = if (act.keys().contains(k)) act.get(k) else true
    {
      ...st,
      order: st.order.set(w, ord.tail()),
      active: act.keys().filter(x => x != k).mapBy(x => act.get(x)),
      recv: st.recv.set(w, Idle),
      outputs: st.outputs.set(w, st.outputs.get(w).append(Got({ ns: ns, active: flag }))),
    }
  }

  pure def endRecv(st: State, w: int): State = {
    ...st,
    recv: st.recv.set(w, Idle),
    outputs: st.outputs.set(w, st.outputs.get(w).append(Ended)),
  }

  pure def recordOutput(before: State, w: int, after: State): State =
    if (after.outputs.get(w).length() == before.outputs.get(w).length()) after
    else {
      val out = after.outputs.get(w)[after.outputs.get(w).length() - 1]
      match out {
      | Ended => after
      | Got(_) =>
          if (before.pendingGhost.get(w).length() == 0) after
          else {
            val ns = before.pendingGhost.get(w).head()
            val k = key(w, ns)
            val act = if (before.latest.keys().contains(k)) before.latest.get(k) else true
            {
              ...after,
              pendingGhost: after.pendingGhost.set(w, before.pendingGhost.get(w).tail()),
              deliveredGhost: after.deliveredGhost.set(
                w,
                after.deliveredGhost.get(w).append(Got({ ns: ns, active: act }))),
            }
          }
      }
    }

  pure def checkQueue(st: State, w: int, ifEmpty: Recv): State =
    if (st.order.get(w).length() > 0) popFront(st, w)
    else if (st.closed.get(w)) endRecv(st, w)
    else { ...st, recv: st.recv.set(w, ifEmpty) }

  action watch(w: int): bool = all {
    WATCHERS.contains(w),
    s.receiver.get(w) == Absent,
    s' = {
      ...s,
      receiver: s.receiver.set(w, Live),
      registered: s.registered.set(w, not(s.registryClosed)),
      closed: s.closed.set(w, s.registryClosed),
      order: s.order.set(w, List()),
      active: removeWatcherKeys(s.active, w),
      recv: s.recv.set(w, Idle),
      outputs: s.outputs.set(w, List()),
      latest: removeWatcherKeys(s.latest, w),
      pendingGhost: s.pendingGhost.set(w, List()),
      deliveredGhost: s.deliveredGhost.set(w, List()),
    },
  }

  action notify(n: int, flag: bool): bool = all {
    NAMESPACES.contains(n),
    s' = WATCHERS.fold(s, (st, w) => {
      val k = key(w, n)
      val matched = if (MATCH_PREFIX) matches(w, n) else true
      if (st.registered.get(w) and st.receiver.get(w) == Live and matched) {
        val nextOrd = if (st.closed.get(w)) st.order.get(w)
          else if (COALESCE_PENDING and st.active.keys().contains(k)) st.order.get(w)
          else st.order.get(w).append(n)
        val nextActive = if (st.closed.get(w)) st.active else st.active.put(k, flag)
        val nextLatest = if (st.closed.get(w)) st.latest else st.latest.put(k, flag)
        val ghostOrd = st.pendingGhost.get(w)
        val nextGhost = if (st.closed.get(w)) ghostOrd
          else if (inList(ghostOrd, n)) ghostOrd
          else ghostOrd.append(n)
        {
          ...st,
          order: st.order.set(w, nextOrd),
          active: nextActive,
          latest: nextLatest,
          pendingGhost: st.pendingGhost.set(w, nextGhost),
          recv: st.recv.set(w,
            if (st.recv.get(w) == Waiting) Runnable else st.recv.get(w)),
        }
      } else st
    }),
  }

  pure def endWatcher(st: State, w: int): State =
    if (st.registered.get(w)) {
      ...st,
      registered: st.registered.set(w, false),
      closed: st.closed.set(w, true),
      recv: st.recv.set(w,
        if (st.recv.get(w) == Waiting) Runnable else st.recv.get(w)),
    } else st

  action sessionEnd = all {
    s' = WATCHERS.fold({ ...s, registryClosed: true }, (st, w) => endWatcher(st, w)),
  }

  action closeReceiver(w: int): bool = all {
    WATCHERS.contains(w),
    s.receiver.get(w) == Live,
    s' = {
      ...s,
      registered: s.registered.set(w, false),
      closed: s.closed.set(w, true),
      order: s.order.set(w, List()),
      active: removeWatcherKeys(s.active, w),
      pendingGhost: s.pendingGhost.set(w, List()),
      recv: s.recv.set(w,
        if (s.recv.get(w) == Waiting) Runnable else s.recv.get(w)),
    },
  }

  action dropReceiver(w: int): bool = all {
    WATCHERS.contains(w),
    s.receiver.get(w) == Live,
    s.recv.get(w) == Idle,
    s' = {
      ...s,
      receiver: s.receiver.set(w, Dropped),
      registered: s.registered.set(w, false),
      order: s.order.set(w, List()),
      active: removeWatcherKeys(s.active, w),
      latest: removeWatcherKeys(s.latest, w),
      pendingGhost: s.pendingGhost.set(w, List()),
    },
  }

  action recv(w: int): bool = all {
    WATCHERS.contains(w),
    s.receiver.get(w) == Live,
    s.recv.get(w) == Idle,
    s.outputs.get(w).length() < MAX_OUTPUTS,
    val afterRecv = if (CAPTURE_BEFORE_CHECK)
      checkQueue(s, w, Waiting)
    else
      checkQueue(s, w, Uncaptured)
    s' = recordOutput(s, w, afterRecv),
  }

  action recvCapture(w: int): bool = all {
    WATCHERS.contains(w),
    s.receiver.get(w) == Live,
    s.recv.get(w) == Uncaptured,
    s' = { ...s, recv: s.recv.set(w, Waiting) },
  }

  action recvResume(w: int): bool = all {
    WATCHERS.contains(w),
    s.receiver.get(w) == Live,
    s.recv.get(w) == Runnable,
    s.outputs.get(w).length() < MAX_OUTPUTS,
    val afterRecv = if (CAPTURE_BEFORE_CHECK)
      checkQueue(s, w, Waiting)
    else
      checkQueue(s, w, Uncaptured)
    s' = recordOutput(s, w, afterRecv),
  }

  action step = {
    nondet w = WATCHERS.oneOf()
    nondet n = NAMESPACES.oneOf()
    nondet flag = Set(true, false).oneOf()
    any {
      watch(w),
      notify(n, flag),
      sessionEnd,
      closeReceiver(w),
      dropReceiver(w),
      recv(w),
      recvCapture(w),
      recvResume(w),
    }
  }

  // `step` for the model-based test: session end and receiver teardown end a
  // trace early, so they have low weight and watch/notify/recv/resume are
  // repeated. Notify and session end only run when they can change state.
  action traceStep = {
    nondet w = WATCHERS.oneOf()
    nondet n = NAMESPACES.oneOf()
    nondet flag = Set(true, false).oneOf()
    any {
      watch(w), watch(w), watch(w), watch(w),
      all {
        WATCHERS.exists(x => s.registered.get(x) and s.receiver.get(x) == Live),
        notify(n, flag),
      },
      all {
        WATCHERS.exists(x => s.registered.get(x) and s.receiver.get(x) == Live),
        notify(n, flag),
      },
      all {
        WATCHERS.exists(x => s.registered.get(x) and s.receiver.get(x) == Live),
        notify(n, flag),
      },
      all {
        WATCHERS.exists(x => s.registered.get(x) and s.receiver.get(x) == Live),
        notify(n, flag),
      },
      all {
        WATCHERS.exists(x => s.registered.get(x) and s.receiver.get(x) == Live),
        notify(n, flag),
      },
      all {
        WATCHERS.exists(x => s.registered.get(x) and s.receiver.get(x) == Live),
        notify(n, flag),
      },
      all {
        WATCHERS.exists(x => s.registered.get(x) and s.receiver.get(x) == Live),
        notify(n, flag),
      },
      all {
        WATCHERS.exists(x => s.registered.get(x) and s.receiver.get(x) == Live),
        notify(n, flag),
      },
      all { not(s.registryClosed), sessionEnd },
      closeReceiver(w), closeReceiver(w),
      dropReceiver(w), dropReceiver(w),
      recv(w), recv(w), recv(w), recv(w),
      recv(w), recv(w), recv(w), recv(w),
      recvCapture(w),
      recvResume(w), recvResume(w), recvResume(w), recvResume(w),
      recvResume(w), recvResume(w), recvResume(w), recvResume(w),
    }
  }

  def pendingConsistent(w: int): bool = {
    val ord = s.order.get(w)
    val act = s.active
    and {
      distinctList(ord),
      ord.indices().forall(i => act.keys().contains(key(w, ord[i]))),
      act.keys().filter(k => ofWatcher(k, w)).forall(k =>
        ord.indices().exists(i => key(w, ord[i]) == k)),
      // Independent ghost: every pending entry holds the latest state that
      // reached this watcher.
      ord.indices().forall(i =>
        act.get(key(w, ord[i])) == s.latest.get(key(w, ord[i]))),
    }
  }

  def pendingOrderMatchesGhost(w: int): bool =
    s.order.get(w) == s.pendingGhost.get(w)

  def gotOutputs(w: int): List[Output] =
    s.outputs.get(w).select(o => match o {
    | Got(_) => true
    | Ended => false
    })

  def fifoDeliveryMatchesGhost(w: int): bool =
    gotOutputs(w) == s.deliveredGhost.get(w)

  def endedOnlyWhenNothingPending(w: int): bool =
    val ended = s.outputs.get(w).indices().exists(i => match s.outputs.get(w)[i] {
    | Ended => true
    | Got(_) => false
    })
    not(ended) or s.pendingGhost.get(w).length() == 0

  def outputMatchesPrefix(w: int): bool =
    s.outputs.get(w).indices().forall(i =>
      match s.outputs.get(w)[i] {
      | Got(ev) => matches(w, ev.ns)
      | Ended => true
      })

  def prefixSafe(w: int): bool = and {
    s.order.get(w).indices().forall(i => matches(w, s.order.get(w)[i])),
    outputMatchesPrefix(w),
  }

  def outputsClosedOrder(w: int): bool = {
    val outs = s.outputs.get(w)
    outs.indices().forall(i =>
      outs[i] == Ended implies
        outs.indices().forall(j => j > i implies outs[j] == Ended))
  }

  def lifecycle(w: int): bool = {
    val receiver = s.receiver.get(w)
    and {
      receiver == Absent implies and {
        not(s.registered.get(w)),
        not(s.closed.get(w)),
        s.order.get(w).length() == 0,
        s.active.keys().filter(k => ofWatcher(k, w)).size() == 0,
        s.recv.get(w) == Idle,
        s.outputs.get(w).length() == 0,
      },
      receiver == Live implies and {
        s.registered.get(w) implies not(s.closed.get(w)),
        not(s.registered.get(w)) implies s.closed.get(w),
      },
      receiver == Dropped implies and {
        not(s.registered.get(w)),
        s.order.get(w).length() == 0,
        s.active.keys().filter(k => ofWatcher(k, w)).size() == 0,
        s.recv.get(w) == Idle,
      },
      s.recv.get(w) == Uncaptured implies not(CAPTURE_BEFORE_CHECK),
    }
  }

  // Once the registry is closed no watcher can be registered or open again.
  def registryClosedExcludesOpenWatchers: bool =
    not(s.registryClosed) or
      WATCHERS.forall(w => not(s.registered.get(w)))

  // A parked receiver only waits while its queue is empty and open; any
  // notify/close while waiting moves it to Runnable. This fails when a
  // notification lands between the check and future creation.
  def noLostWake(w: int): bool =
    s.recv.get(w) != Waiting or
      (s.order.get(w).length() == 0 and not(s.closed.get(w)))

  def wokenReady(w: int): bool =
    s.recv.get(w) != Runnable or
      (s.order.get(w).length() > 0 or s.closed.get(w))

  val safety: bool = and {
    WATCHERS.forall(w => pendingConsistent(w)),
    WATCHERS.forall(w => pendingOrderMatchesGhost(w)),
    WATCHERS.forall(w => fifoDeliveryMatchesGhost(w)),
    WATCHERS.forall(w => endedOnlyWhenNothingPending(w)),
    WATCHERS.forall(w => prefixSafe(w)),
    WATCHERS.forall(w => outputsClosedOrder(w)),
    WATCHERS.forall(w => lifecycle(w)),
    registryClosedExcludesOpenWatchers,
    WATCHERS.forall(w => noLostWake(w)),
    WATCHERS.forall(w => wokenReady(w)),
  }

  // Registration and prefix filtering: an announcement before `watch` and
  // one to another prefix queue nothing; a matching one wakes a waiting recv.
  run prefixAndWakeTest = init
    .then(notify(0, true))
    .then(watch(0))
    .then(recv(0))
    .expect(s.recv.get(0) == Waiting and s.order.get(0) == List() and
            s.outputs.get(0) == List() and safety)
    .then(notify(2, true))
    .expect(s.recv.get(0) == Waiting and s.order.get(0) == List() and safety)
    .then(notify(1, true))
    .expect(s.recv.get(0) == Runnable and s.order.get(0) == List(1) and safety)
    .then(recvResume(0))
    .expect(s.recv.get(0) == Idle and s.outputs.get(0) == List(Got({ ns: 1, active: true })) and
            s.order.get(0) == List() and safety)

  // Coalescing keeps first-pending order and the latest state; session end
  // preserves pending events and drains them before recv returns None.
  run coalesceAndSessionEndTest = init
    .then(watch(0))
    .then(notify(0, true))
    .then(notify(1, true))
    .then(notify(0, false))
    .expect(s.order.get(0) == List(0, 1) and
            s.active.get(key(0, 0)) == false and
            s.active.get(key(0, 1)) == true and safety)
    .then(sessionEnd)
    .expect(s.registered.get(0) == false and s.closed.get(0) == true and
            s.order.get(0) == List(0, 1) and safety)
    .then(recv(0))
    .expect(s.outputs.get(0) == List(Got({ ns: 0, active: false })) and
            s.order.get(0) == List(1) and safety)
    .then(recv(0))
    .expect(s.outputs.get(0) == List(Got({ ns: 0, active: false }), Got({ ns: 1, active: true })) and
            s.order.get(0) == List() and safety)

  // A watch created after session end is born closed and unregistered:
  // notifications queue nothing and recv returns None.
  run watchAfterSessionEndTest = init
    .then(sessionEnd)
    .expect(s.registryClosed and safety)
    .then(watch(0))
    .expect(s.receiver.get(0) == Live and not(s.registered.get(0)) and
            s.closed.get(0) and safety)
    .then(notify(0, true))
    .expect(s.order.get(0) == List() and safety)
    .then(recv(0))
    .expect(s.outputs.get(0) == List(Ended) and safety)

  // Session end wakes a waiting recv; the drained queue ends with None.
  run sessionEndWakesWaitingTest = init
    .then(watch(0))
    .then(recv(0))
    .expect(s.recv.get(0) == Waiting and safety)
    .then(sessionEnd)
    .expect(s.recv.get(0) == Runnable and s.closed.get(0) == true and safety)
    .then(recvResume(0))
    .expect(s.outputs.get(0) == List(Ended) and s.recv.get(0) == Idle and safety)

  // Explicit close drops pending events and returns None.
  run explicitCloseDropsPendingTest = init
    .then(watch(0))
    .then(notify(0, true))
    .then(notify(1, true))
    .then(closeReceiver(0))
    .expect(s.registered.get(0) == false and s.closed.get(0) == true and
            s.order.get(0) == List() and safety)
    .then(recv(0))
    .expect(s.outputs.get(0) == List(Ended) and s.recv.get(0) == Idle and safety)

  // Explicit close wakes a waiting recv with None.
  run explicitCloseWakesWaitingTest = init
    .then(watch(0))
    .then(recv(0))
    .expect(s.recv.get(0) == Waiting and safety)
    .then(closeReceiver(0))
    .expect(s.registered.get(0) == false and s.closed.get(0) == true and
            s.order.get(0) == List() and s.recv.get(0) == Runnable and safety)
    .then(recvResume(0))
    .expect(s.outputs.get(0) == List(Ended) and s.recv.get(0) == Idle and safety)

  // Closing a receiver after session end drops the events session end kept.
  run closeAfterSessionEndDropsRemainingTest = init
    .then(watch(0))
    .then(notify(0, true))
    .then(notify(1, true))
    .then(sessionEnd)
    .expect(s.order.get(0) == List(0, 1) and safety)
    .then(recv(0))
    .expect(s.outputs.get(0) == List(Got({ ns: 0, active: true })) and
            s.order.get(0) == List(1) and safety)
    .then(closeReceiver(0))
    .expect(s.order.get(0) == List() and safety)
    .then(recv(0))
    .expect(s.outputs.get(0) == List(Got({ ns: 0, active: true }), Ended) and safety)

  // Drop unregisters without closing or delivering: matching notifications
  // no longer queue for the dropped receiver, and another watcher still gets
  // its own matching events.
  run dropUnregistersTest = init
    .then(watch(0))
    .then(watch(1))
    .then(notify(0, true))
    .then(dropReceiver(0))
    .expect(s.receiver.get(0) == Dropped and s.registered.get(0) == false and
            s.closed.get(0) == false and s.order.get(0) == List() and safety)
    .then(notify(1, false))
    .expect(s.receiver.get(0) == Dropped and s.order.get(0) == List() and
            s.order.get(1) == List() and safety)
    .then(notify(2, true))
    .expect(s.order.get(1) == List(2) and safety)
    .then(recv(1))
    .expect(s.outputs.get(1) == List(Got({ ns: 2, active: true })) and safety)

  // A notification wakes a waiting recv once; coalescing after the wake
  // keeps one pending entry with the latest state.
  run wakeOnceTest = init
    .then(watch(0))
    .then(recv(0))
    .then(notify(0, true))
    .then(notify(0, false))
    .expect(s.recv.get(0) == Runnable and s.order.get(0) == List(0) and
            s.active.get(key(0, 0)) == false and safety)
    .then(recvResume(0))
    .expect(s.outputs.get(0) == List(Got({ ns: 0, active: false })) and safety)
}

// expect: ok
// mbt: modules::moqt::domains::namespace_watchers::model_based_tests::the_code_follows_every_trace_of_the_model --step traceStep
module namespace_watchers_current {
  import namespace_watchers(
    CAPTURE_BEFORE_CHECK = true,
    COALESCE_PENDING = true,
    MATCH_PREFIX = true,
  ).*
}

// expect: violation
// Negative control: creating the Notified future after the queue check loses
// a notification that lands between them.
module namespace_watchers_without_capture_before_check {
  import namespace_watchers(
    CAPTURE_BEFORE_CHECK = false,
    COALESCE_PENDING = true,
    MATCH_PREFIX = true,
  ).*
}

// expect: violation
// Negative control: appending an already pending namespace duplicates it and
// breaks the coalescing queue invariant.
module namespace_watchers_without_coalescing {
  import namespace_watchers(
    CAPTURE_BEFORE_CHECK = true,
    COALESCE_PENDING = false,
    MATCH_PREFIX = true,
  ).*
}

// expect: violation
// Negative control: ignoring prefixes delivers another watcher's namespace.
module namespace_watchers_without_prefix_filter {
  import namespace_watchers(
    CAPTURE_BEFORE_CHECK = true,
    COALESCE_PENDING = true,
    MATCH_PREFIX = false,
  ).*
}

// A model of the FETCHes this side sends and of the routing of their
// response streams (crates/moqt/src/modules/moqt/):
// - domains/subscriber/fetch.rs: `send_fetch_request` reserves the Request
//   ID (`reserved`), runs `register_pending_fetch` (`registerSender`: the
//   connection's `fetch_notification_map`; `registerReceiver`: the session's
//   `fetch_receiver_map`) and writes FETCH with `send_request` (`write`).
//   `fetch_answered` takes the answer the control receive task left in the
//   oneshot (`reply`) and keeps the `PendingFetch` on FETCH_OK (`keep`); a
//   `PendingFetch` dropped before runs `remove_pending_fetch` (`dropGuard`:
//   the connection's map; `finishRemoval`: the session's). `fetch_cancel`
//   (`cancel`) runs `remove_pending_fetch` while the connection is live and
//   only `take_fetch_receiver` after it. `accept_fetch_receiver` runs
//   `take_fetch_receiver` (`take`), then `recv` (`receive`; `abandon` when
//   its future is dropped or `recv` returns None).
// - runtime/dispatch/fetch_notifier.rs: `notify` takes the sender of the
//   stream's Request ID (`route`), then sends the stream to it (`notify`).
// - runtime/tasks/disconnect_watch_task.rs: `end_pending_fetches` (`close`).
// - version/draft18/request_streams/outgoing.rs: a reset or GOAWAY on the
//   FETCH's request stream runs `end_pending_fetch` (`peerEnd`, not in
//   `traceStep`, whose replay is draft-14).
// - domains/session_context.rs: `forget_previous` retires the older
//   connection (`forget`).
//
// From this directory with Java 27 on PATH (including zsh):
//   Q() { npx -y @informalsystems/quint "$@"; }
//   Q typecheck pending_fetch.qnt
//   Q test pending_fetch.qnt
//   Q run pending_fetch.qnt --invariant safety --max-samples=10000 --max-steps=30
//   Q verify pending_fetch.qnt --server-endpoint=localhost:19111 --max-steps=8 --invariant=safety
//
// Two generations, one fresh reservation each, same wire ID 0. Index c
// represents (connection c, 0). Logical IDs are distinct opaque tokens.
// Assume stable ConnectionIds, authentic handles and correlated one-shot
// replies (draft14 by request ID, draft18 by outgoing request stream).
// No forged IDs, reissue, object reads or SessionContext destruction.
// The older connection can drain while the newer one serves requests.
// Each mutex operation is separate. Synchronous code can overlap another
// thread but cannot lose its future between polls. Close is the watcher's
// clear, not a barrier for an already delivered reply or detached sender.
//
// Dropping a handle alone is a stutter: neither map changes. A kept
// receiver is still usable after close, so close alone is not cleanup.
// Explicit cancel removes the logical receiver even after retirement.
// Restrict retirement to the ordering where the close watcher has run.
// A removed receiver's buffered payload is ignored (queued is history
// after removal); no recv can read it unless take already won the race.
//
// Model-based test (domains/subscriber/fetch/model_based_tests.rs): mbt.sh
// replays `traceStep` on a draft-14 client session that moved from its first
// in-memory connection to a second one, each with a server session as the
// peer. The requester, the notifier and the taker wait at each
// `PendingFetchStep` (test_support/pending_fetch_steps.rs) until the test
// releases them. `forget` calls `forget_previous`. The test runs on one
// thread, so it compares the state after the second lock hold of
// `register_pending_fetch` and `remove_pending_fetch`, not between them.
// `queued` is whether the channel holds a stream while the session or a
// taker holds its receiver, and the last such value after.
//
// expect: ok
// mbt: modules::moqt::domains::subscriber::fetch::model_based_tests::the_code_follows_every_trace_of_the_model --step traceStep
module pending_fetch {
  pure val ids = Set(0, 1)
  pure def logical(c) = 1 - c
  pure val empty = -1
  type Slot = { phase: str, closed: bool, sender: int, flight: int,
                queued: int, waiting: bool, accepted: int, delivered: int }
  var slots: int -> Slot
  // Session map: logical ID -> channel owner, independent of the wire map.
  var receivers: int -> int
  var forgotten: bool

  action init = all {
    slots' = ids.mapBy(_ => { phase: "reserved", closed: false, sender: empty,
      flight: empty, queued: empty, waiting: false, accepted: 0, delivered: empty }),
    receivers' = ids.mapBy(_ => empty),
    forgotten' = false,
  }

  action update(c, s, owner) = all {
    slots' = slots.set(c, s),
    receivers' = receivers.set(logical(c), owner),
    forgotten' = forgotten,
  }
  def ownerOf(c) = receivers.get(logical(c))
  action change(c, s) = update(c, s, ownerOf(c))
  action phase(c, before, after) = all {
    slots.get(c).phase == before,
    change(c, slots.get(c).with("phase", after)),
  }

  action registerSender(c) = all {
    slots.get(c).phase == "reserved",
    change(c, { ...slots.get(c), sender: c, phase: "registering" }),
  }
  action registerReceiver(c) = all {
    slots.get(c).phase == "registering",
    update(c, slots.get(c).with("phase", "guarded"), c),
  }
  action write(c) = all { not(slots.get(c).closed), phase(c, "guarded", "sent") }
  action reply(c, ok) = all {
    not(slots.get(c).closed),
    phase(c, "sent", if (ok) "ok" else "error"),
  }
  action keep(c) = phase(c, "ok", "handle")

  // Send failure, rejection, response loss or dropping SentFetch before
  // polling the answer (even after the oneshot received FETCH_OK).
  action dropGuard(c) = {
    val s = slots.get(c)
    all {
      Set("guarded", "sent", "ok", "error").contains(s.phase),
      change(c, { ...s, sender: empty, phase: "removing" }),
    }
  }
  // A successful lookup pins the Arc through both removals. After
  // retirement only the session receiver remains to be removed.
  action cancel(c) = {
    val s = slots.get(c)
    all {
      s.phase == "handle",
      if (c == 0 and forgotten) update(c, s.with("phase", "retiredCancelled"), empty)
      else change(c, { ...s, sender: empty, phase: "removing" }),
    }
  }
  action finishRemoval(c) = all {
    slots.get(c).phase == "removing",
    update(c, slots.get(c).with("phase", "cleaned"), empty),
  }
  action close(c) = all {
    not(slots.get(c).closed),
    change(c, { ...slots.get(c), sender: empty, closed: true }),
  }
  action peerEnd(c) = {
    val s = slots.get(c)
    all {
      Set("sent", "ok", "error", "handle").contains(s.phase),
      change(c, { ...s, sender: empty }),
    }
  }
  action forget = all {
    slots.get(0).closed, not(forgotten),
    forgotten' = true, slots' = slots, receivers' = receivers,
  }

  // A stream can precede FETCH_OK. Missing sender (late or duplicate
  // stream) stops the stream without changing either map.
  action route(c) = {
    val s = slots.get(c)
    all {
      Set("sent", "ok", "error", "handle").contains(s.phase),
      change(c, if (s.sender == empty) s else
        { ...s, sender: empty, flight: s.sender }),
    }
  }
  action notify(c) = {
    val target = slots.get(c).flight
    all {
      target != empty,
      {
        val t = slots.get(target)
        val detached = slots.set(c, slots.get(c).with("flight", empty))
        slots' = if (ownerOf(target) == target or t.waiting)
          detached.set(target, detached.get(target).with("queued", c))
          else detached
      },
      receivers' = receivers, forgotten' = forgotten,
    }
  }
  // Clones may retry accept. Only the map winner can await recv, even
  // across cancellation. A queued value survives sender destruction.
  action take(c) = {
    val s = slots.get(c)
    all {
      s.phase == "handle", ownerOf(c) != empty,
      update(c, s.with("waiting", true), empty),
    }
  }
  action receive(c) = {
    val s = slots.get(c)
    all {
      s.waiting, s.queued != empty,
      change(c, { ...s, waiting: false, accepted: s.accepted + 1,
        delivered: s.queued, queued: empty }),
    }
  }
  // Dropping accept while suspended, or recv returning None on EOF.
  action abandon(c) = all {
    slots.get(c).waiting, change(c, slots.get(c).with("waiting", false)),
  }
  action step = {
    nondet c = ids.oneOf()
    any {
      registerSender(c), registerReceiver(c), write(c), reply(c, true),
      reply(c, false), keep(c), dropGuard(c), cancel(c), finishRemoval(c),
      close(c), peerEnd(c), forget, route(c), notify(c), take(c), receive(c),
      abandon(c), change(c, slots.get(c)),
    }
  }

  // `step` for the model-based test, which runs on one thread: synchronous
  // code runs to its end, so the second lock hold of `register_pending_fetch`
  // and `remove_pending_fetch` comes right after the first. The FETCH
  // proceeds more often than it is dropped, cancelled or closed, or most
  // random traces end it before its stream arrives.
  action traceStep = {
    val midway = ids.filter(c => Set("registering", "removing").contains(slots.get(c).phase))
    if (midway != Set()) {
      nondet c = midway.oneOf()
      any { registerReceiver(c), finishRemoval(c) }
    } else {
      nondet c = ids.oneOf()
      any {
        registerSender(c), registerSender(c), registerSender(c), registerSender(c),
        write(c), write(c), write(c), write(c),
        reply(c, true), reply(c, true), reply(c, true), reply(c, false),
        keep(c), keep(c), keep(c), keep(c),
        route(c), route(c),
        notify(c), notify(c), notify(c), notify(c),
        take(c), take(c), take(c), take(c),
        receive(c), receive(c), receive(c), receive(c),
        dropGuard(c), cancel(c), close(c), forget, abandon(c),
      }
    }
  }

  val routing = ids.forall(c => {
    val s = slots.get(c)
    and {
      ownerOf(c) == empty or ownerOf(c) == c,
      s.sender == empty or s.sender == c,
      s.flight == empty or s.flight == c,
      s.queued == empty or s.queued == c,
      s.delivered == empty or s.delivered == c,
      s.accepted <= 1,
      (s.waiting or s.accepted > 0) implies ownerOf(c) == empty,
      s.phase == "cleaned" implies (s.sender == empty and ownerOf(c) == empty),
    }
  })
  val safety = routing and ids.forall(c =>
    slots.get(c).phase == "retiredCancelled" implies
      (ownerOf(c) == empty and slots.get(c).sender == empty))

  action check(p) = all { assert(p), change(0, slots.get(0)) }
  run retiredCancelTest = init.then(registerSender(0)).then(registerReceiver(0))
    .then(write(0)).then(reply(0, true)).then(close(0)).then(keep(0))
    .then(forget).then(check(ownerOf(0) == 0))
    .then(cancel(0)).then(check(safety and ownerOf(0) == empty))
  run earlyStreamTest = init.then(registerSender(1)).then(registerReceiver(1))
    .then(write(1)).then(route(1)).then(route(1)).then(notify(1))
    .then(reply(1, true)).then(close(1)).then(keep(1)).then(take(1))
    .then(receive(1)).then(check(safety and slots.get(1).accepted == 1))
  run dropTest = init.then(registerSender(0)).then(close(0))
    .then(registerReceiver(0)).then(dropGuard(0)).then(finishRemoval(0))
    .then(check(safety and ownerOf(0) == empty))
  run detachedTest = init.then(registerSender(0)).then(registerReceiver(0))
    .then(write(0)).then(route(0)).then(reply(0, false)).then(dropGuard(0))
    .then(finishRemoval(0)).then(notify(0))
    .then(check(safety and slots.get(0).queued == empty))
  run sameWireTest = init.then(registerSender(0)).then(registerReceiver(0))
    .then(write(0)).then(reply(0, true)).then(keep(0))
    .then(registerSender(1)).then(registerReceiver(1)).then(write(1))
    .then(reply(1, true)).then(keep(1)).then(take(1)).then(route(1))
    .then(cancel(0)).then(notify(1)).then(finishRemoval(0)).then(receive(1))
    .then(check(safety and slots.get(1).delivered == 1 and ownerOf(0) == empty))
  run cancelledWaiterTest = init.then(registerSender(0)).then(registerReceiver(0))
    .then(write(0)).then(reply(0, true)).then(keep(0)).then(take(0))
    .then(route(0)).then(cancel(0)).then(finishRemoval(0))
    .then(notify(0)).then(receive(0))
    .then(check(safety and slots.get(0).accepted == 1))
}

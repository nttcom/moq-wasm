// A model of the subscriber notifications of a client `TrackWriter`
// (crates/moqt/src/modules/client/track_writer.rs) and the `subscriber_watchers`
// map in `Routes` (crates/moqt/src/modules/client/routes.rs):
// `watch_subscribers`, `unwatch_subscribers`, `notify_subscribed`,
// `next_subscriber`, and `Routes::end`.
//
// Each writer holds one semaphore; the map maps a track key to the semaphore
// of the writer currently watching it (`watchers`), while `owner` is a ghost
// of the writer that last registered the track and `closed`/`permits` model
// the semaphore. One action is one synchronous table/semaphore operation
// (`createWriter`, `dropWriter`, `notify`, `endRoutes`) or one call to
// `next_subscriber` (`callNext`, including returning immediately or parking in
// `waiting`) or one wakeup (`wake`). A permit count of 0..MAX_PERMITS is kept
// per writer; `delivered` counts permits added to its semaphore, so while the
// writer is open `permits + trueCalls == delivered`. Calls per writer are
// bounded by MAX_CALLS; up to two writers and two tracks (ids 0..1).
//
// Switches:
// - NOTIFY_KEYED: `notify_subscribed` wakes only the map entry for that track
//   (true in the code). Off, it wakes every open live writer.
// - WATCH_CHECKS_ENDED: `watch_subscribers` after `Routes::end` returns a
//   born-closed, unregistered semaphore (true in the code). Off, it registers
//   and opens it.
// - WATCH_CLOSES_REPLACED: inserting a watcher closes the previous writer's
//   semaphore (true in the code). Off, the replaced writer stays open.
// - UNWATCH_PTR_EQ: dropping a writer removes the map entry only while it is
//   still that writer's semaphore (true in the code). Off, it removes a
//   replacement's entry too.
// - END_CLOSES_WATCHERS: `Routes::end` drains the watcher map and closes every
//   registered semaphore (true in the code). Off, it leaves them open.
// - FORGET_PERMIT: `next_subscriber` consumes the permit (true in the code).
//   Off, it returns the permit to the semaphore.
// - CLOSE_WAKES_WAITERS: closing a semaphore wakes a parked `next_subscriber`
//   to `false` (true in the code). Off, the parked call stays waiting.
// - CLOSED_REJECTS_ACQUIRE: a parked/immediate `acquire` on a closed semaphore
//   returns `false` even if permits remain (true in the code). Off, it can
//   return `true`.
//
// Check (from docs/architecture/moqt/models, Java 21+):
//   npx -y @informalsystems/quint@0.34.0 typecheck client_track_writer.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main=client_track_writer_tests client_track_writer.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main=client_track_writer_current --invariant=safety --max-samples=10000 --seed=1 client_track_writer.qnt
//   ./check.sh client_track_writer.qnt
//
// models: crates/moqt/src/modules/client/track_writer.rs
// models: crates/moqt/src/modules/client/routes.rs
module client_track_writer {
  const NOTIFY_KEYED: bool
  const WATCH_CHECKS_ENDED: bool
  const WATCH_CLOSES_REPLACED: bool
  const UNWATCH_PTR_EQ: bool
  const END_CLOSES_WATCHERS: bool
  const FORGET_PERMIT: bool
  const CLOSE_WAKES_WAITERS: bool
  const CLOSED_REJECTS_ACQUIRE: bool

  pure val WRITERS = Set(0, 1)
  pure val TRACKS = Set(0, 1)
  pure val NO_WRITER = -1
  pure val MAX_PERMITS = 2
  pure val MAX_CALLS = 2

  type State = {
    ended: bool,
    created: int -> bool,
    live: int -> bool,
    trackOf: int -> int,
    closed: int -> bool,
    permits: int -> int,
    delivered: int -> int,
    calls: int -> int,
    trueCalls: int -> int,
    waiting: int -> bool,
    wrongDelivered: int -> int,
    trueAfterClose: int -> bool,
    watchers: int -> int,
    owner: int -> int,
  }

  var s: State

  action init = s' = {
    ended: false,
    created: WRITERS.mapBy(_ => false),
    live: WRITERS.mapBy(_ => false),
    trackOf: WRITERS.mapBy(_ => 0),
    closed: WRITERS.mapBy(_ => false),
    permits: WRITERS.mapBy(_ => 0),
    delivered: WRITERS.mapBy(_ => 0),
    calls: WRITERS.mapBy(_ => 0),
    trueCalls: WRITERS.mapBy(_ => 0),
    waiting: WRITERS.mapBy(_ => false),
    wrongDelivered: WRITERS.mapBy(_ => 0),
    trueAfterClose: WRITERS.mapBy(_ => false),
    watchers: TRACKS.mapBy(_ => NO_WRITER),
    owner: TRACKS.mapBy(_ => NO_WRITER),
  }

  pure def closeWriter(st: State, w: int): State =
    if (st.closed.get(w)) st
    else {
      val wake = st.waiting.get(w) and CLOSE_WAKES_WAITERS
      {
        ...st,
        closed: st.closed.set(w, true),
        waiting: st.waiting.set(w, if (wake) false else st.waiting.get(w)),
        calls: if (wake) st.calls.set(w, st.calls.get(w) + 1) else st.calls,
      }
    }

  pure def deliver(st: State, w: int, wrong: bool): State = {
    ...st,
    permits: st.permits.set(w, st.permits.get(w) + 1),
    delivered: st.delivered.set(w, st.delivered.get(w) + 1),
    wrongDelivered:
      if (wrong) st.wrongDelivered.set(w, st.wrongDelivered.get(w) + 1)
      else st.wrongDelivered,
  }

  // `TrackWriter::new` -> `Routes::watch_subscribers`.
  action createWriter(w, t) = all {
    WRITERS.contains(w),
    TRACKS.contains(t),
    not(s.created.get(w)),
    val bornClosed = s.ended and WATCH_CHECKS_ENDED
    val old = s.watchers.get(t)
    val base = {
      ...s,
      created: s.created.set(w, true),
      live: s.live.set(w, true),
      trackOf: s.trackOf.set(w, t),
      closed: s.closed.set(w, bornClosed),
      permits: s.permits.set(w, 0),
      delivered: s.delivered.set(w, 0),
      calls: s.calls.set(w, 0),
      trueCalls: s.trueCalls.set(w, 0),
      waiting: s.waiting.set(w, false),
      wrongDelivered: s.wrongDelivered.set(w, 0),
      trueAfterClose: s.trueAfterClose.set(w, false),
    }
    val withOldClosed =
      if (not(bornClosed) and old != NO_WRITER and WATCH_CLOSES_REPLACED)
        closeWriter(base, old)
      else base
    s' = if (bornClosed)
      withOldClosed
    else {
      ...withOldClosed,
      watchers: withOldClosed.watchers.set(t, w),
      owner: withOldClosed.owner.set(t, w),
    },
  }

  // `Drop for TrackWriter` -> `Routes::unwatch_subscribers`.
  action dropWriter(w) = all {
    WRITERS.contains(w),
    s.live.get(w),
    not(s.waiting.get(w)),
    val t = s.trackOf.get(w)
    val sameWatcher = s.watchers.get(t) == w
    val removeEntry =
      sameWatcher or (not(UNWATCH_PTR_EQ) and s.watchers.get(t) != NO_WRITER)
    s' = {
      ...s,
      live: s.live.set(w, false),
      watchers: if (removeEntry) s.watchers.set(t, NO_WRITER) else s.watchers,
      owner: if (s.owner.get(t) == w) s.owner.set(t, NO_WRITER) else s.owner,
    },
  }

  // `Routes::notify_subscribed`.
  action notify(t) = all {
    TRACKS.contains(t),
    val keyed = {
      val w = s.watchers.get(t)
      if (w != NO_WRITER and s.live.get(w) and not(s.closed.get(w)) and
          s.permits.get(w) < MAX_PERMITS)
        deliver(s, w, false)
      else s
    }
    val everyWriter = WRITERS.fold(s, (st, w) =>
      if (st.live.get(w) and not(st.closed.get(w)) and
          st.permits.get(w) < MAX_PERMITS)
        deliver(st, w, st.trackOf.get(w) != t)
      else st)
    s' = if (NOTIFY_KEYED) keyed else everyWriter,
  }

  // `TrackWriter::next_subscriber` -> `subscribers.acquire().await`.
  action callNext(w) = all {
    WRITERS.contains(w),
    s.live.get(w),
    not(s.waiting.get(w)),
    s.calls.get(w) < MAX_CALLS,
    val closedNow = s.closed.get(w)
    val hasPermit = s.permits.get(w) > 0
    val consume = {
      ...s,
      permits:
        s.permits.set(w, if (FORGET_PERMIT) s.permits.get(w) - 1 else s.permits.get(w)),
      calls: s.calls.set(w, s.calls.get(w) + 1),
      trueCalls: s.trueCalls.set(w, s.trueCalls.get(w) + 1),
    }
    s' =
      if (closedNow and CLOSED_REJECTS_ACQUIRE)
        { ...s, calls: s.calls.set(w, s.calls.get(w) + 1) }
      else if (closedNow)
        if (hasPermit)
          { ...consume, trueAfterClose: s.trueAfterClose.set(w, true) }
        else { ...s, waiting: s.waiting.set(w, true) }
      else if (hasPermit)
        consume
      else { ...s, waiting: s.waiting.set(w, true) },
  }

  // A parked `next_subscriber` resumes after a permit was added.
  action wake(w) = all {
    WRITERS.contains(w),
    s.live.get(w),
    s.waiting.get(w),
    not(s.closed.get(w)),
    s.permits.get(w) > 0,
    s' = {
      ...s,
      waiting: s.waiting.set(w, false),
      permits:
        s.permits.set(w, if (FORGET_PERMIT) s.permits.get(w) - 1 else s.permits.get(w)),
      calls: s.calls.set(w, s.calls.get(w) + 1),
      trueCalls: s.trueCalls.set(w, s.trueCalls.get(w) + 1),
    },
  }

  // `Routes::end`.
  action endRoutes = all {
    not(s.ended),
    val cleared = {
      ...s,
      ended: true,
      watchers: TRACKS.mapBy(_ => NO_WRITER),
      owner: TRACKS.mapBy(_ => NO_WRITER),
    }
    s' =
      if (END_CLOSES_WATCHERS)
        WRITERS.fold(cleared, (st, w) =>
          if (st.live.get(w)) closeWriter(st, w) else st)
      else cleared,
  }

  action step = {
    nondet w = WRITERS.oneOf()
    nondet t = TRACKS.oneOf()
    any {
      createWriter(w, t),
      dropWriter(w),
      notify(t),
      callNext(w),
      wake(w),
      endRoutes,
    }
  }

  // Every notification delivered to a semaphore yields at most one `true`,
  // and consuming a permit removes it (`permit.forget()`).
  val permitAccounting: bool =
    WRITERS.forall(w =>
      s.permits.get(w) + s.trueCalls.get(w) == s.delivered.get(w))

  // A notification only reaches the writer watching that track.
  val noWrongTrackDelivery: bool =
    WRITERS.forall(w => s.wrongDelivered.get(w) == 0)

  // The last registered writer for a track is the map's watcher and is live.
  val ownerInMap: bool =
    TRACKS.forall(t =>
      s.owner.get(t) == NO_WRITER or
        (s.watchers.get(t) == s.owner.get(t) and
         s.live.get(s.owner.get(t)) and
         not(s.closed.get(s.owner.get(t)))))

  // Any live, open writer is the owner of its track; a replaced writer is
  // closed, never left open.
  val openLiveWriterOwnsTrack: bool =
    WRITERS.forall(w =>
      not(s.live.get(w) and not(s.closed.get(w))) or
        s.owner.get(s.trackOf.get(w)) == w)

  // A closed semaphore never leaves a `next_subscriber` parked.
  val closedNoWaiting: bool =
    WRITERS.forall(w => not(s.closed.get(w)) or not(s.waiting.get(w)))

  // After `Routes::end`, no watcher remains registered or open.
  val endedClosed: bool =
    not(s.ended) or and {
      WRITERS.forall(w => not(s.live.get(w)) or s.closed.get(w)),
      TRACKS.forall(t =>
        s.watchers.get(t) == NO_WRITER and s.owner.get(t) == NO_WRITER),
    }

  // A semaphore closed by replacement or session end never yields true.
  val noTrueAfterClose: bool =
    WRITERS.forall(w => not(s.trueAfterClose.get(w)))

  val callsBound: bool =
    WRITERS.forall(w =>
      s.calls.get(w) >= 0 and s.calls.get(w) <= MAX_CALLS and
      s.trueCalls.get(w) <= s.calls.get(w) and
      s.permits.get(w) >= 0 and s.permits.get(w) <= MAX_PERMITS)

  val safety: bool = and {
    permitAccounting,
    noWrongTrackDelivery,
    ownerInMap,
    openLiveWriterOwnsTrack,
    closedNoWaiting,
    endedClosed,
    noTrueAfterClose,
    callsBound,
  }
}

// expect: ok
module client_track_writer_current {
  import client_track_writer(
    NOTIFY_KEYED = true,
    WATCH_CHECKS_ENDED = true,
    WATCH_CLOSES_REPLACED = true,
    UNWATCH_PTR_EQ = true,
    END_CLOSES_WATCHERS = true,
    FORGET_PERMIT = true,
    CLOSE_WAKES_WAITERS = true,
    CLOSED_REJECTS_ACQUIRE = true,
  ).*
}

// expect: violation
// Negative control: `notify_subscribed` wakes every open writer instead of
// the track's map entry, delivering a notification to another track's writer.
module client_track_writer_without_notify_keyed {
  import client_track_writer(
    NOTIFY_KEYED = false,
    WATCH_CHECKS_ENDED = true,
    WATCH_CLOSES_REPLACED = true,
    UNWATCH_PTR_EQ = true,
    END_CLOSES_WATCHERS = true,
    FORGET_PERMIT = true,
    CLOSE_WAKES_WAITERS = true,
    CLOSED_REJECTS_ACQUIRE = true,
  ).*
}

// expect: violation
// Negative control: a `TrackWriter` created after `Routes::end` registers an
// open watcher instead of being born closed and unregistered.
module client_track_writer_without_watch_checks_ended {
  import client_track_writer(
    NOTIFY_KEYED = true,
    WATCH_CHECKS_ENDED = false,
    WATCH_CLOSES_REPLACED = true,
    UNWATCH_PTR_EQ = true,
    END_CLOSES_WATCHERS = true,
    FORGET_PERMIT = true,
    CLOSE_WAKES_WAITERS = true,
    CLOSED_REJECTS_ACQUIRE = true,
  ).*
}

// expect: violation
// Negative control: registering a replacement does not close the previous
// writer's semaphore, leaving an open writer that no longer owns its track.
module client_track_writer_without_watch_closes_replaced {
  import client_track_writer(
    NOTIFY_KEYED = true,
    WATCH_CHECKS_ENDED = true,
    WATCH_CLOSES_REPLACED = false,
    UNWATCH_PTR_EQ = true,
    END_CLOSES_WATCHERS = true,
    FORGET_PERMIT = true,
    CLOSE_WAKES_WAITERS = true,
    CLOSED_REJECTS_ACQUIRE = true,
  ).*
}

// expect: violation
// Negative control: a replaced writer's drop removes the replacement's map
// entry because it does not check pointer equality.
module client_track_writer_without_unwatch_ptr_eq {
  import client_track_writer(
    NOTIFY_KEYED = true,
    WATCH_CHECKS_ENDED = true,
    WATCH_CLOSES_REPLACED = true,
    UNWATCH_PTR_EQ = false,
    END_CLOSES_WATCHERS = true,
    FORGET_PERMIT = true,
    CLOSE_WAKES_WAITERS = true,
    CLOSED_REJECTS_ACQUIRE = true,
  ).*
}

// expect: violation
// Negative control: `Routes::end` leaves registered watchers open.
module client_track_writer_without_end_closes_watchers {
  import client_track_writer(
    NOTIFY_KEYED = true,
    WATCH_CHECKS_ENDED = true,
    WATCH_CLOSES_REPLACED = true,
    UNWATCH_PTR_EQ = true,
    END_CLOSES_WATCHERS = false,
    FORGET_PERMIT = true,
    CLOSE_WAKES_WAITERS = true,
    CLOSED_REJECTS_ACQUIRE = true,
  ).*
}

// expect: violation
// Negative control: `next_subscriber` returns the acquired permit instead of
// forgetting it, so one notification yields more than one `true`.
module client_track_writer_without_forget_permit {
  import client_track_writer(
    NOTIFY_KEYED = true,
    WATCH_CHECKS_ENDED = true,
    WATCH_CLOSES_REPLACED = true,
    UNWATCH_PTR_EQ = true,
    END_CLOSES_WATCHERS = true,
    FORGET_PERMIT = false,
    CLOSE_WAKES_WAITERS = true,
    CLOSED_REJECTS_ACQUIRE = true,
  ).*
}

// expect: violation
// Negative control: closing a semaphore leaves a parked `next_subscriber`
// waiting instead of resolving it to false.
module client_track_writer_without_close_wakes_waiters {
  import client_track_writer(
    NOTIFY_KEYED = true,
    WATCH_CHECKS_ENDED = true,
    WATCH_CLOSES_REPLACED = true,
    UNWATCH_PTR_EQ = true,
    END_CLOSES_WATCHERS = true,
    FORGET_PERMIT = true,
    CLOSE_WAKES_WAITERS = false,
    CLOSED_REJECTS_ACQUIRE = true,
  ).*
}

// expect: violation
// Negative control: a closed semaphore still hands out a remaining permit,
// so a replaced writer's `next_subscriber` returns true after close.
module client_track_writer_without_closed_rejects_acquire {
  import client_track_writer(
    NOTIFY_KEYED = true,
    WATCH_CHECKS_ENDED = true,
    WATCH_CLOSES_REPLACED = true,
    UNWATCH_PTR_EQ = true,
    END_CLOSES_WATCHERS = true,
    FORGET_PERMIT = true,
    CLOSE_WAKES_WAITERS = true,
    CLOSED_REJECTS_ACQUIRE = false,
  ).*
}

module client_track_writer_tests {
  import client_track_writer(
    NOTIFY_KEYED = true,
    WATCH_CHECKS_ENDED = true,
    WATCH_CLOSES_REPLACED = true,
    UNWATCH_PTR_EQ = true,
    END_CLOSES_WATCHERS = true,
    FORGET_PERMIT = true,
    CLOSE_WAKES_WAITERS = true,
    CLOSED_REJECTS_ACQUIRE = true,
  ).*

  run notifyWakesAndEachPermitGivesOneTrueTest = init
    .then(createWriter(0, 0))
    .expect(s.live.get(0) and not(s.closed.get(0)) and
            s.watchers.get(0) == 0 and safety)
    .then(notify(0))
    .expect(s.permits.get(0) == 1 and s.delivered.get(0) == 1 and safety)
    .then(callNext(0))
    .expect(s.calls.get(0) == 1 and s.trueCalls.get(0) == 1 and
            s.permits.get(0) == 0 and safety)
    .then(callNext(0))
    .expect(s.waiting.get(0) and s.calls.get(0) == 1 and safety)
    .then(notify(0))
    .expect(s.waiting.get(0) and s.permits.get(0) == 1 and
            s.delivered.get(0) == 2 and safety)
    .then(wake(0))
    .expect(not(s.waiting.get(0)) and s.calls.get(0) == 2 and
            s.trueCalls.get(0) == 2 and s.permits.get(0) == 0 and safety)

  run replaceClosesOldAndNotifyTargetsNewTest = init
    .then(createWriter(0, 0))
    .then(notify(0))
    .then(callNext(0))
    .expect(s.trueCalls.get(0) == 1 and safety)
    .then(createWriter(1, 0))
    .expect(s.closed.get(0) and not(s.closed.get(1)) and
            s.owner.get(0) == 1 and s.watchers.get(0) == 1 and safety)
    .then(notify(0))
    .expect(s.permits.get(1) == 1 and s.delivered.get(1) == 1 and safety)
    .then(callNext(0))
    .expect(s.calls.get(0) == 2 and s.trueCalls.get(0) == 1 and safety)
    .then(callNext(1))
    .expect(s.calls.get(1) == 1 and s.trueCalls.get(1) == 1 and safety)
    .then(dropWriter(0))
    .expect(s.watchers.get(0) == 1 and s.owner.get(0) == 1 and safety)
    .then(notify(0))
    .expect(s.permits.get(1) == 1 and safety)
    .then(dropWriter(1))
    .expect(s.watchers.get(0) == NO_WRITER and s.owner.get(0) == NO_WRITER and safety)

  run endClosesWaitingNextSubscriberTest = init
    .then(createWriter(0, 0))
    .then(callNext(0))
    .expect(s.waiting.get(0) and safety)
    .then(endRoutes)
    .expect(s.ended and s.closed.get(0) and not(s.waiting.get(0)) and
            s.calls.get(0) == 1 and s.trueCalls.get(0) == 0 and
            s.watchers.get(0) == NO_WRITER and s.owner.get(0) == NO_WRITER and safety)
    .then(callNext(0))
    .expect(s.calls.get(0) == 2 and s.trueCalls.get(0) == 0 and safety)

  run writerAfterEndIsBornClosedTest = init
    .then(endRoutes)
    .then(createWriter(0, 0))
    .expect(s.live.get(0) and s.closed.get(0) and
            s.watchers.get(0) == NO_WRITER and s.owner.get(0) == NO_WRITER and safety)
    .then(callNext(0))
    .expect(s.calls.get(0) == 1 and s.trueCalls.get(0) == 0 and safety)
    .then(notify(0))
    .expect(s.delivered.get(0) == 0 and safety)

  run tracksAreIndependentTest = init
    .then(createWriter(0, 0))
    .then(createWriter(1, 1))
    .then(notify(0))
    .expect(s.permits.get(0) == 1 and s.permits.get(1) == 0 and safety)
    .then(callNext(0))
    .expect(s.trueCalls.get(0) == 1 and safety)
    .then(callNext(1))
    .expect(s.waiting.get(1) and safety)
    .then(notify(1))
    .then(wake(1))
    .expect(s.trueCalls.get(1) == 1 and not(s.waiting.get(1)) and safety)
}

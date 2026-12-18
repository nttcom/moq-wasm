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
// (`createWriter`, `closeReplaced`, `dropWriter`, `notify`, `endRoutes`) or
// one call to `next_subscriber` (`callNext`, including returning immediately
// or parking in `waiting`, or dropping a parked future) or one wakeup (`wake`).
// `createWriter` inserts the new watcher and leaves the replaced writer in
// `pendingClose` until `closeReplaced` runs, matching `drop(watchers)` before
// `replaced.close()`. A permit count of 0..MAX_PERMITS is kept per writer;
// calls per writer are bounded by MAX_CALLS; up to two writers and two tracks
// (ids 0..1).
//
// Library assumptions (tokio `Semaphore`, not repo guards): acquiring on a
// closed semaphore returns `Err` even if permits remain; `close()` wakes a
// parked acquire to `Err`; `permit.forget()` consumes the acquired permit.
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
    calls: int -> int,
    trueCalls: int -> int,
    waiting: int -> bool,
    wrongDelivered: int -> int,
    trueAfterClose: int -> bool,
    pendingClose: int -> bool,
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
    calls: WRITERS.mapBy(_ => 0),
    trueCalls: WRITERS.mapBy(_ => 0),
    waiting: WRITERS.mapBy(_ => false),
    wrongDelivered: WRITERS.mapBy(_ => 0),
    trueAfterClose: WRITERS.mapBy(_ => false),
    pendingClose: WRITERS.mapBy(_ => false),
    watchers: TRACKS.mapBy(_ => NO_WRITER),
    owner: TRACKS.mapBy(_ => NO_WRITER),
  }

  pure def closeWriter(st: State, w: int): State =
    if (st.closed.get(w)) st
    else {
      val wake = st.waiting.get(w)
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
    wrongDelivered:
      if (wrong) st.wrongDelivered.set(w, st.wrongDelivered.get(w) + 1)
      else st.wrongDelivered,
  }

  // `TrackWriter::new` -> `Routes::watch_subscribers`: insert the new watcher
  // (and mark the replaced writer for closing after the lock is dropped).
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
      calls: s.calls.set(w, 0),
      trueCalls: s.trueCalls.set(w, 0),
      waiting: s.waiting.set(w, false),
      wrongDelivered: s.wrongDelivered.set(w, 0),
      trueAfterClose: s.trueAfterClose.set(w, false),
      pendingClose: s.pendingClose.set(w, false),
    }
    s' = if (bornClosed)
      base
    else {
      val inserted = {
        ...base,
        watchers: base.watchers.set(t, w),
        owner: base.owner.set(t, w),
      }
      if (old != NO_WRITER and not(s.closed.get(old)) and WATCH_CLOSES_REPLACED)
        { ...inserted, pendingClose: inserted.pendingClose.set(old, true) }
      else inserted
    },
  }

  // `replaced.close()` after `watch_subscribers` drops the watcher map lock.
  action closeReplaced(w) = all {
    WRITERS.contains(w),
    s.pendingClose.get(w),
    val closedNow = closeWriter(s, w)
    s' = { ...closedNow, pendingClose: closedNow.pendingClose.set(w, false) },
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
      permits: s.permits.set(w, s.permits.get(w) - 1),
      calls: s.calls.set(w, s.calls.get(w) + 1),
      trueCalls: s.trueCalls.set(w, s.trueCalls.get(w) + 1),
    }
    s' =
      if (closedNow)
        { ...s, calls: s.calls.set(w, s.calls.get(w) + 1) }
      else if (hasPermit)
        consume
      else { ...s, waiting: s.waiting.set(w, true) },
  }

  // A caller drops a parked `next_subscriber` future (select! cancellation);
  // the acquire waiter is removed and a later call can park again.
  action dropParked(w) = all {
    WRITERS.contains(w),
    s.waiting.get(w),
    s' = { ...s, waiting: s.waiting.set(w, false) },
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
      permits: s.permits.set(w, s.permits.get(w) - 1),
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
      closeReplaced(w),
      dropWriter(w),
      notify(t),
      callNext(w),
      dropParked(w),
      wake(w),
      endRoutes,
    }
  }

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

  // A live, open writer owns its track, unless it has just been replaced and
  // awaits `replaced.close()` after the watcher map lock was dropped.
  val openLiveWriterOwnsTrack: bool =
    WRITERS.forall(w =>
      not(s.live.get(w) and not(s.closed.get(w))) or
        s.owner.get(s.trackOf.get(w)) == w or
        s.pendingClose.get(w))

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
    noWrongTrackDelivery,
    ownerInMap,
    openLiveWriterOwnsTrack,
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
  ).*
}

module client_track_writer_tests {
  import client_track_writer(
    NOTIFY_KEYED = true,
    WATCH_CHECKS_ENDED = true,
    WATCH_CLOSES_REPLACED = true,
    UNWATCH_PTR_EQ = true,
    END_CLOSES_WATCHERS = true,
  ).*

  run notifyWakesAndEachPermitGivesOneTrueTest = init
    .then(createWriter(0, 0))
    .expect(s.live.get(0) and not(s.closed.get(0)) and
            s.watchers.get(0) == 0 and safety)
    .then(notify(0))
    .expect(s.permits.get(0) == 1 and safety)
    .then(callNext(0))
    .expect(s.calls.get(0) == 1 and s.trueCalls.get(0) == 1 and
            s.permits.get(0) == 0 and safety)
    .then(callNext(0))
    .expect(s.waiting.get(0) and s.calls.get(0) == 1 and safety)
    .then(notify(0))
    .expect(s.waiting.get(0) and s.permits.get(0) == 1 and safety)
    .then(wake(0))
    .expect(not(s.waiting.get(0)) and s.calls.get(0) == 2 and
            s.trueCalls.get(0) == 2 and s.permits.get(0) == 0 and safety)

  run replaceClosesOldAndNotifyTargetsNewTest = init
    .then(createWriter(0, 0))
    .then(notify(0))
    .then(callNext(0))
    .expect(s.trueCalls.get(0) == 1 and safety)
    .then(createWriter(1, 0))
    .expect(not(s.closed.get(0)) and s.pendingClose.get(0) and
            not(s.closed.get(1)) and s.owner.get(0) == 1 and
            s.watchers.get(0) == 1 and safety)
    .then(closeReplaced(0))
    .expect(s.closed.get(0) and not(s.pendingClose.get(0)) and safety)
    .then(notify(0))
    .expect(s.permits.get(1) == 1 and safety)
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
    .expect(s.permits.get(0) == 0 and safety)

  run dropParkedFutureReleasesWaiterTest = init
    .then(createWriter(0, 0))
    .then(callNext(0))
    .expect(s.waiting.get(0) and safety)
    .then(dropParked(0))
    .expect(not(s.waiting.get(0)) and s.calls.get(0) == 0 and safety)
    .then(notify(0))
    .then(callNext(0))
    .expect(s.trueCalls.get(0) == 1 and s.calls.get(0) == 1 and safety)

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

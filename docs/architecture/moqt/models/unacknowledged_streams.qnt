// A model of `UnacknowledgedStreams`
// (crates/moqt/src/modules/moqt/data_plane/stream/unacknowledged_streams.rs).
// Of `Session` (crates/moqt/src/modules/moqt/domains/session.rs), only
// `Session::close`'s wait on `UnacknowledgedStreams::acknowledged` is modeled.
//
// One connection; one action is one critical section or one await step:
// - `finish(s)`: `StreamSender::close` (stream_sender.rs) finishes stream `s`
//   with FIN, then calls `UnacknowledgedStreams::hold(s)`. `hold` checks the
//   two streams checked longest ago, drops each one `is_acknowledged` reports
//   ready (`try_lock` succeeds and `is_stopped()` is true) and re-queues the
//   others. A busy stream mutex makes `try_lock` fail, and the stream is kept.
//   The new stream is pushed last. With two streams at most one is held here,
//   so the model prunes the whole held list.
// - `ack(s)` / `stop(s)`: the transport acknowledges the FIN
//   (`poll_stopped` ready with `None`) or the peer stops the stream
//   (`poll_stopped` ready with `Some(code)`). Both satisfy `poll_stopped`,
//   as a reset by this side does, which `ack` stands for on a held stream.
// - `lockStream(s)` / `unlockStream(s)`: another task (for example
//   `StreamSender::stopped`) holds or releases stream `s`'s mutex.
// - `close`: `Session::close` starts. It calls
//   `SessionContext::unacknowledged_streams_acknowledged`, whose
//   `UnacknowledgedStreams::acknowledged` takes the whole held list with
//   `mem::take` and awaits `poll_stopped` for each taken stream in order.
//   `close_with_error(NO_ERROR)` runs after that future resolves or after the
//   2 s `CLOSE_ACKNOWLEDGEMENT_TIMEOUT`; the timeout closes even if a taken
//   stream was not acknowledged.
// - `resolve`: the awaited head of the taken list is ready (and its mutex is
//   free); the next taken stream is awaited, and when none remains the
//   session closes.
// - `tick`: one time unit passes while closing; reaching `TIMEOUT` fires the
//   timeout and closes the session.
// A stream finished while `Session::close` waits is pushed onto the
// now-empty held list and is not awaited by that `Session::close` call. This
// is actual Rust behavior; the model keeps it there. A stream stopped before
// `Session::close` is still taken and observed ready. The model is one
// connection with two streams; the multi-connection `join_all` in
// `unacknowledged_streams_acknowledged`, the `Endpoint::wait_idle` after
// `close_with_error`, reset unfinished streams, STOP_SENDING before
// `Session::close`,
// and transport details beyond ready/not-ready are not modeled.
//
// Switches:
// - `TRY_LOCK_CONSERVATIVE`: `is_acknowledged` treats a busy stream mutex as
//   unacknowledged (true in the code). Off, `hold` prunes it.
// - `AWAIT_ALL_HELD`: `acknowledged` awaits every taken stream (true in the
//   code). Off, the close proceeds without waiting.
// - `CLOSE_ON_TIMEOUT`: the timeout branch closes the session (true in the
//   code). Off, the session stays closing after the timeout.
//
// Check (from docs/architecture/moqt/models, Java 21+):
//   npx -y @informalsystems/quint@0.34.0 typecheck unacknowledged_streams.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main=unacknowledged_streams_current unacknowledged_streams.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main=unacknowledged_streams_current --invariant=safety --max-samples=10000 --max-steps=20 --seed=1 unacknowledged_streams.qnt
//   ./check.sh unacknowledged_streams.qnt
//
module unacknowledged_streams {
  const TRY_LOCK_CONSERVATIVE: bool
  const AWAIT_ALL_HELD: bool
  const CLOSE_ON_TIMEOUT: bool

  pure val STREAMS = Set(0, 1)
  pure val TIMEOUT = 2

  type StreamState =
    | Writing // not finished, so not held
    | Fin     // FIN sent, not yet acknowledged or stopped
    | Acked   // peer acknowledged the FIN
    | Stopped // peer sent STOP_SENDING

  type Phase = Open | Closing | Closed

  type State = {
    streams: int -> StreamState,
    // SharedSendStream mutexes currently held by another task.
    locked: int -> bool,
    // UnacknowledgedStreams.0, in vector order.
    held: List[int],
    // Streams taken by `acknowledged` and not yet observed ready.
    awaiting: List[int],
    // Ghost: streams taken by the last `close` call.
    taken: List[int],
    phase: Phase,
    // Time since `Session::close` started waiting.
    elapsed: int,
    timedOut: bool,
  }

  var s: State

  action init = s' = {
    streams: STREAMS.mapBy(_ => Writing),
    locked: STREAMS.mapBy(_ => false),
    held: List(),
    awaiting: List(),
    taken: List(),
    phase: Open,
    elapsed: 0,
    timedOut: false,
  }

  pure def isReady(x: StreamState): bool = x == Acked or x == Stopped

  pure def distinctList(xs: List[int]): bool =
    xs.indices().forall(i =>
      xs.indices().forall(j => i != j implies xs[i] != xs[j]))

  // Whether `hold` prunes a previously held stream: `try_lock` succeeds and
  // `is_stopped()` is true.
  def prunedEntry(h: int): bool =
    if (s.locked.get(h)) not(TRY_LOCK_CONSERVATIVE)
    else isReady(s.streams.get(h))

  // `StreamSender::close` followed by `UnacknowledgedStreams::hold`.
  action finish(x: int): bool = {
    val retained = s.held.select(h => not(prunedEntry(h)))
    all {
      STREAMS.contains(x),
      s.phase != Closed,
      s.streams.get(x) == Writing,
      not(s.locked.get(x)),
      s' = {
        ...s,
        streams: s.streams.set(x, Fin),
        held: retained.append(x),
      },
    }
  }

  // Peer acknowledgement of the FIN.
  action ack(x: int): bool = all {
    STREAMS.contains(x),
    s.phase != Closed,
    s.streams.get(x) == Fin,
    s' = { ...s, streams: s.streams.set(x, Acked) },
  }

  // Peer STOP_SENDING.
  action stop(x: int): bool = all {
    STREAMS.contains(x),
    s.phase != Closed,
    s.streams.get(x) == Fin,
    s' = { ...s, streams: s.streams.set(x, Stopped) },
  }

  // Another task takes the stream's mutex.
  action lockStream(x: int): bool = all {
    STREAMS.contains(x),
    s.phase != Closed,
    not(s.locked.get(x)),
    s' = { ...s, locked: s.locked.set(x, true) },
  }

  action unlockStream(x: int): bool = all {
    STREAMS.contains(x),
    s.locked.get(x),
    s' = { ...s, locked: s.locked.set(x, false) },
  }

  // `Session::close` starts `acknowledged` under the timeout.
  action close = {
    val taken = s.held
    val wait = AWAIT_ALL_HELD and taken.length() > 0
    all {
      s.phase == Open,
      s' = {
        ...s,
        held: List(),
        taken: taken,
        awaiting: if (wait) taken else List(),
        phase: if (wait) Closing else Closed,
        elapsed: 0,
        timedOut: false,
      },
    }
  }

  // The awaited stream finished; advance to the next taken stream or close.
  action resolve = {
    val first = s.awaiting.head()
    val rest = s.awaiting.tail()
    all {
      s.phase == Closing,
      s.awaiting.length() > 0,
      not(s.locked.get(first)),
      isReady(s.streams.get(first)),
      s' = {
        ...s,
        awaiting: rest,
        phase: if (rest.length() == 0) Closed else Closing,
      },
    }
  }

  // One time unit passes while `Session::close` waits.
  action tick = {
    val nextElapsed = s.elapsed + 1
    all {
      s.phase == Closing,
      s.elapsed < TIMEOUT,
      if (nextElapsed == TIMEOUT and CLOSE_ON_TIMEOUT)
        s' = {
          ...s,
          elapsed: nextElapsed,
          phase: Closed,
          timedOut: true,
          // The timeout drops the `acknowledged` future and its local stream
          // vector; streams taken by it are not awaited further.
          awaiting: List(),
        }
      else
        s' = { ...s, elapsed: nextElapsed },
    }
  }

  action step = {
    nondet x = STREAMS.oneOf()
    any {
      finish(x),
      ack(x),
      stop(x),
      lockStream(x),
      unlockStream(x),
      close,
      resolve,
      tick,
    }
  }

  // `step` for the model-based test: closing early ends the trace, so it has
  // low weight compared with streams finishing, being acknowledged, stopping
  // and resolving. An awaited head that is ready is not locked during
  // `Closing`: the code is past its `poll_stopped` already, which this model
  // only records at `resolve`.
  action traceStep = {
    nondet x = STREAMS.oneOf()
    any {
      finish(x), finish(x), finish(x), finish(x),
      finish(x), finish(x), finish(x), finish(x),
      ack(x), ack(x), ack(x), ack(x), ack(x), ack(x), ack(x), ack(x),
      stop(x), stop(x), stop(x), stop(x), stop(x), stop(x), stop(x), stop(x),
      all {
        not(s.phase == Closing and s.awaiting.length() > 0 and
          s.awaiting.head() == x and isReady(s.streams.get(x))),
        lockStream(x),
      },
      all {
        not(s.phase == Closing and s.awaiting.length() > 0 and
          s.awaiting.head() == x and isReady(s.streams.get(x))),
        lockStream(x),
      },
      unlockStream(x), unlockStream(x),
      all { s.held.length() > 0, close },
      resolve, resolve, resolve, resolve,
      resolve, resolve, resolve, resolve,
      tick,
    }
  }

  // Observable assertions.
  // While the session is open, every finished stream is still held.
  val unackedHeld: bool =
    s.phase == Open implies
      STREAMS.forall(x =>
        s.streams.get(x) == Fin implies
          s.held.indices().exists(i => s.held[i] == x))

  // A close that completed before the timeout needed every taken stream to
  // be acknowledged or stopped.
  val closeWaitsForTaken: bool =
    (s.phase == Closed and not(s.timedOut)) implies
      s.taken.indices().forall(i => isReady(s.streams.get(s.taken[i])))

  // The timeout closes only at the deadline, and the close does not stay
  // closing past the deadline.
  val timeoutAtDeadline: bool =
    s.timedOut implies (s.phase == Closed and s.elapsed == TIMEOUT)

  val closingWithinTimeout: bool =
    s.phase != Closing or s.elapsed < TIMEOUT

  val heldLifecycle: bool = and {
    distinctList(s.held),
    distinctList(s.awaiting),
    s.held.indices().forall(i => s.streams.get(s.held[i]) != Writing),
    s.awaiting.indices().forall(i => s.streams.get(s.awaiting[i]) != Writing),
    s.held.indices().forall(i =>
      s.awaiting.indices().forall(j => s.held[i] != s.awaiting[j])),
    s.phase == Open implies
      (s.awaiting.length() == 0 and s.elapsed == 0 and
       not(s.timedOut) and s.taken.length() == 0),
    s.phase == Closing implies s.awaiting.length() > 0,
    s.phase == Closed implies s.awaiting.length() == 0,
  }

  val safety: bool = and {
    unackedHeld,
    closeWaitsForTaken,
    timeoutAtDeadline,
    closingWithinTimeout,
    heldLifecycle,
  }

  // `hold` prunes an acknowledged stream that is not locked.
  run holdPrunesAckedTest = init
    .then(finish(0))
    .expect(s.held == List(0) and s.streams.get(0) == Fin and safety)
    .then(ack(0))
    .expect(s.streams.get(0) == Acked and s.held == List(0) and safety)
    .then(finish(1))
    .expect(s.held == List(1) and s.streams.get(1) == Fin and safety)

  // A busy mutex makes `hold` keep an unacknowledged stream.
  run lockedStreamIsKeptTest = init
    .then(finish(0))
    .then(lockStream(0))
    .then(finish(1))
    .expect(s.held == List(0, 1) and s.streams.get(0) == Fin and safety)
    .then(unlockStream(0))
    .then(ack(0))
    .expect(s.streams.get(0) == Acked and s.held == List(0, 1) and safety)

  // Close awaits every taken stream in order; acknowledging the second first
  // does not skip the first, and close completes once both are ready.
  run closeWaitsForAckTest = init
    .then(finish(0))
    .then(finish(1))
    .then(close)
    .expect(s.phase == Closing and s.awaiting == List(0, 1) and
            s.held == List() and s.taken == List(0, 1) and
            not(s.timedOut) and safety)
    .then(ack(1))
    .expect(s.phase == Closing and s.awaiting == List(0, 1) and safety)
    .then(ack(0))
    .expect(s.phase == Closing and s.awaiting == List(0, 1) and safety)
    .then(resolve)
    .expect(s.phase == Closing and s.awaiting == List(1) and safety)
    .then(resolve)
    .expect(s.phase == Closed and not(s.timedOut) and
            s.awaiting == List() and safety)

  // A peer STOP_SENDING also releases the awaited stream.
  run closeWaitsForStopTest = init
    .then(finish(0))
    .then(close)
    .expect(s.phase == Closing and s.awaiting == List(0) and safety)
    .then(stop(0))
    .expect(s.phase == Closing and s.streams.get(0) == Stopped and safety)
    .then(resolve)
    .expect(s.phase == Closed and not(s.timedOut) and safety)

  // The timeout closes with the taken stream still unacknowledged.
  run timeoutClosesUnackedTest = init
    .then(finish(0))
    .then(close)
    .expect(s.phase == Closing and s.elapsed == 0 and s.awaiting == List(0) and
            safety)
    .then(tick)
    .expect(s.phase == Closing and s.elapsed == 1 and safety)
    .then(tick)
    .expect(s.phase == Closed and s.timedOut and s.elapsed == TIMEOUT and
            s.awaiting == List() and s.taken == List(0) and
            s.streams.get(0) == Fin and safety)

  // A stream finished while close waits is pushed to the empty held list and
  // is not awaited by the close that already took its streams.
  run holdDuringClosingNotAwaitedTest = init
    .then(finish(0))
    .then(close)
    .expect(s.phase == Closing and s.awaiting == List(0) and safety)
    .then(finish(1))
    .expect(s.held == List(1) and s.awaiting == List(0) and
            s.taken == List(0) and safety)
    .then(ack(0))
    .then(resolve)
    .expect(s.phase == Closed and not(s.timedOut) and
            s.streams.get(1) == Fin and s.held == List(1) and safety)
}

// expect: ok
// mbt: modules::moqt::data_plane::stream::unacknowledged_streams::model_based_tests::the_code_follows_every_trace_of_the_model --step traceStep
module unacknowledged_streams_current {
  import unacknowledged_streams(
    TRY_LOCK_CONSERVATIVE = true,
    AWAIT_ALL_HELD = true,
    CLOSE_ON_TIMEOUT = true,
  ).*
}

// expect: violation
// Negative control: treating a busy stream mutex as acknowledged prunes a
// stream that was not acknowledged.
module unacknowledged_streams_without_try_lock_conservative {
  import unacknowledged_streams(
    TRY_LOCK_CONSERVATIVE = false,
    AWAIT_ALL_HELD = true,
    CLOSE_ON_TIMEOUT = true,
  ).*
}

// expect: violation
// Negative control: returning from `acknowledged` without awaiting the taken
// streams closes before their acknowledgement and before the timeout.
module unacknowledged_streams_without_await_all {
  import unacknowledged_streams(
    TRY_LOCK_CONSERVATIVE = true,
    AWAIT_ALL_HELD = false,
    CLOSE_ON_TIMEOUT = true,
  ).*
}

// expect: violation
// Negative control: not closing at timeout leaves the session closing past
// CLOSE_ACKNOWLEDGEMENT_TIMEOUT.
module unacknowledged_streams_without_close_on_timeout {
  import unacknowledged_streams(
    TRY_LOCK_CONSERVATIVE = true,
    AWAIT_ALL_HELD = true,
    CLOSE_ON_TIMEOUT = false,
  ).*
}

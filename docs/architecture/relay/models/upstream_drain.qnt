// One publisher's upstream request, starting just after registration.
// Paths below are relative to services/relay/src/modules.
//
// directory.rs drain_upstream_subscription sends once. A closed oneshot
// makes control_plane/sequences/upstream_publish_done.rs call finish
// directly. Otherwise data_plane/ingress/ingest_task.rs can enqueue
// UpstreamSubscriptionDrained during receiver creation or after read_track.
// The publisher worker handles that event later, matching the request ID
// again in end_upstream_subscription. A replacement has a different ID.
// We follow only the original task and collapse removal and its stop signal
// into one step. A queued event can be discarded on session disconnect.
//
// data_plane/ingress/track_reader.rs counts accepted subgroup streams and
// joins readers in any order. Two streams suffice to separate acceptance,
// partial completion and final completion. UNKNOWN stands for 2^62-1.
// Grace expiry is a selectable event after observing the end. Reader counts
// freeze at exit (detach_all). No datagrams, malformed data, retries, cache,
// elapsed time or fairness. This checks safety, not eventual delivery.
//
// From this directory:
//   npx -y @informalsystems/quint typecheck upstream_drain.qnt
//   npx -y @informalsystems/quint test --main relay_upstream_drain upstream_drain.qnt
//   npx -y @informalsystems/quint run --main relay_upstream_drain --invariant safety upstream_drain.qnt
//   npx -y @informalsystems/quint verify --main relay_upstream_drain --server-endpoint localhost:19101 --invariant safety --max-steps 8 upstream_drain.qnt
//
// Model-based test (data_plane/ingress/ingest_task/model_based_tests.rs):
// replays traces on a real IngestTask, its producer in the directory and
// UpstreamPublishDone.
// - The test holds the end and the stop signal between the directory and the
//   task (the race of a multi-threaded runtime) and hands them on in
//   `takeEarlyEnd`/`observe` and `stop`. `read_track` stops before it checks
//   for an end (`DrainStep::FinishRead`) until `finishRead`, and each reader
//   stops as it ends (`DrainStep::JoinReader`) until `joinReader`: the stop
//   signal also ends the readers, whose joins would otherwise race `stop`.
// - `UpstreamPublishDone::handle` is split: `publishDone` runs
//   `drain_upstream_subscription` and a Direct `cleanup` runs `finish`.
// - A `cleanup` after `disconnect` drops the event, as the session worker
//   has exited.
// - The test sets `count` and `observed` itself; later steps compare their
//   effects.
// expect: ok
// mbt: modules::data_plane::ingress::ingest_task::model_based_tests::the_code_follows_every_trace_of_the_model --step traceStep
module relay_upstream_drain {
  pure val LIMIT = 2
  pure val UNKNOWN = LIMIT + 1
  pure val UNSENT = -1

  type Entry = Original | Replacement | Absent
  type Phase = Starting | Reading | Failed | StartupEnd | ReadEnd | Timeout | Stopped
  type Cleanup = Waiting | Queued | Direct | Handled | Discarded

  var s: {
    entry: Entry, phase: Phase, cleanup: Cleanup,
    count: int, observed: bool, eof: bool, accepted: int, joined: int
  }

  action init = s' = {
    entry: Original, phase: Starting, cleanup: Waiting,
    count: UNSENT, observed: false, eof: false, accepted: 0, joined: 0
  }

  val sent = s.count != UNSENT
  val complete = s.joined == s.accepted and
    (s.eof or (s.observed and s.accepted >= s.count))
  val selecting = s.phase == Reading and not(complete)

  // The oneshot can already hold an end when create_data_receiver wins.
  action publishDone(n: int): bool = all {
    s.entry == Original, not(sent),
    s' = { ...s, count: n,
      cleanup: if (s.phase == Failed or s.phase == ReadEnd) Direct else Waiting }
  }

  action start = all {
    s.phase == Starting,
    s' = { ...s, phase: Reading }
  }

  // If the end is still unobserved, creation failure and normal EOF close
  // the oneshot and check for a buffered end.
  action finishTask(exit: Phase): bool =
    s' = { ...s, phase: exit, cleanup: if (sent) Queued else Waiting }

  action failStart = all { s.phase == Starting, finishTask(Failed) }
  action takeEarlyEnd = all {
    s.phase == Starting, sent, not(s.observed),
    if (s.count == 0) finishTask(StartupEnd)
    else s' = { ...s, observed: true }
  }

  action observe = all {
    selecting, sent, not(s.observed),
    s' = { ...s, observed: true }
  }
  action accept = all {
    selecting, not(s.eof), s.accepted < LIMIT,
    s' = { ...s, accepted: s.accepted + 1 }
  }
  action joinReader = all {
    selecting, s.joined < s.accepted,
    s' = { ...s, joined: s.joined + 1 }
  }
  action receiverEnded = all {
    selecting, not(s.eof),
    s' = { ...s, eof: true }
  }
  action expire = all { s.phase == Starting or selecting, s.observed, finishTask(Timeout) }
  action finishRead = all { s.phase == Reading, complete, finishTask(ReadEnd) }

  // A new PUBLISH or session cleanup drops the old IngestTask. The stop
  // branch competes with other ready branches until the task returns.
  action replace = all {
    s.entry == Original,
    s' = { ...s, entry: Replacement }
  }
  action disconnect = all {
    s.entry != Absent,
    s' = { ...s, entry: Absent }
  }
  action stop = all {
    s.entry != Original, s.phase == Starting or selecting,
    s' = { ...s, phase: Stopped }
  }

  action cleanup = all {
    s.cleanup == Direct or s.cleanup == Queued,
    s' = { ...s,
      entry: if (s.entry == Original) Absent else s.entry,
      cleanup: if (s.entry == Absent) Discarded else Handled }
  }

  action progress = any {
    { nondet n = 0.to(UNKNOWN).oneOf()
      publishDone(n) },
    start, takeEarlyEnd, observe, accept, joinReader, receiverEnded,
    expire, finishRead, stop, cleanup,
  }
  // What ends the original task or its entry.
  action interrupt = any { failStart, replace, disconnect }

  action step = any { progress, interrupt, s' = s }

  // `step` without stuttering, so a trace ends where nothing is enabled.
  // Streams are likelier and interruptions rarer, or most random traces end
  // before a stream arrives.
  action traceStep = any {
    progress, progress, progress, progress,
    accept, accept, joinReader, joinReader,
    interrupt,
  }

  val noPrematureDrain =
    (s.entry == Original and s.cleanup == Queued and s.phase != Failed)
      implies (s.phase == Timeout or s.eof or s.joined >= s.count)

  val safety = and {
    noPrematureDrain,
    0 <= s.joined and s.joined <= s.accepted and s.accepted <= LIMIT,
    s.observed implies sent,
    s.phase == ReadEnd implies (s.joined == s.accepted and
      (s.eof or (sent and s.joined >= s.count))),
    s.phase == Timeout implies (s.observed and not(complete)),
    s.phase == Stopped implies s.entry != Original,
    s.cleanup != Waiting implies (sent and
      Set(Failed, StartupEnd, ReadEnd, Timeout).contains(s.phase)),
    s.cleanup == Direct implies (s.phase == Failed or s.phase == ReadEnd),
    (sent and Set(Failed, StartupEnd, ReadEnd, Timeout).contains(s.phase))
      implies s.cleanup != Waiting,
    Set(Handled, Discarded).contains(s.cleanup) implies s.entry != Original,
  }

  run startupRaceTest = init.then(publishDone(1)).then(takeEarlyEnd)
    .then(all { assert(s.cleanup == Waiting and s.observed), start })
    .then(accept).then(joinReader).then(finishRead).then(cleanup)
    .then(all { assert(s.entry == Absent and s.joined == 1), s' = s })

  run startupGraceTest = init.then(publishDone(UNKNOWN)).then(takeEarlyEnd)
    .then(expire).then(all { assert(s.cleanup == Queued), s' = s })

  run startupZeroTest = init.then(publishDone(0)).then(takeEarlyEnd)
    .then(all { assert(s.cleanup == Queued), s' = s })

  run lateStreamsTest = init.then(publishDone(2)).then(start).then(observe)
    .then(accept).then(joinReader).then(accept)
    .then(all { assert(not(complete)), joinReader }).then(finishRead)
    .then(replace).then(cleanup).then(all { assert(s.entry == Replacement), s' = s })

  run unknownCountTest = init.then(start).then(accept).then(publishDone(UNKNOWN))
    .then(observe).then(receiverEnded).then(joinReader).then(finishRead)
    .then(all { assert(s.cleanup == Queued), s' = s })

  run graceTest = init.then(start).then(accept).then(publishDone(1))
    .then(observe).then(expire).then(disconnect).then(cleanup)
    .then(all { assert(s.cleanup == Discarded and s.joined == 0), s' = s })

  run closedTest = init.then(failStart).then(publishDone(0))
    .then(all { assert(s.cleanup == Direct), cleanup }).then(all { assert(s.entry == Absent), s' = s })

  run bufferedEndTest = init.then(start).then(receiverEnded).then(publishDone(1))
    .then(finishRead).then(all { assert(s.cleanup == Queued and not(s.observed)), s' = s })

  run failedWithEndTest = init.then(publishDone(1)).then(failStart)
    .then(all { assert(s.cleanup == Queued), s' = s })

  run stopTest = init.then(start).then(publishDone(1)).then(disconnect)
    .then(stop).then(all { assert(s.cleanup == Waiting), s' = s })
}

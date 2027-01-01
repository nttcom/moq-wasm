// One Stream subgroup fed by several upstream streams, and the send tasks of
// one viewer: TrackCache::{open_in, record_stream_start, close_subgroup,
// next_subgroup_object_for, reached_fin} (services/relay/src/modules/
// data_plane/cache/track_cache/open_subgroup.rs), Ledger::{
// start_run_if_reopening_aborted, superseded_run_end,
// subgroup_runs_in_group} (ledger.rs), the header, object, FIN and error arms
// of the ingest (data_plane/ingress/stream_reader.rs), ScheduledRuns
// (egress/scheduler.rs) and GroupSender::{send_stream, forward_partial}
// (egress/group_sender.rs).
//
// One action is one ledger lock hold, or what follows one await of the send
// task:
// - `open`, `deliver`, `beginPartial`, `endPartial`, `fin`, `cut`: one upstream
//   stream's header, object, start and end of an object split in pieces, FIN,
//   and reset (also a stop, a decode error or a lost session: the guard is
//   dropped unfinished).
// - `subscribe`: the scheduler's first scan.
// - `read`: `source.next` with the `reached_fin` check after it, and the write
//   of a whole object. `reached_fin` takes the lock again; a change between the
//   two holds acts like one before the first. Stream opens, writes and
//   `drained` wait on the subscriber only, so they are not split off.
// - the end of a `forward_partial` wait is part of `endPartial` and `cut`.
// The scheduler starts the task of a run when the run opens: the task takes its
// first Object ID from the run alone, so a later start is the same as a later
// first `read`.
//
// `truth` is the Object IDs the subgroup has; a gap in it is an ID that does
// not exist there (IDs of one group are shared by its subgroups). A stream has
// every ID of `truth` from `from` on, in order, and ends with a FIN only after
// the last (draft-14 §10.4.3). PAST is a stream with no object. A publisher
// that skipped objects (it was paused) is a stream reset and another one that
// starts later; the IDs between them may reach the relay on no stream.
//
// Left out: Forward and filter updates other than one pause and resume, a held
// task giving up when its subgroup ends, eviction and expiry
// (cache_eviction.qnt), DELIVERY TIMEOUT, preemption and stream credit, several
// viewers, relay peers (split horizon), datagrams, End of Group and End of
// Track objects, objects that differ between publishers (malformed track), the
// subgroup limit of a group, and data a QUIC reset discards: an ID a reset
// upstream stream sent but the relay never received is not known to exist. A
// reset downstream stream counts as having delivered what was written to it.
//
// From this directory (Apalache needs Java 21+):
// npx -y @informalsystems/quint@0.34.0 run --main egress_subgroup_runs_fixed --invariant safety --max-steps 18 egress_subgroup_runs.qnt
// ../../moqt/models/check.sh ../../relay/models/egress_subgroup_runs.qnt
//
// models: services/relay/src/modules/data_plane/cache/track_cache/open_subgroup.rs
// models: services/relay/src/modules/data_plane/egress/group_sender.rs
module egress_subgroup_runs {
  // Known defects. docs/todos/high/relay-resumed-mid-group-stream-reset.md:
  // a FIN of a stream that took over past every object of the others covers a resumed reader that
  // was given all the cache holds. The IDs in between are taken as left out for
  // its pause; a publisher that lost them looks the same to the relay.
  const FIX_RESUMED: bool
  // docs/todos/low/relay-reset-with-nothing-missing.md, this and the next:
  // `given_until` passes an ID that one upstream stream skipped between two of
  // its objects.
  const FIX_SPARSE: bool
  // The FIN that covered a run is kept when the subgroup reopens.
  const FIX_SUPERSEDED: bool
  // Guards the code has. `false` turns one off.
  // A FIN becomes a reset when the cache holds an object the stream passed.
  const RESET_IF_PASSED: bool
  // A FIN does not cover other streams while one of them has delivered no
  // object yet, unless it is of a stream from Object ID 0. It may cover them
  // once the next stream closes.
  const WAIT_FOR_SILENT: bool
  // A reset inside an object's payload only resets the downstream stream while
  // another upstream stream still feeds the run; the task goes on.
  const KEEP_AFTER_PARTIAL: bool
  // `covers_earliest_object` of `close_subgroup`, and `superseded_run_end`
  // bounding the reads of a run.
  const CHECK_COVERS: bool
  const BOUND_OLD_RUN: bool

  const TRUTHS: Set[Set[int]]
  const N_STREAMS: int
  const PARTIALS: bool
  const MAX_PAUSES: int

  pure val IDS = Set(0, 1, 2, 3)
  pure val PAST = 4
  pure val NONE = 100
  pure val RUNS = Set(0, 1, 2)

  pure def larger(a: int, b: int): int = if (a > b) a else b
  pure def smaller(a: int, b: int): int = if (a < b) a else b
  pure def least(ids: Set[int]): int = ids.fold(NONE, (a, o) => smaller(a, o))
  pure def greatest(ids: Set[int]): int = ids.fold(-1, (a, o) => larger(a, o))
  pure def between(lo: int, hi: int): Set[int] = IDS.filter(o => o >= lo and o < hi)

  type StreamState = Unopened | Sending | Finished | Cut

  // `epoch` -1: opened after the subgroup finished. `first` is the guard's
  // `first_object_id`. `piece` is the object whose payload is arriving.
  type Stream = {
    st: StreamState, from: int, next: int, first: int, epoch: int, gen: int,
    piece: int
  }

  type End = Open | Fin | Reset

  // One downstream stream. `from` is the first ID it was to carry, `known` the
  // upstream streams it must be complete for once it ends with a FIN: those of
  // its run or an earlier one whose header the relay had by then, unless it
  // came after the subgroup had finished.
  type Wire = { objs: Set[int], end: End, from: int, known: Set[int] }

  type TaskState =
    NotScheduled | Reading | Forwarding({ x: int, o: int }) | Ended

  // `since` is where `given` started: the task's first ID, or where it last
  // resumed.
  type Task = {
    st: TaskState, since: int, unsent: int, given: int, resumes: int,
    wire: List[Wire]
  }

  type State = {
    truth: Set[int],
    // The cache. `runs` is `reopened_run_first_object_ids`, `finFirst` is
    // `fin_first_object_ids` as it was at each run.
    streams: int -> Stream, cached: Set[int], open: bool, epoch: int,
    guards: Set[int], earliest: int, finFirst: int -> int, finished: bool,
    aborted: bool, runs: List[int], partial: int -> int,
    // The viewer. `start` is where the scheduler starts, `lar` the Largest
    // Object of the last resume.
    subscribed: bool, start: int, paused: bool, pauses: int, resumes: int,
    lar: int, tasks: int -> Task,
    // Properties already broken.
    bad: Set[str]
  }

  var s: State

  pure val STREAMS = 0.to(N_STREAMS - 1)

  pure val noTask: Task =
    { st: NotScheduled, since: 0, unsent: 0, given: 0, resumes: 0, wire: [] }

  pure def flag(t: State, broken: bool, name: str): State =
    if (broken) { ...t, bad: t.bad.union(Set(name)) } else t

  // What the relay got from an upstream stream.
  pure def delivered(t: State, x: int): Set[int] =
    t.truth.filter(o => o >= t.streams.get(x).from and o < t.streams.get(x).next)

  // Its header arrived before the subgroup had finished.
  pure def inTime(t: State, x: int): bool =
    t.streams.get(x).st != Unopened and t.streams.get(x).epoch != -1

  pure def pending(t: State, x: int): int =
    least(t.truth.filter(o => o >= t.streams.get(x).next))

  pure def latest(t: State): int = length(t.runs)
  pure def runFirst(t: State, g: int): int = if (g == 0) 0 else t.runs[g - 1]
  // `superseded_run_end`.
  pure def runEnd(t: State, g: int): int =
    if (g < length(t.runs)) t.runs[g] else NONE

  // --- the scheduler ---

  pure def schedulable(t: State, g: int): bool =
    RUNS.forall(h => h < g or t.tasks.get(h).st == NotScheduled)

  pure def schedule(t: State, g: int): State =
    if (not(t.subscribed) or t.paused or not(schedulable(t, g))) t
    else {
      val at = larger(t.start, runFirst(t, g))
      { ...t, tasks: t.tasks.set(g,
        { st: Reading, since: at, unsent: at, given: at, resumes: t.resumes,
          wire: [] }) }
    }

  // `subgroup_runs_in_group`.
  pure def scan(t: State): State =
    if (not(t.open) and t.cached.filter(o => o >= t.start) == Set()) t
    else
      range(0, latest(t) + 1).foldl(t, (acc, g) =>
        if (g < latest(acc) and larger(runFirst(acc, g), acc.start) >= runEnd(acc, g)) acc
        else schedule(acc, g))

  // --- the ingest and the cache ---

  // `open_in`.
  pure def openStream(t: State, x: int, at: int): State = {
    val reopens = not(t.finished) and not(t.open) and t.aborted
    val boundary =
      larger(greatest(t.cached) + 1, runFirst(t, latest(t)))
    val u =
      if (reopens) { ...t, aborted: false, runs: t.runs.append(boundary) }
      else t
    val stream = { st: Sending, from: at, next: at, first: NONE,
      epoch: -1, gen: latest(u), piece: NONE }
    if (u.finished) { ...u, streams: u.streams.set(x, stream) }
    else {
      val epoch = if (u.open) u.epoch else u.epoch + 1
      val opened = { ...u,
        open: true, epoch: epoch, guards: u.guards.union(Set(x)),
        earliest: if (u.open) u.earliest else NONE,
        streams: u.streams.set(x, { ...stream, epoch: epoch }) }
      schedule(opened, latest(opened))
    }
  }

  // The guard's first insert records the start of its stream.
  pure def insert(t: State, x: int, o: int): State = {
    val stream = t.streams.get(x)
    val records = stream.first == NONE and t.open and t.epoch == stream.epoch
    { ...t,
      cached: t.cached.union(Set(o)),
      earliest: if (records) smaller(t.earliest, o) else t.earliest,
      streams: t.streams.set(x,
        { ...stream, first: smaller(stream.first, o), next: o + 1, piece: NONE }) }
  }

  // `close_subgroup`. Each close decides from every FIN of the run so far.
  pure def closeStream(t: State, x: int, fin: bool): State = {
    val stream = t.streams.get(x)
    if (not(t.open) or t.epoch != stream.epoch) t
    else {
      val guards = t.guards.exclude(Set(x))
      val g = latest(t)
      val finFirst =
        if (fin) smaller(t.finFirst.get(g), stream.first) else t.finFirst.get(g)
      val covers =
        if (finFirst == NONE) fin and t.earliest == NONE
        else not(CHECK_COVERS) or finFirst <= t.earliest
      val finishes = finFirst == 0 or (covers
        and (not(WAIT_FOR_SILENT)
          or guards.forall(y => t.streams.get(y).first != NONE)))
      val u = { ...t, guards: guards, finFirst: t.finFirst.set(g, finFirst) }
      if (guards != Set() and not(finishes)) u
      else { ...u,
        open: false, guards: Set(),
        finished: finishes, aborted: not(finishes) }
    }
  }

  // --- the send task ---

  pure def written(task: Task): Set[int] =
    task.wire.indices().fold(Set(), (acc, i) => acc.union(task.wire[i].objs))

  pure def hasSender(task: Task): bool =
    length(task.wire) > 0 and task.wire[length(task.wire) - 1].end == Open

  pure def openSender(task: Task): Task =
    if (hasSender(task)) task
    else { ...task, wire: task.wire.append(
      { objs: Set(), end: Open, from: task.unsent, known: Set() }) }

  pure def endStream(task: Task, how: End, known: Set[int]): Task =
    if (not(hasSender(task))) task
    else {
      val last = length(task.wire) - 1
      { ...task, wire: task.wire.replaceAt(last,
        { ...task.wire[last], end: how, known: known }) }
    }

  pure def reset(task: Task): Task = endStream(task, Reset, Set())

  pure def withTask(t: State, g: int, task: Task): State =
    { ...t, tasks: t.tasks.set(g, task) }

  // Stream `x` sent nothing of the subgroup between what it sent before `o` and
  // `o`, and that is below `unsent` (`CachedObject::follows`).
  pure def follows(t: State, x: int, o: int, unsent: int): bool = {
    val before = delivered(t, x).filter(p => p < o)
    before != Set() and greatest(before) < unsent
  }

  // `send_stream`: an object that the open stream has no reason to take for the
  // next one goes on a new stream. Every ID the cache knows of is one it holds,
  // and those are read first.
  pure def nextOf(t: State, task: Task, o: int, proven: bool): Task =
    if (hasSender(task) and task.wire[length(task.wire) - 1].objs != Set()
      and o > task.unsent and not(proven))
      reset(task)
    else task

  // Object `o` went out on the stream of `task`.
  pure def wrote(task: Task, o: int): Task = {
    val last = length(task.wire) - 1
    { ...task,
      st: Reading,
      unsent: o + 1,
      given: if (task.given == o) o + 1 else task.given,
      wire: task.wire.replaceAt(last,
        { ...task.wire[last], objs: task.wire[last].objs.union(Set(o)) }) }
  }

  // No stream has `p`, and one stream delivered objects on both sides of it.
  pure def provenAbsent(t: State, p: int): bool =
    not(t.truth.contains(p))
      and STREAMS.exists(x =>
        delivered(t, x).exists(o => o < p) and delivered(t, x).exists(o => o > p))

  // The streams of run `g` that ended with a FIN.
  pure def finishedOf(t: State, g: int): Set[int] =
    STREAMS.filter(x => {
      val stream = t.streams.get(x)
      stream.st == Finished and stream.gen == g and stream.epoch != -1
        and stream.first != NONE
    })

  // Every cached object of the run from `since` on went out.
  pure def gaveAll(t: State, g: int, task: Task, since: int): bool =
    t.cached.filter(o => o >= since and o < runEnd(t, g)).subseteq(written(task))

  // `y` started past every object of the other streams of its run that ended
  // without a FIN.
  pure def tookOver(t: State, g: int, y: int): bool =
    STREAMS.forall(x =>
      t.streams.get(x).st != Cut or t.streams.get(x).gen != g
        or delivered(t, x).forall(o => o < t.streams.get(y).from))

  pure def givenUntil(t: State, task: Task): int =
    if (not(FIX_SPARSE)) task.given
    else range(0, PAST).foldl(task.given, (at, p) =>
      if (p == at and (provenAbsent(t, p) or written(task).contains(p))) at + 1
      else at)

  // `given_until == sent.unsent && reached_fin(..)`.
  pure def reachedFin(t: State, g: int, task: Task): bool = {
    val first = t.finFirst.get(g)
    val kept = FIX_SUPERSEDED or g == latest(t)
    val covered =
      givenUntil(t, task) >= task.unsent and first <= givenUntil(t, task)
    val handedOver =
      FIX_RESUMED and task.resumes > 0 and hasSender(task)
        and finishedOf(t, g).exists(y => tookOver(t, g, y))
        and gaveAll(t, g, task, task.since)
    kept and first != NONE and (covered or handedOver)
  }

  // Flags a reset of the task's stream that the relay had no reason for.
  pure def judgeReset(t: State, g: int, task: Task): State =
    if (not(hasSender(task))) t
    else {
      val since = task.since
      val gave = gaveAll(t, g, task, since)
      val needless = gave and finishedOf(t, g).exists(y =>
        between(since, t.streams.get(y).from).forall(p =>
          written(task).contains(p) or provenAbsent(t, p)))
      val handover = task.resumes > 0 and gave and not(needless)
        and finishedOf(t, g).exists(y => tookOver(t, g, y))
      val fed = t.open and g == latest(t)
      flag(flag(flag(t,
        needless, "resetWithNothingMissing"),
        handover, "resetAfterTakeover"),
        fed, "resetWhileStillFed")
    }

  pure def finishTask(t: State, g: int, task: Task): State = {
    val skipped = hasSender(task)
      and not(gaveAll(t, g, task, task.wire[length(task.wire) - 1].from))
    val known =
      STREAMS.filter(x => inTime(t, x) and t.streams.get(x).gen <= g)
    val ended =
      if (RESET_IF_PASSED and skipped) reset(task)
      else endStream(task, Fin, known)
    withTask(t, g, { ...ended, st: Ended })
  }

  pure def resetTask(t: State, g: int, task: Task): State =
    withTask(judgeReset(t, g, task), g, { ...reset(task), st: Ended })

  pure def readEnd(t: State, g: int): int =
    if (BOUND_OLD_RUN) runEnd(t, g) else NONE

  pure def nextCached(t: State, g: int, since: int): int =
    least(t.cached.filter(o => o >= since and o < readEnd(t, g)))

  pure def nextPartial(t: State, g: int, since: int): int = {
    val o = least(IDS.filter(o =>
      o >= since and o < readEnd(t, g) and t.partial.get(o) != -1))
    if (o < nextCached(t, g, since)) o else NONE
  }

  // Interruption: Forward 0, or a resume the task has not taken.
  pure def interrupted(t: State, task: Task): bool =
    t.paused or task.resumes != t.resumes

  pure def blocked(t: State, g: int): bool = {
    val task = t.tasks.get(g)
    if (interrupted(t, task)) t.paused and not(hasSender(task))
    else nextCached(t, g, task.unsent) == NONE
      and nextPartial(t, g, task.unsent) == NONE
      and runEnd(t, g) == NONE and t.open
  }

  pure def afterRead(t: State, g: int): State = {
    val task = t.tasks.get(g)
    val o = nextCached(t, g, task.unsent)
    val p = nextPartial(t, g, task.unsent)
    if (interrupted(t, task)) {
      val dropped = reset(task)
      if (t.paused) withTask(t, g, dropped)
      else {
        val at = larger(task.unsent, t.lar + 1)
        withTask(t, g,
          { ...dropped, since: at, unsent: at, given: at, resumes: t.resumes })
      }
    } else if (p != NONE) {
      val x = t.partial.get(p)
      val onto = openSender(nextOf(t, task, p, follows(t, x, p, task.unsent)))
      withTask(t, g, { ...onto, st: Forwarding({ x: x, o: p }) })
    } else if (o != NONE) {
      val proven = STREAMS.exists(x =>
        delivered(t, x).contains(o) and follows(t, x, o, task.unsent))
      withTask(t, g, wrote(openSender(nextOf(t, task, o, proven)), o))
    } else if (runEnd(t, g) != NONE or t.aborted) {
      if (reachedFin(t, g, task)) finishTask(t, g, task)
      else resetTask(t, g, task)
    } else {
      finishTask(t, g, task)
    }
  }

  // The partial object `o` of stream `x` ended: tasks forwarding it go on.
  pure def completePartial(t: State, x: int, o: int): State =
    RUNS.fold(t, (acc, g) => {
      val task = acc.tasks.get(g)
      if (task.st == Forwarding({ x: x, o: o })) withTask(acc, g, wrote(task, o))
      else acc
    })

  pure def abortPartial(t: State, x: int, o: int): State =
    RUNS.fold(t, (acc, g) => {
      val task = acc.tasks.get(g)
      if (task.st != Forwarding({ x: x, o: o })) acc
      else if (KEEP_AFTER_PARTIAL and acc.open and g == latest(acc))
        withTask(acc, g, { ...reset(task), st: Reading })
      else resetTask(acc, g, task)
    })

  // --- actions ---

  action init = {
    nondet truth = TRUTHS.oneOf()
    s' = {
      truth: truth,
      streams: STREAMS.mapBy(x => { st: Unopened, from: 0, next: 0,
        first: NONE, epoch: -1, gen: 0, piece: NONE }),
      cached: Set(), open: false, epoch: 0, guards: Set(), earliest: NONE,
      finFirst: RUNS.mapBy(g => NONE), finished: false, aborted: false,
      runs: [], partial: IDS.mapBy(o => -1),
      subscribed: false, start: 0, paused: false, pauses: 0, resumes: 0,
      lar: -1, tasks: RUNS.mapBy(g => noTask), bad: Set()
    }
  }

  // Streams are alike, so they open in the order of their numbers.
  action open = {
    nondet x = STREAMS.oneOf()
    nondet at = s.truth.union(Set(PAST)).oneOf()
    all {
      s.streams.get(x).st == Unopened,
      STREAMS.filter(y => y < x).forall(y => s.streams.get(y).st != Unopened),
      s' = openStream(s, x, at),
    }
  }

  action deliver = {
    nondet x = STREAMS.oneOf()
    val o = pending(s, x)
    all {
      s.streams.get(x).st == Sending and s.streams.get(x).piece == NONE,
      o != NONE,
      s' = insert(s, x, o),
    }
  }

  // `publish_partial` refuses a Location the cache holds or has arriving.
  action beginPartial = {
    nondet x = STREAMS.oneOf()
    val o = pending(s, x)
    all {
      PARTIALS,
      s.streams.get(x).st == Sending and s.streams.get(x).piece == NONE,
      o != NONE,
      s' = { ...s,
        streams: s.streams.set(x, { ...s.streams.get(x), piece: o }),
        partial:
          if (s.cached.contains(o) or s.partial.get(o) != -1) s.partial
          else s.partial.set(o, x) },
    }
  }

  action endPartial = {
    nondet x = STREAMS.oneOf()
    val o = s.streams.get(x).piece
    all {
      s.streams.get(x).st == Sending and o != NONE,
      val published = s.partial.get(o) == x
      val inserted = insert(s, x, o)
      val withdrawn =
        if (published) { ...inserted, partial: inserted.partial.set(o, -1) }
        else inserted
      s' = completePartial(withdrawn, x, o),
    }
  }

  action fin = {
    nondet x = STREAMS.oneOf()
    all {
      s.streams.get(x).st == Sending and s.streams.get(x).piece == NONE,
      pending(s, x) == NONE,
      s' = closeStream(
        { ...s, streams: s.streams.set(x, { ...s.streams.get(x), st: Finished }) },
        x, true),
    }
  }

  action cut = {
    nondet x = STREAMS.oneOf()
    val o = s.streams.get(x).piece
    all {
      s.streams.get(x).st == Sending,
      val published = o != NONE and s.partial.get(o) == x
      val dropped = { ...s,
        streams: s.streams.set(x, { ...s.streams.get(x), st: Cut, piece: NONE }),
        partial: if (published) s.partial.set(o, -1) else s.partial }
      val closed = closeStream(dropped, x, false)
      s' = if (published) abortPartial(closed, x, o) else closed,
    }
  }

  // From the start of the group, or past the Largest Object.
  action subscribe = {
    nondet start = Set(0, greatest(s.cached) + 1).oneOf()
    all {
      not(s.subscribed),
      s' = scan({ ...s, subscribed: true, start: start }),
    }
  }

  action pause = all {
    s.subscribed and not(s.paused) and s.pauses < MAX_PAUSES,
    s' = { ...s, paused: true, pauses: s.pauses + 1 },
  }

  // The Largest Object the relay states is the one its cache holds.
  action resume = all {
    s.paused,
    s' = scan({ ...s, paused: false, resumes: s.resumes + 1,
      lar: greatest(s.cached), start: greatest(s.cached) + 1 }),
  }

  action read = {
    nondet g = RUNS.oneOf()
    all {
      s.tasks.get(g).st == Reading,
      not(blocked(s, g)),
      s' = afterRead(s, g),
    }
  }

  action done = all { s' = s }

  action step = any {
    open, deliver, beginPartial, endPartial, fin, cut, subscribe, pause,
    resume, read, done,
  }

  // --- properties ---

  // A FIN claims every object from where its stream started. The ones a
  // stream the relay already had brings are missing for good.
  val finComplete = RUNS.forall(g => {
    val task = s.tasks.get(g)
    task.wire.indices().forall(i =>
      task.wire[i].end != Fin
        or task.wire[i].known.forall(x =>
          delivered(s, x).filter(o => o >= task.wire[i].from and o < runEnd(s, g))
            .subseteq(written(task))))
  })

  val atMostOnce = RUNS.forall(g => {
    val task = s.tasks.get(g)
    task.wire.indices().forall(i =>
      task.wire.indices().forall(j =>
        i == j or task.wire[i].objs.intersect(task.wire[j].objs) == Set()))
      and RUNS.forall(h =>
        h == g or written(task).intersect(written(s.tasks.get(h))) == Set())
  })

  // Once nothing more can happen, a viewer that got no stream at all has
  // nothing it should have got.
  val notSilentlyLost =
    (s.subscribed and not(s.paused)
      and STREAMS.forall(x => s.streams.get(x).st.in(Set(Unopened, Finished, Cut)))
      and RUNS.forall(g => s.tasks.get(g).st.in(Set(NotScheduled, Ended)))
      and RUNS.forall(g => length(s.tasks.get(g).wire) == 0))
    implies STREAMS.forall(x =>
      not(inTime(s, x)) or delivered(s, x).forall(o => o < s.start))

  // `bad` names the resets the relay had no reason for (see `judgeReset`).
  val noNeedlessReset = s.bad == Set()

  val safety = finComplete and atMostOnce and notSilentlyLost and noNeedlessReset
}

// The code as it is: two upstream streams.
// expect: violation
module egress_subgroup_runs_current {
  import egress_subgroup_runs(
    RESET_IF_PASSED = true, FIX_RESUMED = false, WAIT_FOR_SILENT = true,
    KEEP_AFTER_PARTIAL = true, FIX_SPARSE = false, FIX_SUPERSEDED = false,
    CHECK_COVERS = true, BOUND_OLD_RUN = true,
    TRUTHS = Set(Set(0, 1, 2), Set(0, 2, 3)), N_STREAMS = 2, PARTIALS = true,
    MAX_PAUSES = 0
  ).*
}

// expect: ok
module egress_subgroup_runs_fixed {
  import egress_subgroup_runs(
    RESET_IF_PASSED = true, FIX_RESUMED = true, WAIT_FOR_SILENT = true,
    KEEP_AFTER_PARTIAL = true, FIX_SPARSE = true, FIX_SUPERSEDED = true,
    CHECK_COVERS = true, BOUND_OLD_RUN = true,
    TRUTHS = Set(Set(0, 1, 2), Set(0, 2, 3)), N_STREAMS = 2, PARTIALS = true,
    MAX_PAUSES = 0
  ).*
}

// expect: ok
module egress_subgroup_runs_fixed_pause {
  import egress_subgroup_runs(
    RESET_IF_PASSED = true, FIX_RESUMED = true, WAIT_FOR_SILENT = true,
    KEEP_AFTER_PARTIAL = true, FIX_SPARSE = true, FIX_SUPERSEDED = true,
    CHECK_COVERS = true, BOUND_OLD_RUN = true,
    TRUTHS = Set(Set(0, 1, 2), Set(0, 2, 3)), N_STREAMS = 2, PARTIALS = true,
    MAX_PAUSES = 1
  ).*
}

// expect: ok
module egress_subgroup_runs_fixed_three_streams {
  import egress_subgroup_runs(
    RESET_IF_PASSED = true, FIX_RESUMED = true, WAIT_FOR_SILENT = true,
    KEEP_AFTER_PARTIAL = true, FIX_SPARSE = true, FIX_SUPERSEDED = true,
    CHECK_COVERS = true, BOUND_OLD_RUN = true,
    TRUTHS = Set(Set(0, 1, 2)), N_STREAMS = 3, PARTIALS = false,
    MAX_PAUSES = 0
  ).*
}

// expect: violation
module egress_subgroup_runs_without_reset_if_passed {
  import egress_subgroup_runs(
    RESET_IF_PASSED = false, FIX_RESUMED = true, WAIT_FOR_SILENT = true,
    KEEP_AFTER_PARTIAL = true, FIX_SPARSE = true, FIX_SUPERSEDED = true,
    CHECK_COVERS = true, BOUND_OLD_RUN = true,
    TRUTHS = Set(Set(0, 1, 2), Set(0, 2, 3)), N_STREAMS = 2, PARTIALS = true,
    MAX_PAUSES = 0
  ).*
}

// expect: violation
module egress_subgroup_runs_without_fix_resumed {
  import egress_subgroup_runs(
    RESET_IF_PASSED = true, FIX_RESUMED = false, WAIT_FOR_SILENT = true,
    KEEP_AFTER_PARTIAL = true, FIX_SPARSE = true, FIX_SUPERSEDED = true,
    CHECK_COVERS = true, BOUND_OLD_RUN = true,
    TRUTHS = Set(Set(0, 1, 2), Set(0, 2, 3)), N_STREAMS = 2, PARTIALS = true,
    MAX_PAUSES = 1
  ).*
}

// expect: violation
module egress_subgroup_runs_without_wait_for_silent {
  import egress_subgroup_runs(
    RESET_IF_PASSED = true, FIX_RESUMED = true, WAIT_FOR_SILENT = false,
    KEEP_AFTER_PARTIAL = true, FIX_SPARSE = true, FIX_SUPERSEDED = true,
    CHECK_COVERS = true, BOUND_OLD_RUN = true,
    TRUTHS = Set(Set(0, 1, 2), Set(0, 2, 3)), N_STREAMS = 2, PARTIALS = true,
    MAX_PAUSES = 0
  ).*
}

// expect: violation
module egress_subgroup_runs_without_keep_after_partial {
  import egress_subgroup_runs(
    RESET_IF_PASSED = true, FIX_RESUMED = true, WAIT_FOR_SILENT = true,
    KEEP_AFTER_PARTIAL = false, FIX_SPARSE = true, FIX_SUPERSEDED = true,
    CHECK_COVERS = true, BOUND_OLD_RUN = true,
    TRUTHS = Set(Set(0, 1, 2), Set(0, 2, 3)), N_STREAMS = 2, PARTIALS = true,
    MAX_PAUSES = 0
  ).*
}

// expect: violation
module egress_subgroup_runs_without_fix_sparse {
  import egress_subgroup_runs(
    RESET_IF_PASSED = true, FIX_RESUMED = true, WAIT_FOR_SILENT = true,
    KEEP_AFTER_PARTIAL = true, FIX_SPARSE = false, FIX_SUPERSEDED = true,
    CHECK_COVERS = true, BOUND_OLD_RUN = true,
    TRUTHS = Set(Set(0, 1, 2), Set(0, 2, 3)), N_STREAMS = 2, PARTIALS = true,
    MAX_PAUSES = 0
  ).*
}

// expect: violation
module egress_subgroup_runs_without_fix_superseded {
  import egress_subgroup_runs(
    RESET_IF_PASSED = true, FIX_RESUMED = true, WAIT_FOR_SILENT = true,
    KEEP_AFTER_PARTIAL = true, FIX_SPARSE = true, FIX_SUPERSEDED = false,
    CHECK_COVERS = true, BOUND_OLD_RUN = true,
    TRUTHS = Set(Set(0, 1, 2)), N_STREAMS = 3, PARTIALS = false,
    MAX_PAUSES = 0
  ).*
}

// expect: violation
module egress_subgroup_runs_without_covers_check {
  import egress_subgroup_runs(
    RESET_IF_PASSED = true, FIX_RESUMED = true, WAIT_FOR_SILENT = true,
    KEEP_AFTER_PARTIAL = true, FIX_SPARSE = true, FIX_SUPERSEDED = true,
    CHECK_COVERS = false, BOUND_OLD_RUN = true,
    TRUTHS = Set(Set(0, 1, 2), Set(0, 2, 3)), N_STREAMS = 2, PARTIALS = true,
    MAX_PAUSES = 0
  ).*
}

// expect: violation
module egress_subgroup_runs_without_run_bound {
  import egress_subgroup_runs(
    RESET_IF_PASSED = true, FIX_RESUMED = true, WAIT_FOR_SILENT = true,
    KEEP_AFTER_PARTIAL = true, FIX_SPARSE = true, FIX_SUPERSEDED = true,
    CHECK_COVERS = true, BOUND_OLD_RUN = false,
    TRUTHS = Set(Set(0, 1, 2), Set(0, 2, 3)), N_STREAMS = 2, PARTIALS = true,
    MAX_PAUSES = 0
  ).*
}

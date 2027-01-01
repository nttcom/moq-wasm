// The send task of one subgroup: GroupSender::send_stream, open_stream,
// drained, abandon_stream, SubgroupSource::{next, released, held,
// follow_restart} and interruption (services/relay/src/modules/data_plane/
// egress/group_sender.rs), with DeliveryControl::{apply_update, releases_held,
// resume_object_id, contains_group, is_past_end} (domain/delivery_control.rs),
// SubscribeUpdate::{handle, apply} (control_plane/sequences/
// subscribe_update.rs) and TrackCache::next_subgroup_object_for.
//
// The awaits of the task, and the action that stands for what follows each:
// - `source.next` (under `unless_preempted`): `read`. It is one action because
//   `next` checks the control again after the cache read, without an await.
// - the wait for stream credit in `open_stream`: `openDone` or `openFail`, and
//   `openCancel` when the delivery is interrupted meanwhile.
// - the header write in `open_stream`: `headerDone`, and `headerCancel` with
//   FIX_HEADER_PAUSE. It has no deadline and the control is not watched.
// - the object write (`send_object`, `forward_partial`): `writeDone` or
//   `writeTimeout`. The control is not watched while it waits.
// - `source.held`: `release` (the `released` arm) and `giveUp` (the `over` arm).
// - `drained`: `acknowledged` or `drainTimeout`.
// - `sending_bytes.hold`, `object.load`, `sender.close` and `sender.reset`
//   have no action: the task reads the control again after the first, and
//   nothing in this model can tell the others apart from the step before them.
//
// An update runs next to the task, on the session worker's thread, and is two
// actions: `take` (TakenAt::now) and `applyUpdate`, which changes the control.
// The cache takes objects in between. The Largest Object the update is applied
// with is the one at `take`, moved past what arrived since and was evicted
// again (TakenAt::largest). `take` also marks the delivery `resuming`, which
// ends when the update is applied or given up.
// Without MARK_EVERY_UPDATE it marks only an update that turns Forward on, and
// may also not mark it. A subscription's updates are handled one at a time
// (SessionWorker::follow_up_or_hold).
//
// Positions are relative to the group of the subgroup: BEFORE (-1) is an
// earlier group (for largest_at_restart, also no object at all), 0..2 an
// Object ID of this group, AFTER (10) a later group. `start` is the Start
// Location, `pastEnd` whether the End Group lies before this group. The task
// starts with Forward 1, as the scheduler makes it, before the first object of
// the subgroup.
//
// SKIPPABLE objects are refused with `Refusal::Nothing` (a DoesNotExist status
// to a draft-18 subscriber): the stream stays open and gets nothing.
//
// Left out: payload pieces and partial objects, an object whose payload cannot
// be loaded (`ObjectSendFailure::Lost`), the bytes budget, datagrams, draft-14
// single preference, unencodable Location and Extension Headers, malformed
// tracks, a subgroup reopened after an abort (so `given_until` and
// `reached_fin`, which need a second upstream stream, have no effect), FETCH
// refills of evicted objects, Subscriber Priority and group position changes,
// preemption and stream credit (egress_stream_credit.qnt: here an open
// succeeds or fails at any time), failed header and object writes (the
// subscriber left), and the end of the schedule (`schedule_over`).
//
// Also left out: the scheduler, but for the Start Location it keeps
// (SchedulePosition). It never takes a run twice (ScheduledRuns::record). It
// ends the whole subscription when it sees an End Group at or below a group
// the cache holds or has open (EgressScheduler::range_ended), so an update that
// narrows the End Group past this group loses objects only when the scheduler
// does not see that value. It handles no wake while a delivery is `resuming`
// and drops none, so it takes a subgroup that opened meanwhile
// (egress_scheduler.qnt).
//
// From this directory (Apalache needs Java 21+):
// npx -y @informalsystems/quint@0.34.0 test --main egress_send_task_tests egress_send_task.qnt
// npx -y @informalsystems/quint@0.34.0 run --main egress_send_task_fixed --invariant safety --max-steps 30 egress_send_task.qnt
// ../../moqt/models/check.sh ../../relay/models/egress_send_task.qnt
//
// Model-based test (egress/group_sender/model_based_tests.rs): replays
// `egress_send_task_current` (`traceStep`) on the real send task, polled by
// hand against a transport the test completes. It applies an update itself, as
// the two files below do, so CI warns when they change. It does not compare the
// codes of resets, and random traces do not reach
// `resetByAnEarlierStreamsDeadline`, which takes a pause after a write, a
// resume, and a second stream that gives the subscriber nothing.
//
// models: services/relay/src/modules/control_plane/sequences/subscribe.rs
// models: services/relay/src/modules/control_plane/sequences/subscribe_update.rs
module egress_send_task {
  // Known defects. docs/todos/medium/relay-update-loses-groups-already-scheduled.md:
  // the scheduler takes the subgroup again once it is in range again.
  const FIX_PAST_END: bool
  // docs/todos/medium/relay-preempt-stream-blocked-in-header.md: a pause ends
  // the header write too. As the code is, cancelling it would leave
  // nothing to reset: StreamSender::send_object takes its header sender first.
  const FIX_HEADER_PAUSE: bool
  // With FIX_PAST_END: the run is taken again from the task's `unsent`, not
  // from the scheduler's own position.
  const RESCHEDULE_CARRIES_UNSENT: bool
  // docs/todos/medium/relay-egress-open-stream-state.md: the Held path clears
  // `last_deadline`.
  const FIX_LAST_DEADLINE: bool
  // Guards the code has. `false` turns one off.
  // The wait for stream credit is given up when the group would be held.
  const PAUSE_ENDS_OPEN: bool
  // Every update marks the delivery `resuming` from before its read of the
  // Largest Object until it is applied, not only one that waits for a paused
  // publisher.
  const MARK_EVERY_UPDATE: bool
  // The send task decides nothing from the cache while a delivery is
  // `resuming`: it neither sends, skips nor ends until the update is applied.
  const WAIT_WHILE_APPLYING: bool
  const RECHECK_AFTER_OPEN: bool
  const CHECK_RESUMES: bool
  const RESET_ON_EVICTION: bool
  const RESET_BELOW_START: bool

  const STARTS: Set[int]
  const SKIPPABLE: Set[int]
  const HAS_TIMEOUT: bool
  const MAX_UPDATES: int
  const MAX_EVICTIONS: int

  pure val BEFORE = -1
  pure val AFTER = 10
  pure val NONE = 100
  pure val IDS = Set(0, 1, 2)

  pure def larger(a: int, b: int): int = if (a > b) a else b
  pure def smaller(a: int, b: int): int = if (a < b) a else b

  type Upstream = UpOpen | UpFin | UpAborted

  type Control = {
    forward: bool, resuming: bool, start: int, pastEnd: bool,
    lar: int, restarts: int, resumes: int
  }

  type Reason = Finished | LeftRange | NotResumed | UpstreamAborted | Timeout | OpenFailed

  type Task =
    Reading | Opening(int) | Header(int) | Writing(int) | Held | Draining
    | Ended(Reason)

  type StreamEnd = Open | Fin | Reset
  // `paused`: Forward turned off while the stream was open.
  type Stream = { objs: List[int], end: StreamEnd, paused: bool }

  // An update that was taken and is not applied yet; `lar` is the Largest
  // Object it is to be applied with.
  type Update = { taken: bool, f: bool, start: int, pastEnd: bool, lar: int }

  type State = {
    // The cache and the upstream.
    nextId: int, evicted: Set[int], upstream: Upstream, later: bool,
    // The subscription, and the Start Location the scheduler keeps.
    control: Control, pending: Update, updates: int, schedStart: int,
    // The task.
    task: Task, unsent: int, resumes: int, restarts: int,
    // The index of the stream whose object set `last_deadline`; -1 is unset.
    deadline: int,
    // What the subscriber got.
    wire: List[Stream],
    // Properties already broken.
    bad: Set[str]
  }

  var s: State

  pure def cached(t: State, o: int): bool = o < t.nextId and not(t.evicted.contains(o))
  pure def largest(t: State): int = if (t.later) AFTER else t.nextId - 1

  // DeliveryControl::apply_update.
  pure def apply(c: Control, f: bool, start: int, pastEnd: bool, at: int): Control = {
    val restarts = start < c.start
    val resumes = not(c.forward) and f
    { forward: f, resuming: false, start: start, pastEnd: pastEnd,
      lar: if (restarts or resumes) at else c.lar,
      restarts: c.restarts + (if (restarts) 1 else 0),
      resumes: c.resumes + (if (resumes) 1 else 0) }
  }

  pure val NO_UPDATE =
    { taken: false, f: false, start: BEFORE, pastEnd: false, lar: BEFORE }

  pure def releasesHeld(c: Control): bool = c.pastEnd or (c.forward and c.start != AFTER)

  // DeliveryControl::resume_object_id.
  pure def resumeObjectId(c: Control, unsent: int): int =
    if (c.lar == AFTER) NONE
    else larger(larger(unsent, c.lar + 1), larger(c.start, 0))

  // SubgroupSource::follow_restart, with resolve_start_location.
  pure def followRestart(c: Control): int =
    if (c.start == AFTER or c.lar == AFTER) NONE
    else larger(larger(c.start, 0), c.lar + 1)

  // SchedulePosition::follow, and the Object ID a task made from it starts at.
  pure def schedulerFollow(at: int, c: Control, restarted: bool): int =
    if (restarted) followRestart(c)
    else if (at != NONE and c.start > at) c.start
    else at
  pure def schedulerCursor(at: int): int =
    if (at >= AFTER) NONE else larger(at, 0)

  // `interruption`, without the Subscriber Priority.
  pure def holds(t: State): bool =
    t.control.start == AFTER or not(t.control.forward)
      or (CHECK_RESUMES and t.control.resumes != t.resumes)
  pure def interrupted(t: State): bool = t.control.pastEnd or holds(t)

  // Whether an object may be chosen for sending under the control as it is.
  pure def wantedNow(c: Control, o: int): bool =
    c.forward and c.start != AFTER and not(c.pastEnd) and o >= c.start

  pure def hasSender(t: State): bool =
    length(t.wire) > 0 and t.wire[length(t.wire) - 1].end == Open
  pure def current(t: State): int = length(t.wire) - 1
  // A stream cannot go back to a lower Object ID once it was given an object.
  // The code counts a refused one too; no start here lies below one.
  pure def cannotGoBack(t: State): bool =
    hasSender(t) and length(t.wire[current(t)].objs) > 0

  pure def written(t: State): Set[int] =
    t.wire.indices().fold(Set(), (acc, i) =>
      t.wire[i].objs.indices().fold(acc, (ids, j) => ids.union(Set(t.wire[i].objs[j]))))

  // Ends the current stream, if the task has one.
  pure def endStream(t: State, how: StreamEnd): State =
    if (not(hasSender(t))) t
    else { ...t, wire: t.wire.replaceAt(current(t), { ...t.wire[current(t)], end: how }) }

  // `abandon_stream`; the Held arm does not clear `last_deadline`.
  pure def abandon(t: State): State = { ...endStream(t, Reset), deadline: -1 }

  pure def flag(t: State, broken: bool, name: str): State =
    if (broken) { ...t, bad: t.bad.union(Set(name)) } else t

  // The object the task sends next, on a new stream or on the current one.
  pure def choose(t: State, o: int): State = {
    val checked = flag(t, not(wantedNow(t.control, o)), "chosenWhileNotWanted")
    if (hasSender(t))
      flag({ ...checked, task: Writing(o) },
        t.wire[current(t)].paused, "streamContinuedAfterResume")
    else { ...checked, task: Opening(o) }
  }

  // The FIN claims every object from the first of the stream to the end.
  pure def finish(t: State): State = {
    val objs = t.wire[current(t)].objs
    val gap = length(objs) > 0 and IDS.exists(o =>
      o > objs[0] and o < t.nextId and not(SKIPPABLE.contains(o))
        and not(objs.indices().exists(i => objs[i] == o)))
    flag({ ...endStream(t, Fin), task: Draining }, gap, "finWithAGap")
  }

  // `next_subgroup_object_for`: the next cached object at or past `unsent`,
  // and the last evicted one before it.
  pure def nextCached(t: State): int =
    IDS.filter(o => o >= t.unsent and cached(t, o)).fold(NONE, (a, o) => smaller(a, o))
  pure def lostBefore(t: State): int =
    t.evicted.filter(o => o >= t.unsent and o < nextCached(t)).fold(-1, (a, o) => larger(a, o))
  pure def readBlocked(t: State): bool =
    not(interrupted(t)) and t.control.restarts == t.restarts
      and nextCached(t) == NONE and lostBefore(t) == -1 and t.upstream == UpOpen

  pure def afterRead(t: State): State = {
    val found = nextCached(t)
    val lost = lostBefore(t)
    if (t.control.pastEnd) { ...endStream(t, Reset), task: Ended(LeftRange) }
    else if (holds(t))
      { ...endStream(t, Reset), task: Held,
        deadline: if (FIX_LAST_DEADLINE) -1 else t.deadline }
    else if (t.control.restarts != t.restarts) {
      val first = followRestart(t.control)
      { ...t, restarts: t.control.restarts,
        unsent: if (first != NONE and not(cannotGoBack(t))) smaller(t.unsent, first) else t.unsent }
    }
    else if (lost >= 0)
      { ...(if (RESET_ON_EVICTION) abandon(t) else t), unsent: lost + 1 }
    else if (found != NONE) {
      if (found < t.control.start)
        { ...(if (RESET_BELOW_START) abandon(t) else t), unsent: found + 1 }
      else choose(t, found)
    }
    else if (t.upstream == UpAborted) { ...endStream(t, Reset), task: Ended(UpstreamAborted) }
    else if (hasSender(t)) finish(t)
    else { ...t, task: Ended(Finished) }
  }

  action init = {
    nondet start = STARTS.exclude(Set(AFTER)).oneOf()
    s' = {
      nextId: 0, evicted: Set(), upstream: UpOpen, later: false,
      control: { forward: true, resuming: false, start: start, pastEnd: false,
        lar: BEFORE, restarts: 0, resumes: 0 },
      pending: NO_UPDATE, updates: 0, schedStart: start,
      task: Reading, unsent: larger(start, 0), resumes: 0, restarts: 0,
      deadline: -1, wire: [], bad: Set()
    }
  }

  // The cache and the upstream.
  action arrive = all {
    s.upstream == UpOpen, s.nextId < 3,
    s' = { ...s, nextId: s.nextId + 1 }
  }
  action finishUpstream = all {
    s.upstream == UpOpen,
    s' = { ...s, upstream: UpFin }
  }
  action abortUpstream = all {
    s.upstream == UpOpen,
    s' = { ...s, upstream: UpAborted }
  }
  // A later group begins, which moves the Largest Object past this group.
  action laterGroup = all {
    not(s.later),
    s' = { ...s, later: true }
  }
  action evict(o: int): bool = all {
    cached(s, o), s.evicted.size() < MAX_EVICTIONS,
    s' = { ...s, evicted: s.evicted.union(Set(o)),
      pending: if (s.pending.taken) { ...s.pending, lar: larger(s.pending.lar, o) }
        else s.pending }
  }

  // The subscription. TakenAt::now, after `mark_resuming_delivery` if `mark`.
  action take(f: bool, start: int, pastEnd: bool, mark: bool): bool = all {
    s.updates < MAX_UPDATES, not(s.pending.taken),
    // An update that changes nothing only delays the task.
    f != s.control.forward or start != s.control.start or pastEnd != s.control.pastEnd,
    if (MARK_EVERY_UPDATE) mark else (mark implies (not(s.control.forward) and f)),
    s' = { ...s, updates: s.updates + 1,
      pending: { taken: true, f: f, start: start, pastEnd: pastEnd, lar: largest(s) },
      control: { ...s.control, resuming: mark } }
  }
  // SubscribeUpdate::apply.
  action applyUpdate = all {
    s.pending.taken,
    val u = s.pending
    val c = apply(s.control, u.f, u.start, u.pastEnd, u.lar)
    val restarted = c.restarts != s.control.restarts or c.resumes != s.control.resumes
    val wire =
      if (s.control.forward and not(u.f) and hasSender(s))
        s.wire.replaceAt(current(s), { ...s.wire[current(s)], paused: true })
      else s.wire
    s' = { ...s, pending: NO_UPDATE, control: c, wire: wire,
      schedStart: schedulerFollow(s.schedStart, c, restarted) }
  }
  // The wait for a paused publisher is given up (ResumingDelivery dropped).
  action giveUpResume = all {
    s.pending.taken, s.control.resuming, not(s.control.forward), s.pending.f,
    s' = { ...s, pending: NO_UPDATE, control: { ...s.control, resuming: false } }
  }

  // The task.

  // WAIT_WHILE_APPLYING: only what the control says is acted on.
  pure def waitsForApply(t: State): bool =
    WAIT_WHILE_APPLYING and t.control.resuming and not(interrupted(t))
      and t.control.restarts == t.restarts

  action read = all {
    s.task == Reading, not(readBlocked(s)), not(waitsForApply(s)),
    s' = afterRead(s)
  }

  // PAUSE_ENDS_OPEN drops the open rather than let it finish or fail.
  pure def openMayEnd(t: State): bool = not(PAUSE_ENDS_OPEN) or not(interrupted(t))

  // Stream credit arrives.
  action openDone = match s.task {
    | Opening(o) => all {
        openMayEnd(s),
        val opened = { ...s, task: Header(o),
          wire: s.wire.append({ objs: [], end: Open, paused: false }) }
        s' = flag(opened, interrupted(s), "openOutlivedItsPause")
      }
    | _ => all { false, s' = s }
  }

  // No stream within STREAM_CREDIT_TIMEOUT or the delivery timeout, or a
  // failed open: the task ends, and without a delivery timeout so does the
  // subscription.
  action openFail = match s.task {
    | Opening(_) => all {
        openMayEnd(s),
        s' = flag({ ...s, task: Ended(OpenFailed) }, interrupted(s), "openOutlivedItsPause")
      }
    | _ => all { false, s' = s }
  }

  action openCancel = match s.task {
    | Opening(_) => all {
        PAUSE_ENDS_OPEN, interrupted(s),
        s' = { ...s, task: Reading }
      }
    | _ => all { false, s' = s }
  }

  action headerDone = match s.task {
    | Header(o) => all {
        not(FIX_HEADER_PAUSE) or not(interrupted(s)),
        val checked = flag(s, interrupted(s), "headerOutlivedItsPause")
        s' = { ...checked, task: if (RECHECK_AFTER_OPEN) Reading else Writing(o),
          bad: if (not(RECHECK_AFTER_OPEN) and not(wantedNow(s.control, o)))
            checked.bad.union(Set("chosenWhileNotWanted")) else checked.bad }
      }
    | _ => all { false, s' = s }
  }

  action headerCancel = match s.task {
    | Header(_) => all {
        FIX_HEADER_PAUSE, interrupted(s),
        s' = { ...endStream(s, Reset), task: Reading }
      }
    | _ => all { false, s' = s }
  }

  action writeDone = match s.task {
    | Writing(o) => all {
        if (SKIPPABLE.contains(o))
          s' = { ...s, task: Reading, unsent: o + 1 }
        else {
          val stream = s.wire[current(s)]
          val last = length(stream.objs) - 1
          val checked = flag(flag(s,
            length(stream.objs) > 0 and stream.objs[last] >= o, "objectIdsNotIncreasing"),
            written(s).contains(o), "writtenTwice")
          s' = { ...checked, task: Reading, unsent: o + 1,
            deadline: if (HAS_TIMEOUT) current(s) else -1,
            wire: s.wire.replaceAt(current(s), { ...stream, objs: stream.objs.append(o) }) }
        }
      }
    | _ => all { false, s' = s }
  }

  action writeTimeout = match s.task {
    | Writing(_) => all {
        HAS_TIMEOUT,
        s' = { ...endStream(s, Reset), task: Ended(Timeout) }
      }
    | _ => all { false, s' = s }
  }

  // The `released` arm. Past the End Group the code ends the task as
  // `not_resumed`; it is LeftRange here so that FIX_PAST_END takes it again.
  action release = all {
    s.task == Held, releasesHeld(s.control),
    val cursor = resumeObjectId(s.control, s.unsent)
    s' = if (s.control.pastEnd) { ...s, task: Ended(LeftRange) }
      else if (cursor == NONE) { ...s, task: Ended(NotResumed), resumes: s.control.resumes }
      else { ...s, task: Reading, unsent: cursor, resumes: s.control.resumes }
  }

  action giveUp = all {
    s.task == Held, not(releasesHeld(s.control)),
    s.upstream != UpOpen, not(s.control.resuming),
    s' = { ...s, task: Ended(NotResumed) }
  }

  action acknowledged = all {
    s.task == Draining,
    s' = { ...s, task: Ended(Finished) }
  }

  // The deadline passes before the closed stream is acknowledged.
  action drainTimeout = all {
    s.task == Draining, s.deadline >= 0,
    val reset = { ...s, task: Ended(Timeout),
      wire: s.wire.replaceAt(current(s), { ...s.wire[current(s)], end: Reset }) }
    s' = flag(reset, s.deadline != current(s), "resetByAnEarlierStreamsDeadline")
  }

  // FIX_PAST_END: the scheduler takes the subgroup again.
  pure def rescheduleCursor(t: State): int =
    if (RESCHEDULE_CARRIES_UNSENT) resumeObjectId(t.control, t.unsent)
    else schedulerCursor(t.schedStart)

  pure def reschedulable(t: State): bool =
    FIX_PAST_END and t.task == Ended(LeftRange) and not(t.control.pastEnd)
      and not(t.control.resuming) and releasesHeld(t.control)
      and rescheduleCursor(t) != NONE

  // With `unsent` carried back the task also keeps `restarts`, so its next read
  // follows a Start Location that moved back meanwhile. A task made from the
  // scheduler's position has the control's.
  action reschedule = all {
    reschedulable(s),
    s' = { ...s, task: Reading, unsent: rescheduleCursor(s), resumes: s.control.resumes,
      restarts: if (RESCHEDULE_CARRIES_UNSENT) s.restarts else s.control.restarts,
      deadline: -1 }
  }

  action step = any {
    arrive, finishUpstream, abortUpstream, laterGroup,
    nondet o = IDS.oneOf()
    evict(o),
    nondet f = Set(false, true).oneOf()
    nondet start = STARTS.oneOf()
    nondet pastEnd = Set(false, true).oneOf()
    nondet mark = Set(false, true).oneOf()
    take(f, start, pastEnd, mark),
    applyUpdate,
    giveUpResume,
    read, openDone, openFail, openCancel, headerDone, headerCancel,
    writeDone, writeTimeout,
    release, giveUp, acknowledged, drainTimeout, reschedule,
  }

  // `step` as the model-based test draws it (`--step`). What carries the
  // delivery on is drawn most and what ends it least: otherwise few traces
  // reach a write or a second stream. `nondet` tries its other values when
  // nothing can happen under the one it drew. An End Group before the group and
  // a new Start Location are picked one time in four.
  action traceStep = {
    nondet kind = 0.to(39).oneOf()
    if (kind == 0) any { finishUpstream, abortUpstream, laterGroup, giveUp }
    else if (kind <= 4) any {
      nondet o = IDS.oneOf()
      evict(o),
      nondet f = Set(false, true).oneOf()
      nondet start = STARTS.oneOf()
      nondet moves = 0.to(3).oneOf()
      nondet n = 0.to(3).oneOf()
      take(f, if (moves == 0) start else s.control.start, n == 0, true),
      giveUpResume, openFail, writeTimeout,
    }
    else any {
      arrive, read, openDone, openCancel, headerDone, writeDone, release,
      acknowledged, drainTimeout, applyUpdate,
    }
  }

  // The task has ended, or only a change from outside can move it again. An
  // update that is not applied yet may still move it.
  val quiescent = match s.task {
    | Reading => readBlocked(s) and not(s.pending.taken)
    | Held => not(releasesHeld(s.control))
        and (s.upstream == UpOpen or s.control.resuming)
    | Draining => not(s.pending.taken)
    | Ended(reason) => not(s.pending.taken) and not(Set(Timeout, OpenFailed).contains(reason))
        and not(reschedulable(s))
    | _ => false
  }

  // Every object that is cached, wanted and after the Largest Object at the
  // last restart was written.
  val noLoss = quiescent implies IDS.forall(o =>
    (cached(s, o) and wantedNow(s.control, o) and o > s.control.lar
      and not(SKIPPABLE.contains(o))) implies written(s).contains(o))

  // draft-18 §11.4.3 lets a subgroup be reopened; no object goes out twice.
  val writtenOnce = not(s.bad.contains("writtenTwice"))

  val safety = noLoss and s.bad == Set()
}

// expect: violation
// mbt: modules::data_plane::egress::group_sender::model_based_tests::the_code_follows_every_trace_of_the_model --max-steps 40 --step traceStep --no-invariant
module egress_send_task_current {
  import egress_send_task(
    FIX_PAST_END = false, PAUSE_ENDS_OPEN = true,
    FIX_HEADER_PAUSE = false, FIX_LAST_DEADLINE = false,
    MARK_EVERY_UPDATE = true,
    WAIT_WHILE_APPLYING = true,
    RESCHEDULE_CARRIES_UNSENT = true,
    RECHECK_AFTER_OPEN = true, CHECK_RESUMES = true,
    RESET_ON_EVICTION = true, RESET_BELOW_START = true,
    STARTS = Set(-1, 2, 10), SKIPPABLE = Set(1),
    HAS_TIMEOUT = true, MAX_UPDATES = 2, MAX_EVICTIONS = 1
  ).*
}

// expect: ok
module egress_send_task_fixed {
  import egress_send_task(
    FIX_PAST_END = true, PAUSE_ENDS_OPEN = true,
    FIX_HEADER_PAUSE = true, FIX_LAST_DEADLINE = true,
    MARK_EVERY_UPDATE = true,
    WAIT_WHILE_APPLYING = true,
    RESCHEDULE_CARRIES_UNSENT = true,
    RECHECK_AFTER_OPEN = true, CHECK_RESUMES = true,
    RESET_ON_EVICTION = true, RESET_BELOW_START = true,
    STARTS = Set(-1, 2, 10), SKIPPABLE = Set(1),
    HAS_TIMEOUT = true, MAX_UPDATES = 2, MAX_EVICTIONS = 1
  ).*
}

// expect: ok
module egress_send_task_fixed_three_updates {
  import egress_send_task(
    FIX_PAST_END = true, PAUSE_ENDS_OPEN = true,
    FIX_HEADER_PAUSE = true, FIX_LAST_DEADLINE = true,
    MARK_EVERY_UPDATE = true,
    WAIT_WHILE_APPLYING = true,
    RESCHEDULE_CARRIES_UNSENT = true,
    RECHECK_AFTER_OPEN = true, CHECK_RESUMES = true,
    RESET_ON_EVICTION = true, RESET_BELOW_START = true,
    STARTS = Set(-1, 2, 10), SKIPPABLE = Set(),
    HAS_TIMEOUT = true, MAX_UPDATES = 3, MAX_EVICTIONS = 1
  ).*
}

// expect: violation
module egress_send_task_without_fix_past_end {
  import egress_send_task(
    FIX_PAST_END = false, PAUSE_ENDS_OPEN = true,
    FIX_HEADER_PAUSE = true, FIX_LAST_DEADLINE = true,
    MARK_EVERY_UPDATE = true,
    WAIT_WHILE_APPLYING = true,
    RESCHEDULE_CARRIES_UNSENT = true,
    RECHECK_AFTER_OPEN = true, CHECK_RESUMES = true,
    RESET_ON_EVICTION = true, RESET_BELOW_START = true,
    STARTS = Set(-1, 2, 10), SKIPPABLE = Set(1),
    HAS_TIMEOUT = true, MAX_UPDATES = 2, MAX_EVICTIONS = 1
  ).*
}

// expect: violation
module egress_send_task_without_pause_ends_open {
  import egress_send_task(
    FIX_PAST_END = true, PAUSE_ENDS_OPEN = false,
    FIX_HEADER_PAUSE = true, FIX_LAST_DEADLINE = true,
    MARK_EVERY_UPDATE = true,
    WAIT_WHILE_APPLYING = true,
    RESCHEDULE_CARRIES_UNSENT = true,
    RECHECK_AFTER_OPEN = true, CHECK_RESUMES = true,
    RESET_ON_EVICTION = true, RESET_BELOW_START = true,
    STARTS = Set(-1, 2, 10), SKIPPABLE = Set(1),
    HAS_TIMEOUT = true, MAX_UPDATES = 2, MAX_EVICTIONS = 1
  ).*
}

// expect: violation
module egress_send_task_without_fix_header_pause {
  import egress_send_task(
    FIX_PAST_END = true, PAUSE_ENDS_OPEN = true,
    FIX_HEADER_PAUSE = false, FIX_LAST_DEADLINE = true,
    MARK_EVERY_UPDATE = true,
    WAIT_WHILE_APPLYING = true,
    RESCHEDULE_CARRIES_UNSENT = true,
    RECHECK_AFTER_OPEN = true, CHECK_RESUMES = true,
    RESET_ON_EVICTION = true, RESET_BELOW_START = true,
    STARTS = Set(-1, 2, 10), SKIPPABLE = Set(1),
    HAS_TIMEOUT = true, MAX_UPDATES = 2, MAX_EVICTIONS = 1
  ).*
}

// expect: violation
module egress_send_task_without_fix_last_deadline {
  import egress_send_task(
    FIX_PAST_END = true, PAUSE_ENDS_OPEN = true,
    FIX_HEADER_PAUSE = true, FIX_LAST_DEADLINE = false,
    MARK_EVERY_UPDATE = true,
    WAIT_WHILE_APPLYING = true,
    RESCHEDULE_CARRIES_UNSENT = true,
    RECHECK_AFTER_OPEN = true, CHECK_RESUMES = true,
    RESET_ON_EVICTION = true, RESET_BELOW_START = true,
    STARTS = Set(-1, 2, 10), SKIPPABLE = Set(1),
    HAS_TIMEOUT = true, MAX_UPDATES = 2, MAX_EVICTIONS = 1
  ).*
}

// expect: violation
module egress_send_task_without_mark_every_update {
  import egress_send_task(
    FIX_PAST_END = true, PAUSE_ENDS_OPEN = true,
    FIX_HEADER_PAUSE = true, FIX_LAST_DEADLINE = true,
    MARK_EVERY_UPDATE = false,
    WAIT_WHILE_APPLYING = true,
    RESCHEDULE_CARRIES_UNSENT = true,
    RECHECK_AFTER_OPEN = true, CHECK_RESUMES = true,
    RESET_ON_EVICTION = true, RESET_BELOW_START = true,
    STARTS = Set(-1, 2, 10), SKIPPABLE = Set(1),
    HAS_TIMEOUT = true, MAX_UPDATES = 2, MAX_EVICTIONS = 1
  ).*
}

// expect: violation
module egress_send_task_without_wait_while_applying {
  import egress_send_task(
    FIX_PAST_END = true, PAUSE_ENDS_OPEN = true,
    FIX_HEADER_PAUSE = true, FIX_LAST_DEADLINE = true,
    MARK_EVERY_UPDATE = true,
    WAIT_WHILE_APPLYING = false,
    RESCHEDULE_CARRIES_UNSENT = true,
    RECHECK_AFTER_OPEN = true, CHECK_RESUMES = true,
    RESET_ON_EVICTION = true, RESET_BELOW_START = true,
    STARTS = Set(-1, 2, 10), SKIPPABLE = Set(1),
    HAS_TIMEOUT = true, MAX_UPDATES = 2, MAX_EVICTIONS = 1
  ).*
}

// expect: violation
module egress_send_task_without_reschedule_carries_unsent {
  import egress_send_task(
    FIX_PAST_END = true, PAUSE_ENDS_OPEN = true,
    FIX_HEADER_PAUSE = true, FIX_LAST_DEADLINE = true,
    MARK_EVERY_UPDATE = true,
    WAIT_WHILE_APPLYING = true,
    RESCHEDULE_CARRIES_UNSENT = false,
    RECHECK_AFTER_OPEN = true, CHECK_RESUMES = true,
    RESET_ON_EVICTION = true, RESET_BELOW_START = true,
    STARTS = Set(-1, 2, 10), SKIPPABLE = Set(1),
    HAS_TIMEOUT = true, MAX_UPDATES = 2, MAX_EVICTIONS = 1
  ).*
}

// expect: violation
module egress_send_task_without_recheck_after_open {
  import egress_send_task(
    FIX_PAST_END = true, PAUSE_ENDS_OPEN = true,
    FIX_HEADER_PAUSE = true, FIX_LAST_DEADLINE = true,
    MARK_EVERY_UPDATE = true,
    WAIT_WHILE_APPLYING = true,
    RESCHEDULE_CARRIES_UNSENT = true,
    RECHECK_AFTER_OPEN = false, CHECK_RESUMES = true,
    RESET_ON_EVICTION = true, RESET_BELOW_START = true,
    STARTS = Set(-1, 2, 10), SKIPPABLE = Set(1),
    HAS_TIMEOUT = true, MAX_UPDATES = 2, MAX_EVICTIONS = 1
  ).*
}

// expect: violation
module egress_send_task_without_resumes_check {
  import egress_send_task(
    FIX_PAST_END = true, PAUSE_ENDS_OPEN = true,
    FIX_HEADER_PAUSE = true, FIX_LAST_DEADLINE = true,
    MARK_EVERY_UPDATE = true,
    WAIT_WHILE_APPLYING = true,
    RESCHEDULE_CARRIES_UNSENT = true,
    RECHECK_AFTER_OPEN = true, CHECK_RESUMES = false,
    RESET_ON_EVICTION = true, RESET_BELOW_START = true,
    STARTS = Set(-1, 2, 10), SKIPPABLE = Set(1),
    HAS_TIMEOUT = true, MAX_UPDATES = 2, MAX_EVICTIONS = 1
  ).*
}

// expect: violation
module egress_send_task_without_reset_on_eviction {
  import egress_send_task(
    FIX_PAST_END = true, PAUSE_ENDS_OPEN = true,
    FIX_HEADER_PAUSE = true, FIX_LAST_DEADLINE = true,
    MARK_EVERY_UPDATE = true,
    WAIT_WHILE_APPLYING = true,
    RESCHEDULE_CARRIES_UNSENT = true,
    RECHECK_AFTER_OPEN = true, CHECK_RESUMES = true,
    RESET_ON_EVICTION = false, RESET_BELOW_START = true,
    STARTS = Set(-1, 2, 10), SKIPPABLE = Set(1),
    HAS_TIMEOUT = true, MAX_UPDATES = 2, MAX_EVICTIONS = 1
  ).*
}

// expect: violation
module egress_send_task_without_reset_below_start {
  import egress_send_task(
    FIX_PAST_END = true, PAUSE_ENDS_OPEN = true,
    FIX_HEADER_PAUSE = true, FIX_LAST_DEADLINE = true,
    MARK_EVERY_UPDATE = true,
    WAIT_WHILE_APPLYING = true,
    RESCHEDULE_CARRIES_UNSENT = true,
    RECHECK_AFTER_OPEN = true, CHECK_RESUMES = true,
    RESET_ON_EVICTION = true, RESET_BELOW_START = false,
    STARTS = Set(-1, 2, 10), SKIPPABLE = Set(),
    HAS_TIMEOUT = true, MAX_UPDATES = 2, MAX_EVICTIONS = 1
  ).*
}

module egress_send_task_tests {
  import egress_send_task(
    FIX_PAST_END = false, PAUSE_ENDS_OPEN = true, FIX_HEADER_PAUSE = false,
    FIX_LAST_DEADLINE = false, MARK_EVERY_UPDATE = true,
    WAIT_WHILE_APPLYING = true, RESCHEDULE_CARRIES_UNSENT = true,
    RECHECK_AFTER_OPEN = true, CHECK_RESUMES = true, RESET_ON_EVICTION = true,
    RESET_BELOW_START = true, STARTS = Set(-1, 2, 10), SKIPPABLE = Set(1),
    HAS_TIMEOUT = true, MAX_UPDATES = 2, MAX_EVICTIONS = 1
  ).*

  action startingAt(start: int): bool = all {
    s' = {
      nextId: 0, evicted: Set(), upstream: UpOpen, later: false,
      control: { forward: true, resuming: false, start: start, pastEnd: false,
        lar: BEFORE, restarts: 0, resumes: 0 },
      pending: NO_UPDATE, updates: 0, schedStart: start,
      task: Reading, unsent: larger(start, 0), resumes: 0, restarts: 0,
      deadline: -1, wire: [], bad: Set()
    }
  }
  action start = startingAt(BEFORE)

  run sendTest = start
    .then(arrive).then(read).then(openDone).then(headerDone).then(read)
    .then(writeDone).then(finishUpstream).then(read).then(acknowledged)
    .then(all { s' = s, assert(safety and s.task == Ended(Finished)
      and s.wire == [{ objs: [0], end: Fin, paused: false }]) })

  // The End Group narrows past the group and widens again.
  run narrowedThenWidenedTest = start
    .then(arrive).then(read).then(openDone).then(headerDone).then(read)
    .then(writeDone)
    .then(take(true, BEFORE, true, true)).then(applyUpdate).then(read)
    .then(take(true, BEFORE, false, true)).then(applyUpdate)
    .then(arrive).then(arrive)
    .then(all { s' = s, assert(s.task == Ended(LeftRange) and not(noLoss)) })

  run openWhilePausedTest = start
    .then(arrive).then(read)
    .then(take(false, BEFORE, false, true)).then(applyUpdate).then(openCancel)
    .then(all { s' = s, assert(s.task == Reading and safety) })

  run headerWhilePausedTest = start
    .then(arrive).then(read).then(openDone)
    .then(take(false, BEFORE, false, true)).then(applyUpdate).then(headerDone)
    .then(all { s' = s, assert(s.bad == Set("headerOutlivedItsPause")) })

  // The new stream after a pause gets only a skipped object, so it closes
  // with the deadline of the stream before it.
  run earlierDeadlineTest = start
    .then(arrive).then(read).then(openDone).then(headerDone).then(read)
    .then(writeDone)
    .then(take(false, BEFORE, false, true)).then(applyUpdate).then(read)
    .then(take(true, BEFORE, false, true)).then(applyUpdate).then(release)
    // Restarted is not set by Forward alone.
    .then(arrive).then(read).then(openDone).then(headerDone).then(read)
    .then(writeDone).then(finishUpstream).then(read).then(drainTimeout)
    .then(all { s' = s, assert(s.bad == Set("resetByAnEarlierStreamsDeadline")) })

  // A resume after a later group began ends the task.
  run resumeAfterALaterGroupTest = start
    .then(arrive).then(take(false, BEFORE, false, true)).then(applyUpdate)
    .then(read).then(laterGroup)
    .then(take(true, BEFORE, false, true)).then(applyUpdate).then(release)
    .then(all { s' = s, assert(s.task == Ended(NotResumed) and safety) })

  // Marked: what arrives between the read and the apply keeps the task.
  run arrivalDuringAResumeTest = start
    .then(take(false, BEFORE, false, true)).then(applyUpdate).then(read)
    .then(take(true, BEFORE, false, true))
    .then(arrive).then(finishUpstream)
    .then(all { s' = s, assert(s.task == Held and safety) })
    .then(applyUpdate).then(release)
    .then(read).then(openDone).then(headerDone).then(read).then(writeDone)
    .then(read)
    .then(all { s' = s, assert(
      s.wire == [{ objs: [0], end: Fin, paused: false }] and safety) })

  // What arrives inside an update that moves the start back is not judged by
  // the old start.
  run startMovedBackWhileTheSubgroupEndsTest = startingAt(2)
    .then(take(true, BEFORE, false, true))
    .then(arrive).then(finishUpstream).then(applyUpdate)
    .then(read).then(read).then(openDone).then(headerDone).then(read)
    .then(writeDone).then(read).then(acknowledged)
    .then(all { s' = s, assert(s.task == Ended(Finished) and safety
      and s.wire == [{ objs: [0], end: Fin, paused: false }]) })
}

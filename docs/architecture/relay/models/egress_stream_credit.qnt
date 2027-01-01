// The subgroup streams of one viewer's session competing for its stream credit,
// and which of them an open that lacks credit resets (draft-14 §9.2.1.2 lets a
// stream with a DELIVERY TIMEOUT stop early).
//
// models: services/relay/src/modules/data_plane/egress/preemptible_streams.rs
// models: services/relay/src/modules/data_plane/egress/group_sender.rs
//
// A send task's awaits, and the actions that stand for the stretches between:
// - GroupSender::open_stream up to the first poll of its select (priority,
//   factory.next, ranks_changed(), live_priority()): `start`.
// - StreamOpenQueue::open gets a stream (abstracted: the queued open of the
//   highest rank gets the next credit, equal ranks in either order; see
//   ../../moqt/models/stream_open_queue.qnt): `grant`.
// - `preempting`, which waits for StreamDataSenderFactory::out_of_credit
//   (FIX_SHORTAGE), woken by live.changed(): `openFollow`; reads its own
//   priority: `openRead`; PreemptibleStreams::preempt_below under its lock:
//   `pick`. A read is only polled while the open is pending.
// - within() passes the open's deadline, or the task is aborted: `abandonOpen`.
// - the header write (no deadline) and register(): `headerDone`. The
//   subscriber's flow control may hold the write back: `blockHeader`,
//   `unblockHeader`.
// - preempted() follows live.changed() with set_priority: `streamFollow`.
// - preempted() sees the signal and the task resets the stream: `preemptedReset`.
// - GroupSender::send_stream closes the stream (FIN) and waits in `drained`,
//   still listed: `close`.
// - the task ends by itself (abort, timeout, FIN acknowledged, ...) and drops
//   its PreemptibleStream: `end`.
// - the subscriber returns the credit of an ended stream: `creditReturn`. It
//   may return the credit of a closed one before the task saw the
//   acknowledgement and dropped it: `earlyReturn`.
// - an update of one stream's priority (SUBSCRIBE_UPDATE or group position),
//   seen by its task only when it follows: `update`.
//
// Priorities are transport priorities: a higher number is sent first.
// NEVER_LISTED streams have no DELIVERY TIMEOUT: they never give up a credit.
//
// Left out: several connections of a migrating session; credit a quinn peer
// holds back (docs/todos/medium/relay-preemption-credit-from-quinn-peer.md);
// updates that change several streams at once; updates that land between two
// priority reads inside preempt_below's lock, or between live_priority() and
// register(); a task that follows late because its write keeps being ready;
// stream reopening after a reset (Held, Evicted, ...); a stream the subscriber
// stopped (STOP_SENDING) whose task has not noticed.
//
// The relay cannot see the subscriber's stream credit, so a fix only knows the
// streams it reset or closed and the streams opens got since (`overtaken`).
// The two ghost checks judge with no more than that:
// - `picksOnlyWhenShort`: an open picks while the free credit and the resets
//   still coming do not cover the waiting opens. A reset counts for one
//   waiting open that made it, until an open gets a stream.
// - `oneResetPerCredit`: an open resets one stream, and one more for each
//   stream another open got after that. A closed stream that may have
//   returned its credit does not count.
// So `ok` allows more resets than needed (`_judged_by_every_credit`): one for
// each stream another open got from spare credit, and, as a pick of a closed
// stream that may have returned its credit does not use up the pick, one of
// every lower closed stream that closed before an open last got a stream. A
// reset whose open gave up is not counted either.
//
// Switches: FIX_* true stands for a change to the code; the others turn off a
// guard the code relies on.
//
// Commands: check.sh ../../relay/models/egress_stream_credit.qnt
//   (in ../../moqt/models, Java 21+).
module egress_stream_credit {
  const STREAM_COUNT: int
  const CREDITS: int
  const NEVER_LISTED: Set[int]
  const MAX_UPDATES: int
  // Whether the subscriber ever holds back a header write.
  const HEADER_CAN_BLOCK: bool
  // preempt_below reads the open's own priority under its lock.
  const FIX_ATOMIC_PICK: bool
  // A follow sees an update that was undone (a version, not a value compare).
  const FIX_ROUND_TRIP: bool
  // A queued open takes the place of its current priority.
  const FIX_RERANK: bool
  // A stream is listed before its header is written.
  const FIX_LIST_BEFORE_HEADER: bool
  // An open picks only while the peer grants no credit.
  const FIX_SHORTAGE: bool
  // An open picks again when another open got a stream, which may have taken
  // the credit it counted on.
  const FIX_PICK_AGAIN: bool
  // A pick of a closed stream does not use up the open's pick when an open got
  // a stream since that stream closed: it may have returned its credit. The
  // open goes on to the next lowest stream, closed ones included.
  const FIX_CLOSED_PICK: bool
  // The queue gives a credit to its highest rank.
  const RANK_ORDER: bool
  // preempt_below compares current priorities, not listed ranks.
  const CURRENT_PRIORITY: bool
  // `preempting` stays pending once it picked.
  const ONE_PICK: bool
  // register() sends ranks_changed.
  const REGISTER_WAKES: bool
  // set_priority() sends ranks_changed.
  const FOLLOW_WAKES: bool
  // Drop removes a PreemptibleStream's entry.
  const DROP_UNLISTS: bool
  // A closed stream stays listed until the subscriber acknowledged it.
  const LIST_CLOSED: bool
  // `picksOnlyWhenShort` counts every reset whose credit is still coming, which
  // the relay cannot know.
  const JUDGE_BY_EVERY_CREDIT: bool

  pure val STREAMS = 0.to(STREAM_COUNT - 1)
  pure val PRIORITIES = 0.to(2)
  pure val NONE = -1

  type Waiting = {
    rank: int,       // fixed when the open started
    followed: int,   // live.followed of `preempting`
    woken: bool,     // `preempting` has a check to run
    picked: bool,    // `preempting` picked and stays pending
    read: int,       // own priority read for a pick not yet made, or NONE
    short: bool      // whether the open lacked credit at that read
  }
  type Status =
    | Idle
    | Opening(Waiting)
    | Header       // has a credit, writes the subgroup header
    | BlockedHeader
    | Open
    | Closed       // FIN sent and listed; not acknowledged yet
    | Returned     // closed and listed, but its credit is already back
    | Preempted    // told to stop, not reset yet
    | Ended        // reset or finished, credit not yet returned
    | Done

  var status: int -> Status
  var priority: int -> int
  // PreemptibleStreams.streams: the listed rank, or NONE.
  var listed: int -> int
  // An update the stream's task has not followed; only FIX_ROUND_TRIP reads it.
  var changed: int -> bool
  var credit: int
  var updates: int

  // An open got a stream since this one was closed or reset.
  var overtaken: int -> bool

  // Ghosts; no action lowers a count.
  var resetBy: int -> int     // the open that reset this stream, or NONE
  var resets: int -> int      // streams an open reset whose credit it counts on
  var takenAfter: int -> int  // streams others got while it waited after a reset
  var wrongVictim: bool
  var wrongGrant: bool
  var needlessPick: bool

  // Frame conditions.
  action keepJudged = all {
    wrongVictim' = wrongVictim, wrongGrant' = wrongGrant, needlessPick' = needlessPick,
  }
  action keepResets = all {
    overtaken' = overtaken, resetBy' = resetBy, resets' = resets, takenAfter' = takenAfter,
  }

  action init = all {
    status' = STREAMS.mapBy(_ => Idle),
    priority' = STREAMS.mapBy(_ => 0),
    listed' = STREAMS.mapBy(_ => NONE),
    changed' = STREAMS.mapBy(_ => false),
    credit' = CREDITS,
    updates' = 0,
    overtaken' = STREAMS.mapBy(_ => false),
    resetBy' = STREAMS.mapBy(_ => NONE),
    resets' = STREAMS.mapBy(_ => 0),
    takenAfter' = STREAMS.mapBy(_ => 0),
    wrongVictim' = false,
    wrongGrant' = false,
    needlessPick' = false,
  }

  pure val NOT_WAITING = { rank: 0, followed: 0, woken: false, picked: false, read: NONE, short: false }

  def waiting(s: int): bool = match status.get(s) {
    | Opening(_) => true
    | _ => false
  }
  def open(s: int): Waiting = match status.get(s) {
    | Opening(w) => w
    | _ => NOT_WAITING
  }
  val openers: Set[int] = STREAMS.filter(s => waiting(s))
  val listedStreams: Set[int] = STREAMS.filter(s => listed.get(s) != NONE)
  def creditComing(s: int): bool = status.get(s) == Preempted or status.get(s) == Ended
  val coming: int = STREAMS.filter(s => creditComing(s)).size()
  def isClosed(s: int): bool = status.get(s) == Closed or status.get(s) == Returned

  // What the free credit is added to when a pick is judged.
  val covered: int = {
    val reset = STREAMS.filter(t => resetBy.get(t) != NONE and creditComing(t))
    if (JUDGE_BY_EVERY_CREDIT) reset.size()
    else openers.filter(w => reset.exists(t => resetBy.get(t) == w and not(overtaken.get(t)))).size()
  }

  def queueRank(s: int): int = if (FIX_RERANK) priority.get(s) else open(s).rank
  def isHead(s: int): bool = openers.forall(t => queueRank(t) <= queueRank(s))
  // The open's future is pending, so `preempting` is polled after it.
  def pending(s: int): bool =
    waiting(s) and (if (FIX_SHORTAGE) credit == 0 else not(credit > 0 and isHead(s)))

  // ranks_changed wakes every waiting open.
  pure def wakeAll(statuses: int -> Status): int -> Status =
    STREAMS.mapBy(s => match statuses.get(s) {
      | Opening(w) => Opening({ ...w, woken: true })
      | _ => statuses.get(s)
    })

  def changedSince(s: int, value: int): bool =
    priority.get(s) != value or (FIX_ROUND_TRIP and changed.get(s))

  action start(s: int, p: int): bool = all {
    status.get(s) == Idle,
    status' = status.set(s, Opening({ rank: p, followed: p, woken: true, picked: false, read: NONE, short: false })),
    priority' = priority.set(s, p),
    changed' = changed.set(s, false),
    listed' = listed, credit' = credit, updates' = updates,
    keepResets, keepJudged,
  }

  val canGrant: bool = credit > 0 and openers != Set()

  action grant(s: int): bool = {
    val listsNow = FIX_LIST_BEFORE_HEADER and not(NEVER_LISTED.contains(s))
    val claimants = openers.filter(t => t != s and open(t).picked)
    // This open reset nothing, so it may have taken a credit others counted on.
    val uncovered = FIX_PICK_AGAIN and not(open(s).picked)
    val lowest = claimants.filter(t => claimants.forall(u => queueRank(t) <= queueRank(u)))
    val rearmed = if (uncovered) lowest.fold(NONE, (a, t) => if (a == NONE) t else a) else NONE
    val granted = status.set(s, Header)
    val woken = if (listsNow and REGISTER_WAKES) wakeAll(granted) else granted
    all {
      waiting(s),
      credit > 0,
      RANK_ORDER implies isHead(s),
      status' = STREAMS.mapBy(t =>
        if (t != rearmed) woken.get(t)
        else match woken.get(t) {
          | Opening(w) => Opening({ ...w, picked: false, woken: true })
          | _ => woken.get(t)
        }),
      listed' = if (listsNow) listed.set(s, priority.get(s)) else listed,
      changed' = if (listsNow) changed.set(s, false) else changed,
      credit' = credit - 1,
      overtaken' = STREAMS.mapBy(t => overtaken.get(t) or isClosed(t) or creditComing(t)),
      takenAfter' = STREAMS.mapBy(t =>
        if (t != s and waiting(t) and resets.get(t) > 0) takenAfter.get(t) + 1 else takenAfter.get(t)),
      resetBy' = resetBy, resets' = resets,
      wrongGrant' = (wrongGrant or openers.exists(t => priority.get(t) > priority.get(s))),
      priority' = priority, updates' = updates,
      wrongVictim' = wrongVictim, needlessPick' = needlessPick,
    }
  }

  def canFollowOpen(s: int): bool =
    waiting(s) and not(open(s).picked) and changedSince(s, open(s).followed)

  action openFollow(s: int): bool = all {
    canFollowOpen(s),
    status' = status.set(s, Opening({ ...open(s), followed: priority.get(s), woken: true })),
    changed' = changed.set(s, false),
    priority' = priority, listed' = listed, credit' = credit, updates' = updates,
    keepResets, keepJudged,
  }

  def canRead(s: int): bool =
    pending(s) and open(s).woken and not(open(s).picked) and open(s).read == NONE

  action openRead(s: int): bool = all {
    canRead(s),
    status' = status.set(s, Opening({ ...open(s),
      woken: false,
      read: priority.get(s),
      short: credit + covered < openers.size(),
    })),
    priority' = priority, listed' = listed, changed' = changed, credit' = credit, updates' = updates,
    keepResets, keepJudged,
  }

  def canPick(s: int): bool = waiting(s) and open(s).read != NONE

  // PreemptibleStreams::preempt_below. The choice among equal (priority, rank)
  // pairs stands for the registration order.
  action pick(s: int): bool = {
    val below = if (FIX_ATOMIC_PICK) priority.get(s) else open(s).read
    def seen(t: int): int = if (CURRENT_PRIORITY) priority.get(t) else listed.get(t)
    val anyBelow = listedStreams.exists(t => listed.get(t) < below and seen(t) < below)
    val lowest = listedStreams.filter(t => seen(t) < below and listedStreams.forall(u =>
      seen(t) < seen(u) or (seen(t) == seen(u) and listed.get(t) <= listed.get(u))))
    nondet victim = (if (anyBelow) lowest else Set(NONE)).oneOf()
    val found = victim != NONE
    val closed = if (found) isClosed(victim) else false
    // Its credit may be what another open took.
    val maybeReturned = if (closed) overtaken.get(victim) else false
    val picked = found and ONE_PICK and not(FIX_CLOSED_PICK and maybeReturned)
    val after = { ...open(s),
      read: NONE,
      picked: picked,
      woken: open(s).woken or (found and not(picked)),
    }
    // A stream whose credit is already back returns none when it is reset.
    val victimStatus = if (not(found)) Done
      else if (status.get(victim) == Returned) Done
      else Preempted
    all {
      canPick(s),
      status' =
        if (found) status.set(s, Opening(after)).set(victim, victimStatus)
        else status.set(s, Opening(after)),
      listed' = if (found) listed.set(victim, NONE) else listed,
      overtaken' = if (found and not(closed)) overtaken.set(victim, false) else overtaken,
      resetBy' = if (found) resetBy.set(victim, s) else resetBy,
      resets' = if (found and not(maybeReturned)) resets.set(s, resets.get(s) + 1) else resets,
      takenAfter' = takenAfter,
      wrongVictim' = (wrongVictim or (found and (
        priority.get(victim) >= priority.get(s)
          or listedStreams.exists(t => priority.get(t) < priority.get(victim))))),
      needlessPick' = (needlessPick or (found and not(open(s).short))),
      priority' = priority, changed' = changed, credit' = credit, updates' = updates,
      wrongGrant' = wrongGrant,
    }
  }

  action abandonOpen(s: int): bool = all {
    waiting(s),
    status' = status.set(s, Done),
    priority' = priority, listed' = listed, changed' = changed, credit' = credit, updates' = updates,
    keepResets, keepJudged,
  }

  action headerDone(s: int): bool = {
    val registers = not(FIX_LIST_BEFORE_HEADER) and not(NEVER_LISTED.contains(s))
    val opened = status.set(s, Open)
    all {
      status.get(s) == Header,
      status' = if (registers and REGISTER_WAKES) wakeAll(opened) else opened,
      listed' = if (registers) listed.set(s, priority.get(s)) else listed,
      changed' = if (registers) changed.set(s, false) else changed,
      priority' = priority, credit' = credit, updates' = updates,
      keepResets, keepJudged,
    }
  }

  action blockHeader(s: int): bool = all {
    HEADER_CAN_BLOCK,
    status.get(s) == Header,
    status' = status.set(s, BlockedHeader),
    priority' = priority, listed' = listed, changed' = changed, credit' = credit, updates' = updates,
    keepResets, keepJudged,
  }

  action unblockHeader(s: int): bool = all {
    status.get(s) == BlockedHeader,
    status' = status.set(s, Header),
    priority' = priority, listed' = listed, changed' = changed, credit' = credit, updates' = updates,
    keepResets, keepJudged,
  }

  action close(s: int): bool = all {
    status.get(s) == Open,
    status' = status.set(s, Closed),
    listed' = if (LIST_CLOSED) listed else listed.set(s, NONE),
    overtaken' = overtaken.set(s, false),
    priority' = priority, changed' = changed, credit' = credit, updates' = updates,
    resetBy' = resetBy, resets' = resets, takenAfter' = takenAfter,
    keepJudged,
  }

  action earlyReturn(s: int): bool = all {
    status.get(s) == Closed,
    status' = status.set(s, Returned),
    credit' = credit + 1,
    priority' = priority, listed' = listed, changed' = changed, updates' = updates,
    keepResets, keepJudged,
  }

  // Has a credit and a task that writes it or waits for its acknowledgement.
  def holds(s: int): bool =
    status.get(s) == Header or status.get(s) == BlockedHeader or status.get(s) == Open
      or status.get(s) == Closed

  // Has a task, which follows the stream's priority.
  def hasTask(s: int): bool = holds(s) or status.get(s) == Returned

  def canFollowStream(s: int): bool =
    listed.get(s) != NONE and changedSince(s, listed.get(s))

  action streamFollow(s: int): bool = all {
    canFollowStream(s),
    status' = if (FOLLOW_WAKES) wakeAll(status) else status,
    listed' = listed.set(s, priority.get(s)),
    changed' = changed.set(s, false),
    priority' = priority, credit' = credit, updates' = updates,
    keepResets, keepJudged,
  }

  action preemptedReset(s: int): bool = all {
    status.get(s) == Preempted,
    status' = status.set(s, Ended),
    priority' = priority, listed' = listed, changed' = changed, credit' = credit, updates' = updates,
    keepResets, keepJudged,
  }

  action end(s: int): bool = all {
    hasTask(s),
    status' = status.set(s, if (status.get(s) == Returned) Done else Ended),
    listed' = if (DROP_UNLISTS) listed.set(s, NONE) else listed,
    priority' = priority, changed' = changed, credit' = credit, updates' = updates,
    keepResets, keepJudged,
  }

  action creditReturn(s: int): bool = all {
    status.get(s) == Ended,
    status' = status.set(s, Done),
    credit' = credit + 1,
    priority' = priority, listed' = listed, changed' = changed, updates' = updates,
    keepResets, keepJudged,
  }

  action update(s: int, p: int): bool = all {
    updates < MAX_UPDATES,
    or { waiting(s), hasTask(s) },
    p != priority.get(s),
    priority' = priority.set(s, p),
    changed' = changed.set(s, true),
    updates' = updates + 1,
    status' = status, listed' = listed, credit' = credit,
    keepResets, keepJudged,
  }

  action step = {
    nondet s = STREAMS.oneOf()
    nondet p = PRIORITIES.oneOf()
    any {
      start(s, p),
      grant(s),
      openFollow(s),
      openRead(s),
      pick(s),
      abandonOpen(s),
      headerDone(s),
      blockHeader(s),
      unblockHeader(s),
      close(s),
      earlyReturn(s),
      streamFollow(s),
      preemptedReset(s),
      end(s),
      creditReturn(s),
      update(s, p),
    }
  }

  // Nothing inside the relay is left to happen: only the subscriber, an update
  // or a stream's own end can move the state on.
  val quiescent: bool = not(canGrant) and STREAMS.forall(s => and {
    not(canFollowOpen(s)),
    not(canRead(s)),
    not(canPick(s)),
    not(canFollowStream(s)),
    status.get(s) != Preempted,
    status.get(s) != Header,
  })

  // An open waits, no credit is on its way, and a less important stream keeps
  // one without having been told to stop.
  val stuck: bool = quiescent and credit == 0 and coming == 0 and openers.exists(s =>
    STREAMS.exclude(NEVER_LISTED).exists(t => holds(t) and priority.get(t) < priority.get(s)))

  val noWrongVictim = not(wrongVictim)
  val noStuckOpen = not(stuck)
  val oneResetPerCredit = STREAMS.forall(s => resets.get(s) <= 1 + takenAfter.get(s))
  val onlyLiveTasksListed = listedStreams.forall(s => hasTask(s))
  val creditGoesToHighest = not(wrongGrant)
  val picksOnlyWhenShort = not(needlessPick)

  val safety = and {
    noWrongVictim,
    noStuckOpen,
    oneResetPerCredit,
    onlyLiveTasksListed,
    creditGoesToHighest,
    picksOnlyWhenShort,
  }
}

// expect: violation
module egress_stream_credit_current {
  import egress_stream_credit(
    STREAM_COUNT = 3, CREDITS = 2, NEVER_LISTED = Set(), MAX_UPDATES = 2, HEADER_CAN_BLOCK = true,
    FIX_ATOMIC_PICK = false, FIX_ROUND_TRIP = false, FIX_RERANK = false, FIX_LIST_BEFORE_HEADER = false,
    FIX_SHORTAGE = true, FIX_PICK_AGAIN = false, FIX_CLOSED_PICK = false, RANK_ORDER = true, CURRENT_PRIORITY = true,
    ONE_PICK = true, REGISTER_WAKES = true, FOLLOW_WAKES = true, DROP_UNLISTS = true,
    LIST_CLOSED = true, JUDGE_BY_EVERY_CREDIT = false
  ).*
}

// expect: ok
module egress_stream_credit_fixed {
  import egress_stream_credit(
    STREAM_COUNT = 3, CREDITS = 2, NEVER_LISTED = Set(), MAX_UPDATES = 2, HEADER_CAN_BLOCK = true,
    FIX_ATOMIC_PICK = true, FIX_ROUND_TRIP = true, FIX_RERANK = true, FIX_LIST_BEFORE_HEADER = true,
    FIX_SHORTAGE = true, FIX_PICK_AGAIN = true, FIX_CLOSED_PICK = true, RANK_ORDER = true, CURRENT_PRIORITY = true,
    ONE_PICK = true, REGISTER_WAKES = true, FOLLOW_WAKES = true, DROP_UNLISTS = true,
    LIST_CLOSED = true, JUDGE_BY_EVERY_CREDIT = false
  ).*
}

// expect: ok
module egress_stream_credit_fixed_one_credit {
  import egress_stream_credit(
    STREAM_COUNT = 3, CREDITS = 1, NEVER_LISTED = Set(), MAX_UPDATES = 2, HEADER_CAN_BLOCK = true,
    FIX_ATOMIC_PICK = true, FIX_ROUND_TRIP = true, FIX_RERANK = true, FIX_LIST_BEFORE_HEADER = true,
    FIX_SHORTAGE = true, FIX_PICK_AGAIN = true, FIX_CLOSED_PICK = true, RANK_ORDER = true, CURRENT_PRIORITY = true,
    ONE_PICK = true, REGISTER_WAKES = true, FOLLOW_WAKES = true, DROP_UNLISTS = true,
    LIST_CLOSED = true, JUDGE_BY_EVERY_CREDIT = false
  ).*
}

// One stream has no DELIVERY TIMEOUT and never gives up its credit.
// expect: ok
module egress_stream_credit_fixed_with_an_unlisted_stream {
  import egress_stream_credit(
    STREAM_COUNT = 3, CREDITS = 2, NEVER_LISTED = Set(0), MAX_UPDATES = 2, HEADER_CAN_BLOCK = true,
    FIX_ATOMIC_PICK = true, FIX_ROUND_TRIP = true, FIX_RERANK = true, FIX_LIST_BEFORE_HEADER = true,
    FIX_SHORTAGE = true, FIX_PICK_AGAIN = true, FIX_CLOSED_PICK = true, RANK_ORDER = true, CURRENT_PRIORITY = true,
    ONE_PICK = true, REGISTER_WAKES = true, FOLLOW_WAKES = true, DROP_UNLISTS = true,
    LIST_CLOSED = true, JUDGE_BY_EVERY_CREDIT = false
  ).*
}

// expect: ok
module egress_stream_credit_fixed_four_streams {
  import egress_stream_credit(
    STREAM_COUNT = 4, CREDITS = 2, NEVER_LISTED = Set(), MAX_UPDATES = 0, HEADER_CAN_BLOCK = true,
    FIX_ATOMIC_PICK = true, FIX_ROUND_TRIP = true, FIX_RERANK = true, FIX_LIST_BEFORE_HEADER = true,
    FIX_SHORTAGE = true, FIX_PICK_AGAIN = true, FIX_CLOSED_PICK = true, RANK_ORDER = true, CURRENT_PRIORITY = true,
    ONE_PICK = true, REGISTER_WAKES = true, FOLLOW_WAKES = true, DROP_UNLISTS = true,
    LIST_CLOSED = true, JUDGE_BY_EVERY_CREDIT = false
  ).*
}

// Listing after the header write is enough while no write is held back.
// expect: ok
module egress_stream_credit_headers_never_block {
  import egress_stream_credit(
    STREAM_COUNT = 3, CREDITS = 2, NEVER_LISTED = Set(), MAX_UPDATES = 2, HEADER_CAN_BLOCK = false,
    FIX_ATOMIC_PICK = true, FIX_ROUND_TRIP = true, FIX_RERANK = true, FIX_LIST_BEFORE_HEADER = false,
    FIX_SHORTAGE = true, FIX_PICK_AGAIN = true, FIX_CLOSED_PICK = true, RANK_ORDER = true, CURRENT_PRIORITY = true,
    ONE_PICK = true, REGISTER_WAKES = true, FOLLOW_WAKES = true, DROP_UNLISTS = true,
    LIST_CLOSED = true, JUDGE_BY_EVERY_CREDIT = false
  ).*
}

// expect: violation
module egress_stream_credit_without_atomic_pick {
  import egress_stream_credit(
    STREAM_COUNT = 3, CREDITS = 2, NEVER_LISTED = Set(), MAX_UPDATES = 2, HEADER_CAN_BLOCK = true,
    FIX_ATOMIC_PICK = false, FIX_ROUND_TRIP = true, FIX_RERANK = true, FIX_LIST_BEFORE_HEADER = true,
    FIX_SHORTAGE = true, FIX_PICK_AGAIN = true, FIX_CLOSED_PICK = true, RANK_ORDER = true, CURRENT_PRIORITY = true,
    ONE_PICK = true, REGISTER_WAKES = true, FOLLOW_WAKES = true, DROP_UNLISTS = true,
    LIST_CLOSED = true, JUDGE_BY_EVERY_CREDIT = false
  ).*
}

// expect: violation
module egress_stream_credit_without_round_trip {
  import egress_stream_credit(
    STREAM_COUNT = 3, CREDITS = 2, NEVER_LISTED = Set(), MAX_UPDATES = 2, HEADER_CAN_BLOCK = true,
    FIX_ATOMIC_PICK = true, FIX_ROUND_TRIP = false, FIX_RERANK = true, FIX_LIST_BEFORE_HEADER = true,
    FIX_SHORTAGE = true, FIX_PICK_AGAIN = true, FIX_CLOSED_PICK = true, RANK_ORDER = true, CURRENT_PRIORITY = true,
    ONE_PICK = true, REGISTER_WAKES = true, FOLLOW_WAKES = true, DROP_UNLISTS = true,
    LIST_CLOSED = true, JUDGE_BY_EVERY_CREDIT = false
  ).*
}

// expect: violation
module egress_stream_credit_without_rerank {
  import egress_stream_credit(
    STREAM_COUNT = 3, CREDITS = 2, NEVER_LISTED = Set(), MAX_UPDATES = 2, HEADER_CAN_BLOCK = true,
    FIX_ATOMIC_PICK = true, FIX_ROUND_TRIP = true, FIX_RERANK = false, FIX_LIST_BEFORE_HEADER = true,
    FIX_SHORTAGE = true, FIX_PICK_AGAIN = true, FIX_CLOSED_PICK = true, RANK_ORDER = true, CURRENT_PRIORITY = true,
    ONE_PICK = true, REGISTER_WAKES = true, FOLLOW_WAKES = true, DROP_UNLISTS = true,
    LIST_CLOSED = true, JUDGE_BY_EVERY_CREDIT = false
  ).*
}

// expect: violation
module egress_stream_credit_without_list_before_header {
  import egress_stream_credit(
    STREAM_COUNT = 3, CREDITS = 2, NEVER_LISTED = Set(), MAX_UPDATES = 2, HEADER_CAN_BLOCK = true,
    FIX_ATOMIC_PICK = true, FIX_ROUND_TRIP = true, FIX_RERANK = true, FIX_LIST_BEFORE_HEADER = false,
    FIX_SHORTAGE = true, FIX_PICK_AGAIN = true, FIX_CLOSED_PICK = true, RANK_ORDER = true, CURRENT_PRIORITY = true,
    ONE_PICK = true, REGISTER_WAKES = true, FOLLOW_WAKES = true, DROP_UNLISTS = true,
    LIST_CLOSED = true, JUDGE_BY_EVERY_CREDIT = false
  ).*
}

// An open behind a higher one resets a stream although there is credit for both.
// expect: violation
module egress_stream_credit_without_shortage {
  import egress_stream_credit(
    STREAM_COUNT = 4, CREDITS = 3, NEVER_LISTED = Set(), MAX_UPDATES = 0, HEADER_CAN_BLOCK = true,
    FIX_ATOMIC_PICK = true, FIX_ROUND_TRIP = true, FIX_RERANK = true, FIX_LIST_BEFORE_HEADER = true,
    FIX_SHORTAGE = false, FIX_PICK_AGAIN = true, FIX_CLOSED_PICK = true, RANK_ORDER = true, CURRENT_PRIORITY = true,
    ONE_PICK = true, REGISTER_WAKES = true, FOLLOW_WAKES = true, DROP_UNLISTS = true,
    LIST_CLOSED = true, JUDGE_BY_EVERY_CREDIT = false
  ).*
}

// A stream that took the only credit an open had picked a victim for is
// lowered below that open.
// expect: violation
module egress_stream_credit_without_pick_again {
  import egress_stream_credit(
    STREAM_COUNT = 3, CREDITS = 1, NEVER_LISTED = Set(), MAX_UPDATES = 2, HEADER_CAN_BLOCK = true,
    FIX_ATOMIC_PICK = true, FIX_ROUND_TRIP = true, FIX_RERANK = true, FIX_LIST_BEFORE_HEADER = true,
    FIX_SHORTAGE = true, FIX_PICK_AGAIN = false, FIX_CLOSED_PICK = true, RANK_ORDER = true, CURRENT_PRIORITY = true,
    ONE_PICK = true, REGISTER_WAKES = true, FOLLOW_WAKES = true, DROP_UNLISTS = true,
    LIST_CLOSED = true, JUDGE_BY_EVERY_CREDIT = false
  ).*
}

// The same with no update: a second lower stream keeps its credit.
// expect: violation
module egress_stream_credit_without_pick_again_four_streams {
  import egress_stream_credit(
    STREAM_COUNT = 4, CREDITS = 2, NEVER_LISTED = Set(), MAX_UPDATES = 0, HEADER_CAN_BLOCK = true,
    FIX_ATOMIC_PICK = true, FIX_ROUND_TRIP = true, FIX_RERANK = true, FIX_LIST_BEFORE_HEADER = true,
    FIX_SHORTAGE = true, FIX_PICK_AGAIN = false, FIX_CLOSED_PICK = true, RANK_ORDER = true, CURRENT_PRIORITY = true,
    ONE_PICK = true, REGISTER_WAKES = true, FOLLOW_WAKES = true, DROP_UNLISTS = true,
    LIST_CLOSED = true, JUDGE_BY_EVERY_CREDIT = false
  ).*
}

// expect: violation
module egress_stream_credit_without_rank_order {
  import egress_stream_credit(
    STREAM_COUNT = 3, CREDITS = 2, NEVER_LISTED = Set(), MAX_UPDATES = 2, HEADER_CAN_BLOCK = true,
    FIX_ATOMIC_PICK = true, FIX_ROUND_TRIP = true, FIX_RERANK = true, FIX_LIST_BEFORE_HEADER = true,
    FIX_SHORTAGE = true, FIX_PICK_AGAIN = true, FIX_CLOSED_PICK = true, RANK_ORDER = false, CURRENT_PRIORITY = true,
    ONE_PICK = true, REGISTER_WAKES = true, FOLLOW_WAKES = true, DROP_UNLISTS = true,
    LIST_CLOSED = true, JUDGE_BY_EVERY_CREDIT = false
  ).*
}

// expect: violation
module egress_stream_credit_without_current_priority {
  import egress_stream_credit(
    STREAM_COUNT = 3, CREDITS = 2, NEVER_LISTED = Set(), MAX_UPDATES = 2, HEADER_CAN_BLOCK = true,
    FIX_ATOMIC_PICK = true, FIX_ROUND_TRIP = true, FIX_RERANK = true, FIX_LIST_BEFORE_HEADER = true,
    FIX_SHORTAGE = true, FIX_PICK_AGAIN = true, FIX_CLOSED_PICK = true, RANK_ORDER = true, CURRENT_PRIORITY = false,
    ONE_PICK = true, REGISTER_WAKES = true, FOLLOW_WAKES = true, DROP_UNLISTS = true,
    LIST_CLOSED = true, JUDGE_BY_EVERY_CREDIT = false
  ).*
}

// expect: violation
module egress_stream_credit_without_one_pick {
  import egress_stream_credit(
    STREAM_COUNT = 3, CREDITS = 2, NEVER_LISTED = Set(), MAX_UPDATES = 2, HEADER_CAN_BLOCK = true,
    FIX_ATOMIC_PICK = true, FIX_ROUND_TRIP = true, FIX_RERANK = true, FIX_LIST_BEFORE_HEADER = true,
    FIX_SHORTAGE = true, FIX_PICK_AGAIN = true, FIX_CLOSED_PICK = true, RANK_ORDER = true, CURRENT_PRIORITY = true,
    ONE_PICK = false, REGISTER_WAKES = true, FOLLOW_WAKES = true, DROP_UNLISTS = true,
    LIST_CLOSED = true, JUDGE_BY_EVERY_CREDIT = false
  ).*
}

// expect: violation
module egress_stream_credit_without_register_wakes {
  import egress_stream_credit(
    STREAM_COUNT = 3, CREDITS = 2, NEVER_LISTED = Set(), MAX_UPDATES = 2, HEADER_CAN_BLOCK = false,
    FIX_ATOMIC_PICK = true, FIX_ROUND_TRIP = true, FIX_RERANK = true, FIX_LIST_BEFORE_HEADER = false,
    FIX_SHORTAGE = true, FIX_PICK_AGAIN = true, FIX_CLOSED_PICK = true, RANK_ORDER = true, CURRENT_PRIORITY = true,
    ONE_PICK = true, REGISTER_WAKES = false, FOLLOW_WAKES = true, DROP_UNLISTS = true,
    LIST_CLOSED = true, JUDGE_BY_EVERY_CREDIT = false
  ).*
}

// expect: violation
module egress_stream_credit_without_follow_wakes {
  import egress_stream_credit(
    STREAM_COUNT = 3, CREDITS = 2, NEVER_LISTED = Set(), MAX_UPDATES = 2, HEADER_CAN_BLOCK = true,
    FIX_ATOMIC_PICK = true, FIX_ROUND_TRIP = true, FIX_RERANK = true, FIX_LIST_BEFORE_HEADER = true,
    FIX_SHORTAGE = true, FIX_PICK_AGAIN = true, FIX_CLOSED_PICK = true, RANK_ORDER = true, CURRENT_PRIORITY = true,
    ONE_PICK = true, REGISTER_WAKES = true, FOLLOW_WAKES = false, DROP_UNLISTS = true,
    LIST_CLOSED = true, JUDGE_BY_EVERY_CREDIT = false
  ).*
}

// expect: violation
module egress_stream_credit_without_drop_unlists {
  import egress_stream_credit(
    STREAM_COUNT = 3, CREDITS = 2, NEVER_LISTED = Set(), MAX_UPDATES = 2, HEADER_CAN_BLOCK = true,
    FIX_ATOMIC_PICK = true, FIX_ROUND_TRIP = true, FIX_RERANK = true, FIX_LIST_BEFORE_HEADER = true,
    FIX_SHORTAGE = true, FIX_PICK_AGAIN = true, FIX_CLOSED_PICK = true, RANK_ORDER = true, CURRENT_PRIORITY = true,
    ONE_PICK = true, REGISTER_WAKES = true, FOLLOW_WAKES = true, DROP_UNLISTS = false,
    LIST_CLOSED = true, JUDGE_BY_EVERY_CREDIT = false
  ).*
}

// The subscriber returned the credit of a closed stream that is still listed,
// another open took it, and an open then resets that stream.
// expect: violation
module egress_stream_credit_without_closed_pick {
  import egress_stream_credit(
    STREAM_COUNT = 3, CREDITS = 1, NEVER_LISTED = Set(), MAX_UPDATES = 0, HEADER_CAN_BLOCK = true,
    FIX_ATOMIC_PICK = true, FIX_ROUND_TRIP = true, FIX_RERANK = true, FIX_LIST_BEFORE_HEADER = true,
    FIX_SHORTAGE = true, FIX_PICK_AGAIN = true, FIX_CLOSED_PICK = false, RANK_ORDER = true, CURRENT_PRIORITY = true,
    ONE_PICK = true, REGISTER_WAKES = true, FOLLOW_WAKES = true, DROP_UNLISTS = true,
    LIST_CLOSED = true, JUDGE_BY_EVERY_CREDIT = false
  ).*
}

// A closed stream the subscriber does not acknowledge keeps its credit.
// expect: violation
module egress_stream_credit_without_list_closed {
  import egress_stream_credit(
    STREAM_COUNT = 3, CREDITS = 2, NEVER_LISTED = Set(), MAX_UPDATES = 2, HEADER_CAN_BLOCK = true,
    FIX_ATOMIC_PICK = true, FIX_ROUND_TRIP = true, FIX_RERANK = true, FIX_LIST_BEFORE_HEADER = true,
    FIX_SHORTAGE = true, FIX_PICK_AGAIN = true, FIX_CLOSED_PICK = true, RANK_ORDER = true, CURRENT_PRIORITY = true,
    ONE_PICK = true, REGISTER_WAKES = true, FOLLOW_WAKES = true, DROP_UNLISTS = true,
    LIST_CLOSED = false, JUDGE_BY_EVERY_CREDIT = false
  ).*
}

// What `ok` allows: the fixes reset one stream more than needed when the relay
// cannot tell whose credit another open took.
// expect: violation
module egress_stream_credit_judged_by_every_credit {
  import egress_stream_credit(
    STREAM_COUNT = 3, CREDITS = 2, NEVER_LISTED = Set(), MAX_UPDATES = 2, HEADER_CAN_BLOCK = true,
    FIX_ATOMIC_PICK = true, FIX_ROUND_TRIP = true, FIX_RERANK = true, FIX_LIST_BEFORE_HEADER = true,
    FIX_SHORTAGE = true, FIX_PICK_AGAIN = true, FIX_CLOSED_PICK = true, RANK_ORDER = true, CURRENT_PRIORITY = true,
    ONE_PICK = true, REGISTER_WAKES = true, FOLLOW_WAKES = true, DROP_UNLISTS = true,
    LIST_CLOSED = true, JUDGE_BY_EVERY_CREDIT = true
  ).*
}

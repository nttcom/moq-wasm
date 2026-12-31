// A model of `TrackReader::awaiting_new_group` (domains/track_reader.rs), the
// reader `Subscriber::subscribe_group_start` (domains/subscriber/subscribe.rs)
// returns after its NEW_GROUP_REQUEST:
// - `phase`: the task's `select!` with `waiting` set ("wait") or cleared
//   ("live"); its `wait` arm fetching the current group
//   (`Subscriber::fetch_relative_joining`, `send_fetched_group`; "fetch") and
//   then forwarding the events it held ("drain"); the task returned ("done").
//   The end of the inner reader while waiting drains without a FETCH.
// - `held`: the task's `held`; while draining, the ones not forwarded yet.
// - `output`: what `TrackReader::next_event` returns.
// - `live(e)` / `finish(e)`: the `select!` takes `e`, or the end or
//   `MalformedTrackError`, from the inner `TrackReader::of` reader.
//   `timeout`: the `wait` arm (`NEW_GROUP_WAIT`) up to sending the joining
//   FETCH. `fetch(e)`: `send_fetched_group` forwards one fetched event, or
//   returns. `replay`: forwarding one held event, or with none left, going
//   back to the `select!`.
//
// subscribe_group_start uses Largest Object and Forward. Start after SUBSCRIBE_OK
// for dynamic groups with content and largest.object_id >= new_group_after.
// Even a failed NEW_GROUP_REQUEST enters awaiting_new_group. Other subscriptions
// bypass this race (fetch first if content exists). Relative Joining FETCH(0)
// starts at object zero of the snapshot group, not the group live has reached.
//
// One live step consumes next_event, not a network arrival. The one-second
// deadline can win any select, including a tie. While fetching and replaying,
// live arrivals queue upstream. Assume a connected consumer, successful sends,
// no cancellation and no fairness. EOF and malformed-track error are observed
// after upstream draining. Ignore UnknownRange and filtered non-events.
// Bound to three live events and two visible fetch events. Each symbol denotes
// one occurrence, not a unique location. Old means <= snapshot group (normally
// same group, later object). Concurrent subgroups allow late old events and
// EndOfGroup before another subgroup's media. Repeated symbols may overlap
// across inputs. The wrapper neither deduplicates nor globally sorts them.
//
// Model-based test (track_reader/model_based_tests.rs): a draft-18 client
// session against a scripted publisher: a subgroup stream per live event, the
// joining FETCH completed or failed, PUBLISH_DONE for eof, and a datagram with
// malformed Immutable Properties. `TrackReaderSteps` stops the task at each
// replay.
//
// From this directory with Java 27 on PATH:
// npx -y @informalsystems/quint typecheck track_reader.qnt
// npx -y @informalsystems/quint test track_reader.qnt
// npx -y @informalsystems/quint run track_reader.qnt --invariant=safety --max-samples=10000 --max-steps=10
// npx -y @informalsystems/quint verify track_reader.qnt --backend=tlc --invariant=safety
// npx -y @informalsystems/quint verify track_reader.qnt --invariant=safety --max-steps=6 --server-endpoint=localhost:19112

// expect: ok
// mbt: modules::moqt::domains::track_reader::model_based_tests::the_code_follows_every_trace_of_the_model --step traceStep
module track_reader {
  pure val old = 1
  pure val oldEnd = 2
  pure val oldReset = 3
  pure val fresh = 4
  pure val freshEnd = 5
  pure val freshReset = 6
  pure val eof = 7
  pure val malformed = 8

  var phase: str
  var held: List[int]
  var output: List[int]

  // Input monitor partitions the trace by the first fresh object or timeout.
  // The input alphabet places all snapshot-group events below fresh. Record
  // their arrival order independently of the reader's buffering decisions.
  // output.concat(held) checks this order even partway through replay.
  var before: List[int]
  var bypass: List[int]
  var fetched: List[int]
  var direct: List[int]
  var timers: int
  var terminal: int

  action init = all {
    phase' = "wait", held' = [], output' = [],
    before' = [], bypass' = [], fetched' = [], direct' = [],
    timers' = 0, terminal' = 0,
  }

  val undecided = timers == 0 and direct.length() == 0
  val liveCount = before.length() + bypass.length() + direct.length()
  action live(e: int): bool = all {
    phase == "wait" or phase == "live",
    liveCount < 3,
    val buffer = phase == "wait" and (e == old or e == oldEnd or e == oldReset)
    all {
      held' = if (buffer) held.append(e) else held,
      output' = if (buffer) output else output.append(e),
      phase' = if (e == fresh) "live" else phase,
      before' = if (undecided and e < fresh) before.append(e) else before,
      bypass' = if (undecided and e > fresh) bypass.append(e) else bypass,
      direct' = if (undecided and e != fresh) direct else direct.append(e),
      timers' = timers, fetched' = fetched, terminal' = terminal,
    },
  }

  action unchangedLive = all {
    before' = before, bypass' = bypass, direct' = direct,
  }

  action timeout = all {
    phase == "wait", phase' = "fetch", timers' = timers + 1,
    held' = held, output' = output, fetched' = fetched,
    unchangedLive, terminal' = terminal,
  }

  // A missing event represents FETCH completion or failure, even mid-stream.
  action fetch(e: int): bool = all {
    phase == "fetch", e == 0 or fetched.length() < 2,
    phase' = if (e == 0) "drain" else phase,
    output' = if (e == 0) output else output.append(e),
    fetched' = if (e == 0) fetched else fetched.append(e),
    held' = held, timers' = timers, unchangedLive, terminal' = terminal,
  }

  action replay = all {
    phase == "drain",
    phase' = if (held.length() != 0) phase else if (terminal == eof) "done" else "live",
    output' = if (held.length() == 0) output else output.append(held.head()),
    held' = if (held.length() == 0) held else held.tail(),
    fetched' = fetched, timers' = timers, unchangedLive, terminal' = terminal,
  }

  // An end while waiting forwards the held events without a FETCH.
  action finish(e: int): bool = all {
    phase == "wait" or phase == "live",
    phase' = if (e == eof and phase == "wait") "drain" else "done",
    terminal' = e,
    output' = if (e == malformed) output.append(e) else output,
    held' = held, fetched' = fetched, timers' = timers, unchangedLive,
  }

  action ended = all {
    phase == "done", phase' = phase, output' = output, held' = held,
    fetched' = fetched, timers' = timers, unchangedLive, terminal' = terminal,
  }

  action step = any {
    nondet e = 1.to(6).oneOf()
    live(e),
    timeout,
    nondet e = 0.to(2).oneOf()
    fetch(e),
    replay,
    finish(eof), finish(malformed),
    ended,
  }

  // `step` for the model-based test: live events more often than the end of
  // the track, or most random traces end before the FETCH. Only draft-18
  // reaches this reader (DYNAMIC_GROUPS), and its FETCH carries no Object
  // Status (§11.2.1.1), so no fetched oldEnd.
  action traceStep = any {
    nondet e = 1.to(6).oneOf()
    live(e),
    nondet e = 1.to(6).oneOf()
    live(e),
    nondet e = 1.to(6).oneOf()
    live(e),
    timeout,
    nondet e = 0.to(1).oneOf()
    fetch(e),
    replay,
    nondet e = Set(eof, malformed).oneOf()
    finish(e),
    ended,
  }

  val prefix = bypass.concat(fetched)
  val suffix = if (terminal == malformed) direct.append(malformed) else direct
  val endedWaiting = terminal == eof and timers == 0 and direct.length() == 0
  val replays = timers == 1 or endedWaiting
  val safety = and {
    timers <= 1,
    phase != "done" or terminal != 0,
    terminal == 0 or phase == "done" or (endedWaiting and phase == "drain"),
    (phase == "wait") == (undecided and terminal == 0),
    timers == 1 or fetched.length() == 0,
    if (phase == "fetch" or phase == "drain")
      and {
        replays, direct.length() == 0,
        output.concat(held) == prefix.concat(before),
        phase != "fetch" or output == prefix,
      }
    else if (replays)
      output == prefix.concat(before).concat(suffix) and held.length() == 0
    else
      output == bypass.concat(suffix) and held == before,
  }

  // The unused held Vec stays allocated until the task returns.
  run freshWinsTest = init.then(live(old)).then(live(fresh)).then(live(oldEnd))
    .then(finish(eof)).expect(safety and output == [fresh, oldEnd])

  run fallbackTest = init.then(live(old)).then(live(oldEnd)).then(timeout)
    .then(fetch(old)).then(fetch(0)).then(replay).then(replay).then(replay)
    .then(live(fresh)).expect(safety and output == [old, old, oldEnd, fresh])

  run bypassTest = init.then(live(oldEnd)).then(live(freshReset)).then(live(freshEnd))
    .then(timeout).then(fetch(0)).then(replay).then(replay)
    .then(finish(malformed)).expect(safety and output == [freshReset, freshEnd, oldEnd, malformed])

  run resetFollowsMediaTest = init.then(live(old)).then(live(oldReset))
    .then(timeout).then(fetch(0)).then(replay).then(replay)
    .expect(safety and output == [old, oldReset])

  run freshWinsAfterResetTest = init.then(live(old)).then(live(oldReset))
    .then(live(fresh)).expect(safety and output == [fresh])

  run earlyEofTest = init.then(live(old)).then(finish(eof))
    .then(replay).then(replay)
    .expect(safety and output == [old] and phase == "done")

  run earlyErrorTest = init.then(live(oldEnd)).then(finish(malformed))
    .expect(safety and output == [malformed])
}

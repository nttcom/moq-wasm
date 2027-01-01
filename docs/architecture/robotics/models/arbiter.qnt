// A model of `Arbiter` (crates/robotics/src/arbiter.rs) and
// `Action::entry_time` (record.rs).
//
// From this directory, with Java 27 on PATH for verify:
// npx -y @informalsystems/quint typecheck arbiter.qnt
// npx -y @informalsystems/quint test arbiter.qnt
// npx -y @informalsystems/quint run arbiter.qnt --invariant=safety --max-samples=10000 --max-steps=20
// npx -y @informalsystems/quint verify arbiter.qnt --invariant=safety --max-steps=5 --server-endpoint=localhost:19113
//
// One synchronous Arbiter call per step. Unlike Robot, callers can replace
// episodes and reuse the arbiter after loss. Only policy permission matters
// for episodes. Monotone time in 100 ms units, 4..14, including equal times.
// Two-entry chunks, dt 1 or 2, age -1..4 and seq 0..1 (0..2 in the traces the
// replay takes). No overflow.
// Observe Apply count (surviving suffix), control reason and resulting driver,
// and Hold reason. Payloads, output ordering and tick scheduling are abstracted.
//
// Model-based test: mbt.sh replays traces on an `Arbiter`
// (crates/robotics/src/arbiter/model_based_tests.rs).
// expect: ok
// mbt: arbiter::model_based_tests::the_code_follows_every_trace_of_the_model --step traceStep --max-steps 30
module arbiter {
  pure val operators = Set("alice", "bob")
  pure val candidates = operators.union(Set("policy"))
  pure val senders = candidates.union(Set("other"))
  pure val emptySeq = candidates.mapBy(_ => -1)
  type State = { op: str, enabled: bool, seq: str -> int, armed: int, stale: bool, held: str }
  type Event = { kind: str, who: str, num: int, basis: int, dt: int, now: int }
  type Output = { count: int, control: str, hold: str }
  pure val silent = { count: 0, control: "", hold: "" }
  pure val initial = { op: "", enabled: false, seq: emptySeq, armed: 0, stale: false, held: "" }
  pure def driver(s: State): str =
    if (s.op != "") s.op else if (s.enabled) "policy" else ""

  var s: State
  var prev: State
  var event: Event
  var out: Output

  pure def call(k, w, n, age, dt, t) =
    { kind: k, who: w, num: n, basis: t - age, dt: dt, now: t }

  action init = all {
    s' = initial, prev' = initial, out' = silent,
    event' = call("init", "", 0, 0, 1, 4),
  }

  pure def settle(old, nextState, e) = {
    val changed = driver(old) != driver(nextState)
    val stop = changed and driver(nextState) == "" and old.held == ""
    val reason = if (e.kind == "left") "left" else "episode"
    val hold = if (stop) "stale" else ""
    { state: if (changed) { ...nextState, armed: e.now, stale: false,
        held: if (stop) hold else old.held } else nextState,
      output: { ...silent, hold: hold, control: if (changed or e.kind == "start") reason else "" } }
  }

  pure def transition(a: State, e: Event): { state: State, output: Output } = {
    val d = driver(a)
    val w = e.who
    val idle = { state: a, output: silent }
    if (e.kind == "loss")
      { state: { ...initial, armed: a.armed, held: "session" },
        output: { ...silent, hold: if (a.held == "session") "" else "session" } }
    else if (e.kind == "tick") {
      if (d == "" or a.stale or e.now - a.armed < 5) idle
      else {
        val stop = if (a.held == "") "stale" else ""
        { state: { ...a, op: "", stale: d == "policy",
            armed: if (d == "policy") a.armed else e.now,
            held: if (stop == "") a.held else stop },
          output: { ...silent, hold: stop, control: "stale" } }
      }
    } else if (e.kind == "left") {
      if (not(candidates.contains(w))) idle
      else settle(a, { ...a, op: if (a.op == w) "" else a.op,
        enabled: a.enabled and w != "policy", seq: a.seq.set(w, -1) }, e)
    } else if (e.kind == "action") {
      val allowed = d == w or ((d == "" or d == "policy") and operators.contains(w))
      val first = e.basis + e.dt
      val count = if (first >= e.now) 2 else if (first + e.dt >= e.now) 1 else 0
      if (not(allowed)) idle
      else if (e.num <= a.seq.get(w) or e.basis > e.now or e.now - e.basis > 3 or count == 0) idle
      else { state: { ...a, op: if (d == w) a.op else w, seq: a.seq.set(w, e.num),
               held: "", stale: false, armed: e.now },
             output: { ...silent, count: count, control: if (d == w) "" else "action" } }
    } else settle(a, { ...a, enabled: e.kind == "start" and w == "policy" }, e)
  }

  action accept(e) = {
    val result = transition(s, e)
    all { e.now >= event.now, prev' = s, event' = e, s' = result.state, out' = result.output }
  }
  // Only an action reads `n`, `age` and `dt`, so the other kinds leave them out:
  // choosing them there makes the states too slow to check all of.
  action step = {
    nondet t = event.now.to(14).oneOf()
    nondet w = senders.oneOf()
    any {
      {
        nondet n = 0.to(1).oneOf()
        nondet age = (-1).to(4).oneOf()
        nondet dt = 1.to(2).oneOf()
        accept(call("action", w, n, age, dt, t))
      },
      {
        nondet k = Set("tick", "left", "start", "end", "loss").oneOf()
        accept(call(k, w, 0, 0, 1, t))
      },
    }
  }

  // `step` for the model-based test: time passes slowly and goes past 14, and
  // losses are rarer, or most random traces reach 14 within a few steps and
  // the dead man rarely fires.
  pure val traceKinds = [
    "action", "action", "action", "tick", "tick", "tick", "left", "start", "start", "end", "loss",
  ]
  action traceStep = {
    nondet t = event.now.to(event.now + 2).oneOf()
    nondet w = senders.oneOf()
    nondet i = 0.to(traceKinds.length() - 1).oneOf()
    nondet n = 0.to(2).oneOf()
    nondet age = (-1).to(4).oneOf()
    nondet dt = 1.to(2).oneOf()
    accept(call(traceKinds[i], w, n, age, dt, t))
  }

  val eligible = {
    val w = event.who
    val age = event.now - event.basis
    val permission = if (prev.op != "") w == prev.op
      else operators.contains(w) or (w == "policy" and prev.enabled)
    if (not(permission)) false else
      event.num > prev.seq.get(w) and age >= 0 and age <= 3 and age <= 2 * event.dt
  }
  val actionSafety = {
    val w = event.who
    if (not(eligible)) s == prev and out == silent
    else all {
      driver(s) == w, s.enabled == prev.enabled,
      s.seq == prev.seq.set(w, event.num), s.armed == event.now,
      s.held == "", not(s.stale), out.hold == "",
      out.count == (if (event.now - event.basis > event.dt) 1 else 2),
      out.control == (if (prev.op == "" and operators.contains(w)) "action" else ""),
    }
  }
  val tickSafety = {
    if ((prev.op == "" and not(prev.enabled)) or prev.stale or event.now < prev.armed + 5)
      s == prev and out == silent
    else all {
      out.control == "stale", out.count == 0,
      driver(s) == (if (prev.enabled) "policy" else ""),
      s.op == "", s.enabled == prev.enabled, s.seq == prev.seq,
      s.stale == (prev.op == ""), s.armed == (if (prev.op == "") prev.armed else event.now),
      out.hold == (if (prev.held == "") "stale" else ""),
      s.held == (if (prev.held == "") "stale" else prev.held),
    }
  }
  val membershipSafety = {
    val left = event.kind == "left"
    val op = if (left and event.who == prev.op) "" else prev.op
    val policy = if (left) prev.enabled and event.who != "policy"
      else event.kind == "start" and event.who == "policy"
    val expected = if (op != "") op else if (policy) "policy" else ""
    val change = driver(prev) != expected
    val stop = change and expected == "" and prev.held == ""
    all {
      s.op == op, s.enabled == policy, driver(s) == expected,
      s.seq == (if (left and candidates.contains(event.who)) prev.seq.set(event.who, -1) else prev.seq),
      s.armed == (if (change) event.now else prev.armed), s.stale == (prev.stale and not(change)),
      out.count == 0, out.hold == (if (stop) "stale" else ""),
      s.held == (if (stop) "stale" else prev.held),
      out.control == (if (event.kind == "start" or change) (if (left) "left" else "episode") else ""),
    }
  }
  val safety =
    if (event.kind == "init") s == initial and out == silent
    else if (event.kind == "action") actionSafety
    else if (event.kind == "tick") tickSafety
    else if (event.kind == "loss") all {
      s.op == "", not(s.enabled), driver(s) == "", not(s.stale),
      candidates.forall(w => s.seq.get(w) == -1), s.held == "session",
      out.control == "", out.count == 0, out.hold == (if (prev.held == "session") "" else "session"),
    } else membershipSafety

  action check(ok) = all { assert(ok), s' = s, prev' = prev, event' = event, out' = out }
  action invoke(k, w, t) = accept(call(k, w, 0, 0, 1, t))
  action send(w, n, age, dt, t) = accept(call("action", w, n, age, dt, t))

  run takeoverAndFallbackTest = init
    .then(invoke("start", "policy", 4))
    .then(send("policy", 0, 0, 1, 4))
    .then(send("alice", 1, 3, 2, 4))
    .then(check(safety and out.count == 1 and out.control == "action" and driver(s) == "alice"))
    .then(send("bob", 2, 0, 1, 5))
    .then(check(safety and out == silent))
    .then(send("policy", 1, 0, 1, 6))
    .then(check(safety and out == silent))
    .then(invoke("tick", "", 9))
    .then(check(safety and driver(s) == "policy" and out.hold == "stale"))
    .then(invoke("tick", "", 14))
    .then(check(safety and out.hold == "" and out.control == "stale"))
    .then(invoke("tick", "", 14))
    .then(check(safety and out == silent))
    .then(send("policy", 1, 0, 1, 14))
    .then(check(safety and out.count == 2 and s.held == ""))

  run rejectedInputsDoNotRearmTest = init
    .then(send("bob", 1, 0, 1, 4))
    .then(send("bob", 2, 4, 2, 8))
    .then(check(safety and out == silent))
    .then(send("bob", 2, 3, 1, 8))
    .then(check(safety and out == silent))
    .then(send("bob", 2, -1, 1, 8))
    .then(check(safety and out == silent))
    .then(send("bob", 1, 0, 1, 8))
    .then(check(safety and out == silent))
    .then(invoke("tick", "", 8))
    .then(check(safety and out == silent))
    .then(invoke("tick", "", 9))
    .then(check(safety and out.hold == "stale" and driver(s) == ""))
    .then(send("bob", 0, 0, 1, 9))
    .then(check(safety and out == silent))
    .then(invoke("left", "bob", 9))
    .then(send("bob", 0, 0, 1, 9))
    .then(check(safety and out.count == 2))

  run withdrawalAndLossTest = init
    .then(invoke("start", "policy", 4))
    .then(send("policy", 2, 0, 1, 4))
    .then(send("alice", 2, 0, 1, 5))
    .then(invoke("left", "policy", 6))
    .then(check(safety and driver(s) == "alice" and out == silent))
    .then(invoke("left", "alice", 7))
    .then(check(safety and driver(s) == "" and out.hold == "stale"))
    .then(invoke("start", "policy", 8))
    .then(send("policy", 2, 0, 1, 8))
    .then(send("bob", 2, 0, 1, 8))
    .then(invoke("tick", "", 13))
    .then(check(safety and out.hold == "stale"))
    .then(invoke("loss", "", 13))
    .then(check(safety and out.hold == "session" and driver(s) == ""))
    .then(invoke("loss", "", 13))
    .then(check(safety and out == silent))
    .then(send("bob", 0, 0, 1, 14))
    .then(check(safety and out.count == 2))

  run replacementAndEndTest = init
    .then(invoke("start", "", 4))
    .then(check(safety and out.control == "episode" and driver(s) == ""))
    .then(invoke("start", "policy", 4))
    .then(invoke("start", "policy", 8))
    .then(check(safety and out.control == "episode"))
    .then(invoke("tick", "", 9))
    .then(check(safety and out.hold == "stale"))
    .then(invoke("end", "", 9))
    .then(check(safety and driver(s) == "" and out.control == "episode" and out.hold == ""))
}

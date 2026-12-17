// A model of `FetchDataReceiver` and `FetchCarry`
// (crates/moqt/src/modules/moqt/data_plane/stream/fetch_data_receiver.rs).
//
// `setup` creates an accepted receiver with `check_with(ledger)` and optional
// `carry_with(session, remainder, end)` / `arrived_on(generation, request_end)`
// from `subscriber.fetch.rs` (`accept_fetch_receiver`). `version` is abstracted
// by `hasRequestEnd`: draft-18 passes a `FetchRequestEnd`, draft-14 none.
//
// - `object(g, o, bad)`: `reader.next()` yields a fetch object. A non-conflicting
//   object advances `carry.delivered` (`remainder.start = location + 1`) and
//   is returned. `bad` is a failed immutable-properties or ledger check
//   (`malformedTrack`): the `?` in `receive` returns `MalformedTrack` without
//   `response_ended()` and without clearing `ledger`. The remainder start is
//   not advanced, and the object is not returned.
// - `unknownRange`: `Fetch::UnknownRange` changes neither the carry nor the
//   ledger nor the request end.
// - `endStream`: `Fetch::End` calls `response_ended()`, clears `ledger`, and
//   returns End.
// - `closedError(restFails)`: the reader fails with a `Closed` error. The
//   receiver calls `response_ended()` first. With a carry, a connection
//   generation different from `arrival_generation`, and a non-empty remainder
//   (`rest_is_empty`), it tries `carry.rest(generation)`: the re-sent FETCH
//   can fail (returning the original Closed error, clearing its ledger) or
//   succeed (replacing the reader/request_end and continuing the same
//   `receive` loop, keeping the ledger and the remainder start). Otherwise it
//   returns the error and clears the ledger. A migrated-but-empty or
//   same-generation Closed never sends another FETCH.
// - `otherError`: a decode/protocol/non-Closed error ends the receive loop
//   with `response_ended()` and no resume, clearing the ledger.
// - `migrate`: the session moves from connection generation 0 to 1. This is
//   the only reason `carry.rest` can succeed; reading input objects on the
//   old or new generation is abstracted (the reader's generation is
//   `arrivalGen`, checked against `sessionGen`).
// - `dropReceiver`: dropping a still-pending `FetchRequestEnd` cancels the
//   request stream (`response_ended=false`); an already signaled one stays
//   finished.
//
// `rest_is_empty`: `end.object_id == 0` is the "entire group" End Location,
// so it is empty only when `start.group_id > end.group_id`; otherwise the
// pair is compared lexicographically. `lastG/lastO` and `returnedCount` are
// independent ghosts of the last returned object; `resumeLog` independently
// records each re-sent FETCH's start, generation and outcome. Input objects
// arrive in strictly increasing Location order (ascending fetch order), as
// the carry is only installed for non-descending fetches.
//
// Switches:
// - RESUME_ON_CLOSED (guard): on a Closed reader error, a carry resumes on
//   the new generation when the remainder is non-empty. Off, the receiver
//   fails with the original error instead.
// - RETAIN_LEDGER_ON_RESUME (guard): a successful re-sent FETCH keeps the
//   session's ledger attached to the receiver. Off, it clears the ledger.
//
// Bounds: connection generations 0..1, Locations with group 0..MAX_GROUP and
// object 0..MAX_OBJECT, four setup scenarios in the bounded step (the run
// tests cover the empty/entire-group boundaries), and at most one resume
// attempt (arrival generation catches up to the session generation).
//
// Check (from docs/architecture/moqt/models, Java 21+):
//   npx -y @informalsystems/quint@0.34.0 typecheck fetch_data_receiver.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main=fetch_data_receiver_current fetch_data_receiver.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main=fetch_data_receiver_current --invariant=safety --max-samples=10000 --max-steps=20 --seed=1 fetch_data_receiver.qnt
//   npx -y @informalsystems/quint@0.34.0 verify --backend=tlc --main=fetch_data_receiver_current --invariant=safety fetch_data_receiver.qnt
module fetch_data_receiver {
  // models: crates/moqt/src/modules/moqt/data_plane/stream/fetch_data_receiver.rs
  // models: crates/moqt/src/modules/moqt/domains/subscriber/fetch.rs
  // models: crates/moqt/src/modules/moqt/domains/fetch_handle.rs
  const MAX_GEN: int
  const MAX_GROUP: int
  const MAX_OBJECT: int
  const RESUME_ON_CLOSED: bool
  const RETAIN_LEDGER_ON_RESUME: bool

  type Scenario = { startG: int, startO: int, endG: int, endO: int }
  type Resume = {
    startG: int,
    startO: int,
    prevArrival: int,
    gen: int,
    failed: bool,
    lastG: int,
    lastO: int,
    returnedCount: int,
  }

  pure val scenarios = List(
    { startG: 0, startO: 0, endG: 1, endO: 2 },
    { startG: 1, startO: 2, endG: 1, endO: 2 },
    { startG: 2, startO: 0, endG: 1, endO: 0 },
    { startG: 1, startO: 0, endG: 1, endO: 0 },
  )

  var phase: str
  var carry: bool
  var hasRequestEnd: bool
  var sessionGen: int
  var arrivalGen: int
  var ledger: bool
  var requestEnd: str
  var dropped: bool

  var rangeG: int
  var rangeO: int
  var endG: int
  var endO: int
  var remG: int
  var remO: int

  // Independent observations.
  var lastG: int
  var lastO: int
  var returnedCount: int
  var resumeLog: List[Resume]
  var unresumed: bool

  action init = all {
    phase' = "unconfigured",
    carry' = false,
    hasRequestEnd' = false,
    sessionGen' = 0,
    arrivalGen' = 0,
    ledger' = false,
    requestEnd' = "none",
    dropped' = false,
    rangeG' = 0, rangeO' = 0, endG' = 0, endO' = 0,
    remG' = 0, remO' = 0,
    lastG' = -1, lastO' = -1, returnedCount' = 0,
    resumeLog' = List(),
    unresumed' = false,
  }

  pure def restEmpty(sg: int, so: int, eg: int, eo: int): bool =
    if (eo == 0) sg > eg else (sg > eg or (sg == eg and so >= eo))

  pure def responseEnded(r: str): str =
    if (r == "pending") "finished" else r

  action setup(
    useCarry: bool,
    startG: int,
    startO: int,
    finishG: int,
    finishO: int,
    withRequestEnd: bool,
  ): bool = all {
    phase == "unconfigured",
    phase' = "reading",
    carry' = useCarry,
    hasRequestEnd' = withRequestEnd,
    sessionGen' = 0,
    arrivalGen' = 0,
    ledger' = true,
    requestEnd' = if (withRequestEnd) "pending" else "none",
    dropped' = false,
    rangeG' = startG, rangeO' = startO,
    endG' = finishG, endO' = finishO,
    remG' = startG, remO' = startO,
    lastG' = -1, lastO' = -1, returnedCount' = 0,
    resumeLog' = List(),
    unresumed' = false,
  }

  action migrate: bool = all {
    phase == "reading", not(dropped),
    sessionGen < MAX_GEN,
    sessionGen' = sessionGen + 1,
    phase' = phase, carry' = carry, hasRequestEnd' = hasRequestEnd,
    arrivalGen' = arrivalGen, ledger' = ledger, requestEnd' = requestEnd,
    dropped' = dropped,
    rangeG' = rangeG, rangeO' = rangeO, endG' = endG, endO' = endO,
    remG' = remG, remO' = remO,
    lastG' = lastG, lastO' = lastO, returnedCount' = returnedCount,
    resumeLog' = resumeLog, unresumed' = unresumed,
  }

  action object(g: int, o: int, bad: bool): bool = all {
    phase == "reading", not(dropped),
    0 <= g and g <= MAX_GROUP, 0 <= o and o <= MAX_OBJECT,
    (returnedCount == 0) or (g > lastG) or (g == lastG and o > lastO),
    sessionGen' = sessionGen, arrivalGen' = arrivalGen,
    rangeG' = rangeG, rangeO' = rangeO, endG' = endG, endO' = endO,
    hasRequestEnd' = hasRequestEnd, dropped' = dropped,
    resumeLog' = resumeLog, unresumed' = unresumed,
    if (bad) all {
      phase' = "malformed",
      ledger' = ledger,
      requestEnd' = requestEnd,
      carry' = carry,
      remG' = remG, remO' = remO,
      lastG' = lastG, lastO' = lastO, returnedCount' = returnedCount,
    } else all {
      phase' = "reading",
      ledger' = ledger,
      requestEnd' = requestEnd,
      carry' = carry,
      remG' = if (carry) g else remG,
      remO' = if (carry) o + 1 else remO,
      lastG' = g, lastO' = o, returnedCount' = returnedCount + 1,
    },
  }

  action unknownRange(g: int, o: int): bool = all {
    phase == "reading", not(dropped),
    0 <= g and g <= MAX_GROUP, 0 <= o and o <= MAX_OBJECT,
    phase' = phase, carry' = carry, hasRequestEnd' = hasRequestEnd,
    sessionGen' = sessionGen, arrivalGen' = arrivalGen,
    ledger' = ledger, requestEnd' = requestEnd, dropped' = dropped,
    rangeG' = rangeG, rangeO' = rangeO, endG' = endG, endO' = endO,
    remG' = remG, remO' = remO,
    lastG' = lastG, lastO' = lastO, returnedCount' = returnedCount,
    resumeLog' = resumeLog, unresumed' = unresumed,
  }

  action endStream: bool = all {
    phase == "reading", not(dropped),
    phase' = "ended",
    carry' = carry, hasRequestEnd' = hasRequestEnd,
    sessionGen' = sessionGen, arrivalGen' = arrivalGen,
    ledger' = false,
    requestEnd' = responseEnded(requestEnd),
    dropped' = dropped,
    rangeG' = rangeG, rangeO' = rangeO, endG' = endG, endO' = endO,
    remG' = remG, remO' = remO,
    lastG' = lastG, lastO' = lastO, returnedCount' = returnedCount,
    resumeLog' = resumeLog, unresumed' = unresumed,
  }

  action closedError(restFails: bool): bool = {
    val resumable = carry and sessionGen != arrivalGen and
      not(restEmpty(remG, remO, endG, endO))
    all {
      phase == "reading", not(dropped),
      carry' = carry, hasRequestEnd' = hasRequestEnd,
      sessionGen' = sessionGen, dropped' = dropped,
      rangeG' = rangeG, rangeO' = rangeO, endG' = endG, endO' = endO,
      remG' = remG, remO' = remO,
      lastG' = lastG, lastO' = lastO, returnedCount' = returnedCount,
      if (RESUME_ON_CLOSED and resumable) all {
        resumeLog' = resumeLog.append({
          startG: remG, startO: remO,
          prevArrival: arrivalGen, gen: sessionGen,
          failed: restFails, lastG: lastG, lastO: lastO,
          returnedCount: returnedCount,
        }),
        unresumed' = unresumed,
        if (restFails) all {
          phase' = "failed",
          ledger' = false,
          requestEnd' = responseEnded(requestEnd),
          arrivalGen' = arrivalGen,
        } else all {
          phase' = "reading",
          ledger' = if (RETAIN_LEDGER_ON_RESUME) ledger else false,
          requestEnd' = if (hasRequestEnd) "pending" else "none",
          arrivalGen' = sessionGen,
        },
      } else all {
        phase' = "failed",
        ledger' = false,
        requestEnd' = responseEnded(requestEnd),
        arrivalGen' = arrivalGen,
        resumeLog' = resumeLog,
        unresumed' = (unresumed or resumable),
      },
    }
  }

  action otherError: bool = all {
    phase == "reading", not(dropped),
    phase' = "failed",
    carry' = carry, hasRequestEnd' = hasRequestEnd,
    sessionGen' = sessionGen, arrivalGen' = arrivalGen,
    ledger' = false, requestEnd' = responseEnded(requestEnd),
    dropped' = dropped,
    rangeG' = rangeG, rangeO' = rangeO, endG' = endG, endO' = endO,
    remG' = remG, remO' = remO,
    lastG' = lastG, lastO' = lastO, returnedCount' = returnedCount,
    resumeLog' = resumeLog, unresumed' = unresumed,
  }

  action dropReceiver: bool = all {
    phase != "unconfigured", not(dropped),
    dropped' = true,
    phase' = if (phase == "reading") "dropped" else phase,
    requestEnd' = if (requestEnd == "pending") "cancelled" else requestEnd,
    carry' = carry, hasRequestEnd' = hasRequestEnd,
    sessionGen' = sessionGen, arrivalGen' = arrivalGen,
    ledger' = ledger, rangeG' = rangeG, rangeO' = rangeO,
    endG' = endG, endO' = endO, remG' = remG, remO' = remO,
    lastG' = lastG, lastO' = lastO, returnedCount' = returnedCount,
    resumeLog' = resumeLog, unresumed' = unresumed,
  }

  action stutter: bool = all {
    phase' = phase, carry' = carry, hasRequestEnd' = hasRequestEnd,
    sessionGen' = sessionGen, arrivalGen' = arrivalGen,
    ledger' = ledger, requestEnd' = requestEnd, dropped' = dropped,
    rangeG' = rangeG, rangeO' = rangeO, endG' = endG, endO' = endO,
    remG' = remG, remO' = remO,
    lastG' = lastG, lastO' = lastO, returnedCount' = returnedCount,
    resumeLog' = resumeLog, unresumed' = unresumed,
  }

  action step = any {
    nondet i = 0.to(3).oneOf()
    nondet useCarry = Set(false, true).oneOf()
    nondet withRequestEnd = Set(false, true).oneOf()
    setup(useCarry, scenarios[i].startG, scenarios[i].startO,
      scenarios[i].endG, scenarios[i].endO, withRequestEnd),
    migrate,
    nondet g = 0.to(MAX_GROUP).oneOf()
    nondet o = 0.to(MAX_OBJECT).oneOf()
    nondet bad = Set(false, true).oneOf()
    object(g, o, bad),
    nondet g = 0.to(MAX_GROUP).oneOf()
    nondet o = 0.to(MAX_OBJECT).oneOf()
    unknownRange(g, o),
    endStream,
    nondet restFails = Set(false, true).oneOf()
    closedError(restFails),
    otherError,
    dropReceiver,
    stutter,
  }

  val remainderConsistent: bool = and {
    if (carry) all {
      if (returnedCount == 0) (remG == rangeG and remO == rangeO)
      else (remG == lastG and remO == lastO + 1),
    } else all {
      remG == rangeG and remO == rangeO,
    },
    returnedCount >= 0,
    returnedCount <= (MAX_GROUP + 1) * (MAX_OBJECT + 1),
    if (returnedCount == 0) (lastG == -1 and lastO == -1)
    else (lastG >= 0 and lastG <= MAX_GROUP and
          lastO >= 0 and lastO <= MAX_OBJECT),
    sessionGen >= 0 and sessionGen <= MAX_GEN,
    arrivalGen >= 0 and arrivalGen <= sessionGen,
  }

  val resumeLogConsistent: bool = and {
    resumeLog.length() <= 1,
    resumeLog.indices().forall(i => {
      val e = resumeLog[i]
      and {
        e.gen == sessionGen,
        e.gen != e.prevArrival,
        not(restEmpty(e.startG, e.startO, endG, endO)),
        if (e.returnedCount == 0)
          (e.startG == rangeG and e.startO == rangeO)
        else (e.startG == e.lastG and e.startO == e.lastO + 1),
        if (e.failed)
          (phase == "failed" and not(ledger) and requestEnd != "pending")
        else arrivalGen == e.gen,
      }
    }),
    not(unresumed),
  }

  val requestEndConsistent: bool = and {
    phase == "reading" implies
      (ledger and requestEnd != "cancelled" and not(dropped)),
    phase == "ended" implies
      (not(ledger) and requestEnd != "pending" and requestEnd != "cancelled"),
    phase == "failed" implies
      (not(ledger) and requestEnd != "pending" and requestEnd != "cancelled"),
    phase == "malformed" implies (ledger and
      if (dropped)
        requestEnd == (if (hasRequestEnd) "cancelled" else "none")
      else
        requestEnd == (if (hasRequestEnd) "pending" else "none")),
    phase == "dropped" implies (dropped and
      (requestEnd == "cancelled" or requestEnd == "none" or
       requestEnd == "finished")),
    phase == "unconfigured" implies
      (requestEnd == "none" and not(dropped) and not(ledger)),
    dropped implies requestEnd != "pending",
  }

  val safety: bool = remainderConsistent and resumeLogConsistent and requestEndConsistent

  // A closed old connection resumes at the first object not delivered, keeps
  // the ledger, and finishes on End; dropping afterwards keeps the signaled
  // request end.
  run resumeTest = init
    .then(setup(true, 0, 0, 1, 2, true))
    .expect(phase == "reading" and ledger and requestEnd == "pending" and safety)
    .then(object(0, 0, false))
    .expect(remG == 0 and remO == 1 and returnedCount == 1 and safety)
    .then(unknownRange(0, 1))
    .expect(remG == 0 and remO == 1 and safety)
    .then(migrate)
    .expect(sessionGen == 1 and arrivalGen == 0 and safety)
    .then(closedError(false))
    .expect(phase == "reading" and arrivalGen == 1 and ledger and
            requestEnd == "pending" and resumeLog.length() == 1 and
            resumeLog[0].startG == 0 and resumeLog[0].startO == 1 and
            not(resumeLog[0].failed) and safety)
    .then(object(0, 1, false))
    .expect(remG == 0 and remO == 2 and returnedCount == 2 and safety)
    .then(endStream)
    .expect(phase == "ended" and not(ledger) and requestEnd == "finished" and safety)
    .then(dropReceiver)
    .expect(dropped and requestEnd == "finished" and phase == "ended" and safety)

  // The empty remainder at an ordinary End Location is not re-fetched.
  run resumeEmptyTest = init
    .then(setup(true, 1, 2, 1, 2, false))
    .then(migrate)
    .then(closedError(false))
    .expect(phase == "failed" and requestEnd == "none" and not(ledger) and
            resumeLog == List() and not(unresumed) and safety)

  // An entire-group End Location (object 0) is empty only past its group.
  run endObjectZeroTest = init
    .then(setup(true, 2, 0, 1, 0, false))
    .then(migrate)
    .then(closedError(false))
    .expect(phase == "failed" and resumeLog == List() and safety)
  run endObjectZeroInGroupTest = init
    .then(setup(true, 1, 0, 1, 0, false))
    .then(migrate)
    .then(closedError(false))
    .expect(phase == "reading" and arrivalGen == 1 and resumeLog.length() == 1 and
            resumeLog[0].startG == 1 and resumeLog[0].startO == 0 and safety)

  // Without migration the receiver does not re-fetch; a failed re-fetch
  // returns the original Closed error and clears the ledger.
  run sameGenerationTest = init
    .then(setup(true, 0, 0, 1, 2, false))
    .then(closedError(false))
    .expect(phase == "failed" and resumeLog == List() and not(ledger) and safety)
  run resumeFailsTest = init
    .then(setup(true, 0, 0, 1, 2, true))
    .then(migrate)
    .then(closedError(true))
    .expect(phase == "failed" and requestEnd == "finished" and not(ledger) and
            resumeLog.length() == 1 and resumeLog[0].failed and safety)

  // A conflicting/malformed fetch object returns early without signaling
  // response_ended or clearing the ledger; dropping it cancels the pending
  // request stream.
  run malformedTest = init
    .then(setup(true, 0, 0, 1, 2, true))
    .then(object(0, 0, true))
    .expect(phase == "malformed" and ledger and requestEnd == "pending" and
            remG == 0 and remO == 0 and returnedCount == 0 and safety)
    .then(dropReceiver)
    .expect(phase == "malformed" and dropped and requestEnd == "cancelled" and safety)

  // No carry means a Closed error never sends a new FETCH.
  run noCarryTest = init
    .then(setup(false, 0, 0, 1, 2, true))
    .then(migrate)
    .then(closedError(false))
    .expect(phase == "failed" and resumeLog == List() and requestEnd == "finished" and safety)
}

// expect: ok
module fetch_data_receiver_current {
  import fetch_data_receiver(
    MAX_GEN = 1,
    MAX_GROUP = 2,
    MAX_OBJECT = 2,
    RESUME_ON_CLOSED = true,
    RETAIN_LEDGER_ON_RESUME = true,
  ).*
}

// expect: violation
module fetch_data_receiver_without_resume {
  import fetch_data_receiver(
    MAX_GEN = 1,
    MAX_GROUP = 2,
    MAX_OBJECT = 2,
    RESUME_ON_CLOSED = false,
    RETAIN_LEDGER_ON_RESUME = true,
  ).*
}

// expect: violation
module fetch_data_receiver_without_retain_ledger {
  import fetch_data_receiver(
    MAX_GEN = 1,
    MAX_GROUP = 2,
    MAX_OBJECT = 2,
    RESUME_ON_CLOSED = true,
    RETAIN_LEDGER_ON_RESUME = false,
  ).*
}

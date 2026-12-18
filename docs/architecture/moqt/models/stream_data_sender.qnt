// A model of `StreamDataSender<HeaderSent>` and its multi-connection
// settlement (crates/moqt/src/modules/moqt/data_plane/stream/stream_data_sender.rs).
//
// The typestate makes `start` consume `StreamDataSender<Uninitialized>` and
// return `StreamDataSender<HeaderSent>`; the model starts after `start`, with
// a header on every wire stream. A wire stream is identified by an index.
// - `sendObject`: `send_object`. Rejected while a payload is incomplete
//   (`ensure_no_open_payload`). Each stream encodes the object (the Subgroup
//   encoder rejects an Object ID that does not increase; `bad` stands for any
//   other encoding failure) and then sends it. `settle` returns the error and
//   keeps all streams only when every stream failed; otherwise it drops the
//   failed streams and returns Ok. An encoder advances when encoding succeeds,
//   even if the following send fails. A transport failure marks that stream
//   `dead`; a dead stream fails every later send. An encoding failure does
//   not mark it dead.
// - `beginObject`: `begin_object`. Needs no open payload, a positive
//   `payload_len` and an object whose inline payload is empty (the callers
//   modelled here always pass an empty payload). On success it records
//   `payload_remaining = payload_len`.
// - `sendPayload`: `send_payload`. Rejects more bytes than remain without
//   changing anything. Sends the bytes on every stream and settles the same
//   way; only a successful call subtracts the bytes from `payload_remaining`.
// - `close`: `close`. Needs no open payload; closes every stream and settles.
//   A successful close sends FIN; a failed call leaves the sender as it was.
// - `reset`: `reset`. Unlike `close`, it does not require a complete payload.
//   It resets every stream and settles; a successful reset ends the sender.
//
// `phase` is `BetweenObjects` (`payload_remaining == 0`), `InPayload`
// (`payload_remaining > 0`), and `Closed` after a successful `close`
// (`closedFin`) or `reset` (`closedReset`). The Rust type has no closed field:
// callers (`TrackWriter`, the outlet send task) stop using a sender once it
// is closed or reset, so further calls are a stutter here. `set_priority`,
// `acknowledged`, and the `Uninitialized` header send change no modelled
// state and are omitted; `bad` covers validation failures other than the
// increasing Object ID. Stream failures are independent transport outcomes.
//
// Ghost observations (`sentIds`, `expectedPayload`, `sentPayload`,
// `sentAtDrop`, `everDead`) are kept apart from the sender's fields:
// `sentIds` is what each stream successfully accepted an object for,
// `expectedPayload`/`sentPayload` are the payload length announced by the
// last object and the bytes accepted for it, `sentAtDrop` freezes
// `sentPayload` for a stream when `settle` drops it, and `everDead` records
// every stream that has failed a transport send (`dead == everDead` asserts
// failures are sticky).
//
// Switches:
// - DROP_FAILED (guard): `settle` drops exactly the failed streams when at
//   least one succeeded. Off, it keeps failed streams as well, so a surviving
//   stream's payload accounting stops matching `payload_remaining`.
// - CLOSE_NEEDS_COMPLETE (guard): `close` calls `ensure_no_open_payload`.
//   Off, `close` returns Ok and enters `closedFin` with bytes still missing.
//
// Bounds: two wire streams (0, 1), Object IDs 0..MAX_OBJ, payload chunks
// 0..MAX_PAYLOAD. Multiple wire streams only arise during session migration.
//
// Check (from docs/architecture/moqt/models, Java 21+):
//   npx -y @informalsystems/quint@0.34.0 typecheck stream_data_sender.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main=stream_data_sender_current stream_data_sender.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main=stream_data_sender_current --invariant=safety --max-samples=10000 --max-steps=20 --seed=1 stream_data_sender.qnt
//   ./check.sh stream_data_sender.qnt
module stream_data_sender {
  const MAX_OBJ: int
  const MAX_PAYLOAD: int
  const DROP_FAILED: bool
  const CLOSE_NEEDS_COMPLETE: bool

  pure val initialStreams = Set(0, 1)

  var streams: Set[int]
  var dead: Set[int]
  var everDead: Set[int]
  var prevId: int -> int
  var payloadRemaining: int
  var phase: str

  // Independent observations of what each stream actually accepted.
  var sentIds: int -> List[int]
  var expectedPayload: int -> int
  var sentPayload: int -> int
  var sentAtDrop: int -> int

  action init = all {
    streams' = initialStreams,
    dead' = Set(),
    everDead' = Set(),
    prevId' = initialStreams.mapBy(_ => -1),
    payloadRemaining' = 0,
    phase' = "between",
    sentIds' = initialStreams.mapBy(_ => List()),
    expectedPayload' = initialStreams.mapBy(_ => 0),
    sentPayload' = initialStreams.mapBy(_ => 0),
    sentAtDrop' = initialStreams.mapBy(_ => 0),
  }

  pure def failed(mask: int, s: int): bool =
    (s == 0 and (mask == 1 or mask == 3)) or
    (s == 1 and (mask == 2 or mask == 3))

  pure def fails(dead: Set[int], mask: int, s: int): bool =
    dead.contains(s) or failed(mask, s)

  pure def encFailed(prev: int, bad: bool, id: int): bool =
    bad or prev >= id

  pure def strictlyIncreasing(xs: List[int]): bool =
    xs.indices().forall(i => i + 1 < xs.length() implies xs[i] < xs[i + 1])

  pure def frozenSent(
    atDrop: int -> int,
    sent: int -> int,
    before: Set[int],
    after: Set[int],
  ): int -> int =
    before.filter(s => not(after.contains(s))).fold(atDrop, (m, s) =>
      m.set(s, sent.get(s)))

  action sendObject(id: int, bad: bool, mask: int): bool = {
    val present = streams
    val allErr = present.forall(s =>
      encFailed(prevId.get(s), bad, id) or fails(dead, mask, s))
    val okSet = present.filter(s =>
      not(encFailed(prevId.get(s), bad, id)) and not(fails(dead, mask, s)))
    val newlyDead = present.filter(s =>
      not(encFailed(prevId.get(s), bad, id)) and failed(mask, s))
    val deadNext = dead.union(newlyDead)
    val everDeadNext = everDead.union(newlyDead)
    val prevNext = present.fold(prevId, (m, s) =>
      if (encFailed(prevId.get(s), bad, id)) m else m.set(s, id))
    all {
      payloadRemaining' = payloadRemaining,
      expectedPayload' = expectedPayload,
      sentPayload' = sentPayload,
      if (phase != "between") all {
        streams' = streams,
        dead' = dead,
        everDead' = everDead,
        prevId' = prevId,
        phase' = phase,
        sentIds' = sentIds,
        sentAtDrop' = sentAtDrop,
      } else all {
        prevId' = prevNext,
        phase' = phase,
        dead' = deadNext,
        everDead' = everDeadNext,
        if (allErr) all {
          streams' = streams,
          sentIds' = sentIds,
          sentAtDrop' = sentAtDrop,
        } else {
          val after = if (DROP_FAILED) okSet else present
          all {
            streams' = after,
            sentIds' = okSet.fold(sentIds, (m, s) => m.set(s, m.get(s).append(id))),
            sentAtDrop' = frozenSent(sentAtDrop, sentPayload, present, after),
          }
        },
      },
    }
  }

  action beginObject(id: int, bad: bool, mask: int, len: int): bool = {
    val present = streams
    val allErr = present.forall(s =>
      encFailed(prevId.get(s), bad, id) or fails(dead, mask, s))
    val okSet = present.filter(s =>
      not(encFailed(prevId.get(s), bad, id)) and not(fails(dead, mask, s)))
    val newlyDead = present.filter(s =>
      not(encFailed(prevId.get(s), bad, id)) and failed(mask, s))
    val deadNext = dead.union(newlyDead)
    val everDeadNext = everDead.union(newlyDead)
    val prevNext = present.fold(prevId, (m, s) =>
      if (encFailed(prevId.get(s), bad, id)) m else m.set(s, id))
    all {
      if (phase != "between" or len <= 0) all {
        streams' = streams,
        dead' = dead,
        everDead' = everDead,
        prevId' = prevId,
        payloadRemaining' = payloadRemaining,
        phase' = phase,
        sentIds' = sentIds,
        expectedPayload' = expectedPayload,
        sentPayload' = sentPayload,
        sentAtDrop' = sentAtDrop,
      } else all {
        prevId' = prevNext,
        dead' = deadNext,
        everDead' = everDeadNext,
        if (allErr) all {
          streams' = streams,
          payloadRemaining' = payloadRemaining,
          phase' = phase,
          sentIds' = sentIds,
          expectedPayload' = expectedPayload,
          sentPayload' = sentPayload,
          sentAtDrop' = sentAtDrop,
        } else {
          val after = if (DROP_FAILED) okSet else present
          all {
            streams' = after,
            payloadRemaining' = len,
            phase' = "inPayload",
            sentIds' = okSet.fold(sentIds, (m, s) => m.set(s, m.get(s).append(id))),
            expectedPayload' = okSet.fold(expectedPayload, (m, s) => m.set(s, len)),
            sentPayload' = okSet.fold(sentPayload, (m, s) => m.set(s, 0)),
            sentAtDrop' = frozenSent(sentAtDrop, sentPayload, present, after),
          }
        },
      },
    }
  }

  action sendPayload(n: int, mask: int): bool = {
    val present = streams
    val allErr = present.forall(s => fails(dead, mask, s))
    val okSet = present.filter(s => not(fails(dead, mask, s)))
    val newlyDead = present.filter(s => failed(mask, s))
    val deadNext = dead.union(newlyDead)
    val everDeadNext = everDead.union(newlyDead)
    all {
      phase == "inPayload" or phase == "between",
      sentIds' = sentIds,
      prevId' = prevId,
      expectedPayload' = expectedPayload,
      if (n > payloadRemaining) all {
        // `ensure!(data.len() <= payload_remaining)` fails without sending.
        streams' = streams,
        dead' = dead,
        everDead' = everDead,
        payloadRemaining' = payloadRemaining,
        phase' = phase,
        sentPayload' = sentPayload,
        sentAtDrop' = sentAtDrop,
      } else if (allErr) all {
        streams' = streams,
        dead' = deadNext,
        everDead' = everDeadNext,
        payloadRemaining' = payloadRemaining,
        phase' = phase,
        sentPayload' = sentPayload,
        sentAtDrop' = sentAtDrop,
      } else {
        val after = if (DROP_FAILED) okSet else present
        all {
          streams' = after,
          dead' = deadNext,
          everDead' = everDeadNext,
          payloadRemaining' = payloadRemaining - n,
          phase' = if (payloadRemaining - n == 0) "between" else "inPayload",
          sentPayload' = okSet.fold(sentPayload, (m, s) => m.set(s, m.get(s) + n)),
          sentAtDrop' = frozenSent(sentAtDrop, sentPayload, present, after),
        }
      },
    }
  }

  action close(mask: int): bool = {
    val present = streams
    val allErr = present.forall(s => fails(dead, mask, s))
    val okSet = present.filter(s => not(fails(dead, mask, s)))
    val newlyDead = present.filter(s => failed(mask, s))
    val deadNext = dead.union(newlyDead)
    val everDeadNext = everDead.union(newlyDead)
    all {
      phase == "between" or phase == "inPayload",
      sentIds' = sentIds,
      prevId' = prevId,
      expectedPayload' = expectedPayload,
      sentPayload' = sentPayload,
      if ((payloadRemaining != 0) and CLOSE_NEEDS_COMPLETE) all {
        streams' = streams,
        dead' = dead,
        everDead' = everDead,
        payloadRemaining' = payloadRemaining,
        phase' = phase,
        sentAtDrop' = sentAtDrop,
      } else if (allErr) all {
        streams' = streams,
        dead' = deadNext,
        everDead' = everDeadNext,
        payloadRemaining' = payloadRemaining,
        phase' = phase,
        sentAtDrop' = sentAtDrop,
      } else {
        val after = if (DROP_FAILED) okSet else present
        all {
          streams' = after,
          dead' = deadNext,
          everDead' = everDeadNext,
          payloadRemaining' = payloadRemaining,
          phase' = "closedFin",
          sentAtDrop' = frozenSent(sentAtDrop, sentPayload, present, after),
        }
      },
    }
  }

  action reset(mask: int): bool = {
    val present = streams
    val allErr = present.forall(s => fails(dead, mask, s))
    val okSet = present.filter(s => not(fails(dead, mask, s)))
    val newlyDead = present.filter(s => failed(mask, s))
    val deadNext = dead.union(newlyDead)
    val everDeadNext = everDead.union(newlyDead)
    all {
      phase == "between" or phase == "inPayload",
      sentIds' = sentIds,
      prevId' = prevId,
      expectedPayload' = expectedPayload,
      sentPayload' = sentPayload,
      if (allErr) all {
        streams' = streams,
        dead' = deadNext,
        everDead' = everDeadNext,
        payloadRemaining' = payloadRemaining,
        phase' = phase,
        sentAtDrop' = sentAtDrop,
      } else {
        val after = if (DROP_FAILED) okSet else present
        all {
          streams' = after,
          dead' = deadNext,
          everDead' = everDeadNext,
          payloadRemaining' = payloadRemaining,
          phase' = "closedReset",
          sentAtDrop' = frozenSent(sentAtDrop, sentPayload, present, after),
        }
      },
    }
  }

  action stutter = all {
    Set("closedFin", "closedReset").contains(phase),
    streams' = streams,
    dead' = dead,
    everDead' = everDead,
    prevId' = prevId,
    payloadRemaining' = payloadRemaining,
    phase' = phase,
    sentIds' = sentIds,
    expectedPayload' = expectedPayload,
    sentPayload' = sentPayload,
    sentAtDrop' = sentAtDrop,
  }

  action step = any {
    nondet id = 0.to(MAX_OBJ).oneOf()
    nondet bad = Set(false, true).oneOf()
    nondet mask = 0.to(3).oneOf()
    sendObject(id, bad, mask),
    nondet id = 0.to(MAX_OBJ).oneOf()
    nondet bad = Set(false, true).oneOf()
    nondet mask = 0.to(3).oneOf()
    nondet len = 1.to(MAX_PAYLOAD).oneOf()
    beginObject(id, bad, mask, len),
    nondet n = 0.to(MAX_PAYLOAD).oneOf()
    nondet mask = 0.to(3).oneOf()
    sendPayload(n, mask),
    nondet mask = 0.to(3).oneOf()
    close(mask),
    nondet mask = 0.to(3).oneOf()
    reset(mask),
    stutter,
  }

  // Every surviving stream's announced payload minus bytes sent is exactly
  // the sender's remaining count, and a dropped stream's payload count is
  // frozen where it was dropped.
  val payloadConsistent: bool = and {
    0 <= payloadRemaining and payloadRemaining <= MAX_PAYLOAD,
    streams != Set(),
    streams.subseteq(initialStreams),
    dead.subseteq(initialStreams),
    phase == "between" or phase == "inPayload" or phase == "closedFin" or phase == "closedReset",
    phase == "between" implies payloadRemaining == 0,
    phase == "inPayload" implies payloadRemaining > 0,
    phase == "closedFin" implies payloadRemaining == 0,
    initialStreams.forall(s => sentPayload.get(s) <= expectedPayload.get(s)),
    initialStreams.forall(s => expectedPayload.get(s) <= MAX_PAYLOAD),
    initialStreams.forall(s =>
      if (streams.contains(s))
        expectedPayload.get(s) - sentPayload.get(s) == payloadRemaining
      else
        sentPayload.get(s) == sentAtDrop.get(s)),
  }

  val objectHistory: bool = and {
    initialStreams.forall(s => prevId.get(s) >= -1 and prevId.get(s) <= MAX_OBJ),
    initialStreams.forall(s => strictlyIncreasing(sentIds.get(s))),
    initialStreams.forall(s =>
      sentIds.get(s).indices().forall(i => sentIds.get(s)[i] <= prevId.get(s))),
  }

  // A stream reported as a transport failure stays dead: `everDead` is a
  // ghost of every failure and `dead` must keep all of them.
  val deadSticky: bool = dead == everDead

  val safety: bool = payloadConsistent and objectHistory and deadSticky

  // Object with payload sent in pieces, an overrun, an incomplete close, and
  // a clean FIN.
  run partialPayloadTest = init
    .then(beginObject(0, false, 0, 2))
    .expect(phase == "inPayload" and payloadRemaining == 2 and
            sentPayload.get(0) == 0 and sentPayload.get(1) == 0 and safety)
    .then(sendPayload(1, 0))
    .expect(payloadRemaining == 1 and sentPayload.get(0) == 1 and
            sentPayload.get(1) == 1 and safety)
    .then(sendObject(1, false, 0))
    .expect(phase == "inPayload" and payloadRemaining == 1 and
            sentIds.get(0) == List(0) and safety)
    .then(close(0))
    .expect(phase == "inPayload" and payloadRemaining == 1 and safety)
    .then(sendPayload(2, 0))
    .expect(payloadRemaining == 1 and sentPayload.get(0) == 1 and safety)
    .then(sendPayload(1, 0))
    .expect(phase == "between" and payloadRemaining == 0 and safety)
    .then(sendObject(1, false, 0))
    .expect(sentIds.get(0) == List(0, 1) and sentIds.get(1) == List(0, 1) and safety)
    .then(close(0))
    .expect(phase == "closedFin" and streams == Set(0, 1) and safety)

  // A reset ends a sender with an incomplete payload; the missing bytes stay
  // visible in `payload_remaining`.
  run resetIncompleteTest = init
    .then(beginObject(0, false, 0, 2))
    .then(sendPayload(1, 0))
    .then(reset(0))
    .expect(phase == "closedReset" and payloadRemaining == 1 and
            streams == Set(0, 1) and safety)

  // When every stream fails, the send returns an error and keeps all streams,
  // an encoder whose object encoded still advances past the failed object, and
  // the failed streams stay dead: a later send on them fails again.
  run allStreamsFailTest = init
    .then(sendObject(0, false, 3))
    .expect(streams == Set(0, 1) and dead == Set(0, 1) and
            prevId.get(0) == 0 and prevId.get(1) == 0 and
            sentIds.get(0) == List() and sentIds.get(1) == List() and safety)
    .then(sendObject(1, false, 0))
    .expect(streams == Set(0, 1) and dead == Set(0, 1) and
            prevId.get(0) == 1 and prevId.get(1) == 1 and
            sentIds.get(0) == List() and sentIds.get(1) == List() and safety)

  // One failed stream is dropped while the other sends the payload.
  run dropFailedStreamTest = init
    .then(beginObject(0, false, 1, 2))
    .expect(streams == Set(1) and dead == Set(0) and payloadRemaining == 2 and safety)
    .then(sendPayload(1, 0))
    .expect(payloadRemaining == 1 and sentPayload.get(1) == 1 and safety)
    .then(sendPayload(1, 0))
    .expect(phase == "between" and payloadRemaining == 0 and safety)
    .then(close(0))
    .expect(phase == "closedFin" and streams == Set(1) and safety)

  // A failed payload send on every stream leaves `payload_remaining`
  // unchanged and marks every stream dead.
  run failedPayloadMarksDeadTest = init
    .then(beginObject(0, false, 0, 2))
    .expect(phase == "inPayload" and payloadRemaining == 2 and safety)
    .then(sendPayload(1, 3))
    .expect(streams == Set(0, 1) and dead == Set(0, 1) and
            payloadRemaining == 2 and sentPayload.get(0) == 0 and safety)
    .then(sendPayload(1, 0))
    .expect(streams == Set(0, 1) and payloadRemaining == 2 and
            sentPayload.get(0) == 0 and safety)

  // An encoding failure changes nothing.
  run unencodableTest = init
    .then(beginObject(0, true, 0, 1))
    .expect(streams == Set(0, 1) and dead == Set() and prevId.get(0) == -1 and
            payloadRemaining == 0 and phase == "between" and safety)
}

// expect: ok
// mbt: modules::moqt::data_plane::stream::stream_data_sender::model_based_tests::the_code_follows_every_trace_of_the_model
module stream_data_sender_current {
  import stream_data_sender(
    MAX_OBJ = 2,
    MAX_PAYLOAD = 2,
    DROP_FAILED = true,
    CLOSE_NEEDS_COMPLETE = true,
  ).*
}

// expect: violation
module stream_data_sender_without_drop_failed {
  import stream_data_sender(
    MAX_OBJ = 2,
    MAX_PAYLOAD = 2,
    DROP_FAILED = false,
    CLOSE_NEEDS_COMPLETE = true,
  ).*
}

// expect: violation
module stream_data_sender_without_close_complete {
  import stream_data_sender(
    MAX_OBJ = 2,
    MAX_PAYLOAD = 2,
    DROP_FAILED = true,
    CLOSE_NEEDS_COMPLETE = false,
  ).*
}

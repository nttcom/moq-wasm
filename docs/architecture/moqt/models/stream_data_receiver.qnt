// A model of `StreamDataReceiver`, `SubgroupPartReceiver` and the
// `StreamDataReceiver::check` ledger path
// (crates/moqt/src/modules/moqt/data_plane/stream/stream_data_receiver.rs).
//
// `start(fixed, parts, ledgerPresent)` chooses a stream whose header is known
// before the first object (`fixed = true`, `reader.start()` is `Some`) or
// comes from the first object (`fixed = false`,
// `SubgroupId::FirstObjectIdDelta`), the caller's API (`parts = false` for
// `receive`, `parts = true` for `into_parts`), and whether `check_with`
// attached a ledger (`ledgerPresent`).
//
// - `receiveHeader`: with a fixed header, returns `Header` without reading a
//   stream frame.
// - `firstFrame`: with a first-object header, reads one frame; stores it in
//   `first_part` and returns `Header` in the same call. A stream that ends or
//   fails before a frame returns `Ok(None)` / `Err` with no header.
// - `deliverPeek`: hands the stored `first_part` to the caller after the
//   header. An inline/status `Object` is checked by immutable properties and
//   the ledger and returned. An `ObjectStart` checks immutable properties
//   immediately, records `arriving` (with the payload hasher) for the ledger,
//   and in whole-object `receive` stores the pending object and partial
//   payload on the receiver; its payload is streamed.
// - `receiveFrame`: decodes one object frame between objects. A complete
//   object is checked and returned; a start enters `inPayload`. In `receive`
//   (`parts = false`) the `ObjectStart` is internal and the next action is
//   still part of the same `receive` call; in `into_parts` (`parts = true`) it
//   is returned as `SubgroupPart::ObjectStart`.
// - `payloadChunk(k)`: decodes the next payload bytes. A non-final chunk is
//   returned as `Payload { last: false }` in `into_parts` and is internal to
//   `receive`. A cancelled `receive` future leaves the receiver in
//   `inPayload` (dropping it is not a transition); its next `receive` resumes
//   the pending object and continues with `payloadChunk`. On the final chunk,
//   `check` takes `arriving` and calls `ledger.check_hashed`; a conflict
//   returns `MalformedTrack` and the final part/object is not returned. On
//   success the object is complete.
// - `terminate(kind)`: stream FIN, reset/connection loss, or decode error.
//   FIN between objects returns `Ok(None)`; FIN inside a payload is a decode
//   error; any reset/error fails and stays failed. `receive_part` clears
//   `open` whenever the result is not `Ok(Some(part))` (None or an error),
//   and `Drop` drops `open` and the receiver.
// - `dropReceiver`: the caller drops the receiver while it is live.
//
// `hasLedger` is whether `check_with` attached an `ObjectLedger`. Rust's
// `self.ledger` is an `Option<Arc<ObjectLedger>>`: without it, `check`
// returns `Ok(received)` before touching `arriving`, so `arriving` is never
// set. With a ledger, a streamed object sets `arriving` at `ObjectStart`, the
// final chunk clears it before the ledger check, and a stream that terminates
// inside a payload does not run `check`, so `arriving` can remain set in
// `failed` (it is dropped when the receiver is dropped). `pending` and its
// partial payload exist in whole-object `receive` with or without a ledger,
// abstracted here by `inPayload`. The first error (decode, protocol, or
// malformed track) is sticky and moves the receiver to `failed`; later calls
// keep returning it. `open` is the `Option<OpenSubgroup>` counter guard (set
// by `count_in`); the model assumes it is set while the receiver is live, and
// releases it on termination or drop.
//
// Bounds: Object IDs 0..MAX_OBJ increase strictly, payload lengths 0..MAX_PAYLOAD
// and chunks 1..MAX_PAYLOAD. `immBad` stands for a failed immutable
// property check, `conflict` for a ledger conflict known at completion (only
// when a ledger is attached); the separate object_ledger model covers the
// conflict rule. Payload bytes are counted, not compared, and the
// immutable-properties/ledger implementations are abstracted to their
// observed pass/fail result. The decoder's FIN inside a header/object head is
// the same failure as FIN inside a payload.
//
// Independent oracle: `immBadIds` and `conflictIds` record attempts whose
// immutable-properties check failed (`immBad`) or whose ledger check
// conflicted (`conflict`, only when a ledger is attached) at decode time.
// `safety` asserts no delivered object shares an id with either set and no
// delivered `ObjectStart` shares an id with `immBadIds`.
//
// Switches:
// - CHECK_LEDGER (guard): `check` runs the attached ledger and reports a
//   conflict. Off, a conflicting duplicate is returned as if it were new.
// - REQUIRE_IMMUTABLE (guard): `check` runs `immutable_properties::check` on
//   objects. Off, an object with bad immutable properties is returned.
//
// Check (from docs/architecture/moqt/models, Java 21+):
//   npx -y @informalsystems/quint@0.34.0 typecheck stream_data_receiver.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main=stream_data_receiver_current stream_data_receiver.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main=stream_data_receiver_current --invariant=safety --max-samples=10000 --max-steps=20 --seed=1 stream_data_receiver.qnt
//   ./check.sh stream_data_receiver.qnt
module stream_data_receiver {
  const MAX_OBJ: int
  const MAX_PAYLOAD: int
  const CHECK_LEDGER: bool
  const REQUIRE_IMMUTABLE: bool

  var phase: str
  var fixed: bool
  var parts: bool
  var hasLedger: bool
  var prevSeen: int
  var open: bool
  var arriving: bool

  // Header peek (`first_part`) metadata.
  var pendingKind: str
  var pendingId: int
  var pendingLen: int
  var pendingImmBad: bool
  var pendingConflict: bool

  // Current streamed object metadata.
  var curId: int
  var payloadLen: int
  var payloadGot: int
  var curConflict: bool

  // Independent observations.
  var headersReturned: int
  var decodedIds: List[int]
  var streamedIds: List[int]
  var startsDelivered: List[int]
  var objectsDelivered: List[int]
  var chunksDecodedTotal: int
  var payloadPartsDelivered: int
  var immBadIds: Set[int]
  var conflictIds: Set[int]

  action init = all {
    phase' = "new",
    fixed' = false,
    parts' = false,
    hasLedger' = false,
    prevSeen' = -1,
    open' = false,
    arriving' = false,
    pendingKind' = "none",
    pendingId' = -1,
    pendingLen' = 0,
    pendingImmBad' = false,
    pendingConflict' = false,
    curId' = -1,
    payloadLen' = 0,
    payloadGot' = 0,
    curConflict' = false,
    headersReturned' = 0,
    decodedIds' = List(),
    streamedIds' = List(),
    startsDelivered' = List(),
    objectsDelivered' = List(),
    chunksDecodedTotal' = 0,
    payloadPartsDelivered' = 0,
    immBadIds' = Set(),
    conflictIds' = Set(),
  }

  pure def strictlyIncreasing(xs: List[int]): bool =
    xs.indices().forall(i => i + 1 < xs.length() implies xs[i] < xs[i + 1])

  pure def isPrefixOf(xs: List[int], ys: List[int]): bool =
    xs.length() <= ys.length() and xs.indices().forall(i => xs[i] == ys[i])

  pure def isSubsetList(xs: List[int], ys: List[int]): bool =
    xs.indices().forall(i => ys.indices().exists(j => ys[j] == xs[i]))

  pure def active(p: str): bool =
    p == "await" or p == "peek" or p == "between" or p == "inPayload"

  action start(headerFixed: bool, useParts: bool, ledgerPresent: bool): bool = all {
    phase == "new",
    phase' = "await",
    fixed' = headerFixed,
    parts' = useParts,
    hasLedger' = ledgerPresent,
    prevSeen' = -1,
    open' = true,
    arriving' = false,
    pendingKind' = "none",
    pendingId' = -1,
    pendingLen' = 0,
    pendingImmBad' = false,
    pendingConflict' = false,
    curId' = -1,
    payloadLen' = 0,
    payloadGot' = 0,
    curConflict' = false,
    headersReturned' = 0,
    decodedIds' = List(),
    streamedIds' = List(),
    startsDelivered' = List(),
    objectsDelivered' = List(),
    chunksDecodedTotal' = 0,
    payloadPartsDelivered' = 0,
    immBadIds' = Set(),
    conflictIds' = Set(),
  }

  action receiveHeader: bool = all {
    phase == "await", fixed,
    phase' = "between",
    fixed' = fixed, parts' = parts, hasLedger' = hasLedger,
    prevSeen' = prevSeen, open' = open,
    arriving' = arriving,
    pendingKind' = pendingKind, pendingId' = pendingId, pendingLen' = pendingLen,
    pendingImmBad' = pendingImmBad, pendingConflict' = pendingConflict,
    curId' = curId, payloadLen' = payloadLen, payloadGot' = payloadGot,
    curConflict' = curConflict,
    headersReturned' = headersReturned + 1,
    decodedIds' = decodedIds, streamedIds' = streamedIds,
    startsDelivered' = startsDelivered, objectsDelivered' = objectsDelivered,
    chunksDecodedTotal' = chunksDecodedTotal,
    payloadPartsDelivered' = payloadPartsDelivered,
    immBadIds' = immBadIds, conflictIds' = conflictIds,
  }

  action firstFrame(id: int, len: int, startFrame: bool, immBad: bool, conflict: bool): bool = all {
    phase == "await", not(fixed), id > prevSeen,
    (not(startFrame) or len > 0),
    phase' = "peek",
    fixed' = fixed, parts' = parts, hasLedger' = hasLedger,
    prevSeen' = id, open' = open,
    arriving' = arriving,
    pendingKind' = if (startFrame) "start" else "object",
    pendingId' = id, pendingLen' = len,
    pendingImmBad' = immBad, pendingConflict' = conflict,
    curId' = curId, payloadLen' = payloadLen, payloadGot' = payloadGot,
    curConflict' = curConflict,
    headersReturned' = headersReturned + 1,
    decodedIds' = decodedIds.append(id),
    streamedIds' = if (startFrame) streamedIds.append(id) else streamedIds,
    startsDelivered' = startsDelivered, objectsDelivered' = objectsDelivered,
    chunksDecodedTotal' = chunksDecodedTotal,
    payloadPartsDelivered' = payloadPartsDelivered,
    immBadIds' = if (immBad) immBadIds.union(Set(id)) else immBadIds,
    conflictIds' = if (hasLedger and conflict) conflictIds.union(Set(id)) else conflictIds,
  }

  action deliverPeek: bool = {
    val ledgerConflict = hasLedger and pendingConflict
    val inlineFails = pendingKind == "object" and
      ((pendingImmBad and REQUIRE_IMMUTABLE) or
        (ledgerConflict and CHECK_LEDGER))
    val startFails = pendingKind == "start" and pendingImmBad and REQUIRE_IMMUTABLE
    val fails = inlineFails or startFails
    val nextPhase = if (fails) "failed" else if (pendingKind == "object") "between" else "inPayload"
    all {
      phase == "peek",
      phase' = nextPhase,
      fixed' = fixed, parts' = parts, hasLedger' = hasLedger, prevSeen' = prevSeen,
      open' = (open and (nextPhase == "between" or nextPhase == "inPayload")),
      arriving' = (nextPhase == "inPayload" and hasLedger),
      pendingKind' = pendingKind, pendingId' = pendingId, pendingLen' = pendingLen,
      pendingImmBad' = pendingImmBad, pendingConflict' = pendingConflict,
      curId' = if (nextPhase == "inPayload") pendingId else curId,
      payloadLen' = if (nextPhase == "inPayload") pendingLen else payloadLen,
      payloadGot' = if (nextPhase == "inPayload") 0 else payloadGot,
      curConflict' = if (nextPhase == "inPayload") pendingConflict else curConflict,
      headersReturned' = headersReturned,
      decodedIds' = decodedIds, streamedIds' = streamedIds,
      startsDelivered' = if (nextPhase == "inPayload" and parts)
        startsDelivered.append(pendingId) else startsDelivered,
      objectsDelivered' = if (nextPhase == "between")
        objectsDelivered.append(pendingId) else objectsDelivered,
      chunksDecodedTotal' = chunksDecodedTotal,
      payloadPartsDelivered' = payloadPartsDelivered,
      immBadIds' = immBadIds, conflictIds' = conflictIds,
    }
  }

  action receiveFrame(id: int, len: int, startFrame: bool, immBad: bool, conflict: bool): bool = {
    val immFails = immBad and REQUIRE_IMMUTABLE
    val ledgerConflict = hasLedger and conflict
    val inlineFails = immFails or (ledgerConflict and CHECK_LEDGER)
    all {
      phase == "between", id > prevSeen,
      (not(startFrame) or len > 0),
      if (startFrame) all {
        phase' = if (immFails) "failed" else "inPayload",
        fixed' = fixed, parts' = parts, hasLedger' = hasLedger, prevSeen' = id,
        open' = (open and not(immFails)),
        arriving' = (not(immFails) and hasLedger),
        pendingKind' = pendingKind, pendingId' = pendingId, pendingLen' = pendingLen,
        pendingImmBad' = pendingImmBad, pendingConflict' = pendingConflict,
        curId' = id, payloadLen' = len, payloadGot' = 0, curConflict' = conflict,
        headersReturned' = headersReturned,
        decodedIds' = decodedIds.append(id),
        streamedIds' = streamedIds.append(id),
        startsDelivered' = if (parts and not(immFails))
          startsDelivered.append(id) else startsDelivered,
        objectsDelivered' = objectsDelivered,
        chunksDecodedTotal' = chunksDecodedTotal,
        payloadPartsDelivered' = payloadPartsDelivered,
        immBadIds' = if (immBad) immBadIds.union(Set(id)) else immBadIds,
        conflictIds' = if (hasLedger and conflict) conflictIds.union(Set(id)) else conflictIds,
      } else all {
        phase' = if (inlineFails) "failed" else "between",
        fixed' = fixed, parts' = parts, hasLedger' = hasLedger, prevSeen' = id,
        open' = (open and not(inlineFails)),
        arriving' = arriving,
        pendingKind' = pendingKind, pendingId' = pendingId, pendingLen' = pendingLen,
        pendingImmBad' = pendingImmBad, pendingConflict' = pendingConflict,
        curId' = curId, payloadLen' = payloadLen, payloadGot' = payloadGot,
        curConflict' = curConflict,
        headersReturned' = headersReturned,
        decodedIds' = decodedIds.append(id),
        streamedIds' = streamedIds,
        startsDelivered' = startsDelivered,
        objectsDelivered' = if (inlineFails)
          objectsDelivered else objectsDelivered.append(id),
        chunksDecodedTotal' = chunksDecodedTotal,
        payloadPartsDelivered' = payloadPartsDelivered,
        immBadIds' = if (immBad) immBadIds.union(Set(id)) else immBadIds,
        conflictIds' = if (hasLedger and conflict) conflictIds.union(Set(id)) else conflictIds,
      },
    }
  }

  action payloadChunk(k: int): bool = {
    val ledgerConflict = hasLedger and curConflict
    all {
      phase == "inPayload",
      k > 0,
      k <= payloadLen - payloadGot,
      chunksDecodedTotal' = chunksDecodedTotal + 1,
      prevSeen' = prevSeen, fixed' = fixed, parts' = parts,
      hasLedger' = hasLedger,
      pendingKind' = pendingKind, pendingId' = pendingId, pendingLen' = pendingLen,
      pendingImmBad' = pendingImmBad, pendingConflict' = pendingConflict,
      headersReturned' = headersReturned, decodedIds' = decodedIds,
      streamedIds' = streamedIds, startsDelivered' = startsDelivered,
      if (payloadGot + k == payloadLen) all {
        arriving' = false,
        if (ledgerConflict and CHECK_LEDGER) all {
          phase' = "failed",
          open' = false,
          curId' = curId, payloadLen' = payloadLen, payloadGot' = payloadGot + k,
          curConflict' = curConflict,
          objectsDelivered' = objectsDelivered,
          payloadPartsDelivered' = payloadPartsDelivered,
          immBadIds' = immBadIds, conflictIds' = conflictIds,
        } else all {
          phase' = "between",
          open' = open,
          curId' = -1, payloadLen' = 0, payloadGot' = 0, curConflict' = false,
          objectsDelivered' = objectsDelivered.append(curId),
          payloadPartsDelivered' = if (parts)
            payloadPartsDelivered + 1 else payloadPartsDelivered,
          immBadIds' = immBadIds, conflictIds' = conflictIds,
        },
      } else all {
        phase' = "inPayload",
        open' = open,
        arriving' = hasLedger,
        curId' = curId, payloadLen' = payloadLen, payloadGot' = payloadGot + k,
        curConflict' = curConflict,
        objectsDelivered' = objectsDelivered,
        payloadPartsDelivered' = if (parts)
          payloadPartsDelivered + 1 else payloadPartsDelivered,
        immBadIds' = immBadIds, conflictIds' = conflictIds,
      },
    }
  }

  action terminate(kind: str): bool = all {
    Set("fin", "reset", "error").contains(kind),
    (phase == "between" or phase == "inPayload" or (phase == "await" and not(fixed))),
    phase' = if ((kind == "fin" and phase == "between") or
      (kind == "fin" and phase == "await")) "ended" else "failed",
    fixed' = fixed, parts' = parts, hasLedger' = hasLedger, prevSeen' = prevSeen,
    open' = false,
    arriving' = arriving,
    pendingKind' = pendingKind, pendingId' = pendingId, pendingLen' = pendingLen,
    pendingImmBad' = pendingImmBad, pendingConflict' = pendingConflict,
    curId' = curId, payloadLen' = payloadLen,
    payloadGot' = if (phase == "between" or phase == "await") 0 else payloadGot,
    curConflict' = curConflict,
    headersReturned' = headersReturned,
    decodedIds' = decodedIds, streamedIds' = streamedIds,
    startsDelivered' = startsDelivered, objectsDelivered' = objectsDelivered,
    chunksDecodedTotal' = chunksDecodedTotal,
    payloadPartsDelivered' = payloadPartsDelivered,
    immBadIds' = immBadIds, conflictIds' = conflictIds,
  }

  action dropReceiver: bool = all {
    active(phase),
    phase' = "dropped",
    fixed' = fixed, parts' = parts, hasLedger' = hasLedger, prevSeen' = prevSeen,
    open' = false, arriving' = false,
    pendingKind' = pendingKind, pendingId' = pendingId, pendingLen' = pendingLen,
    pendingImmBad' = pendingImmBad, pendingConflict' = pendingConflict,
    curId' = -1, payloadLen' = 0, payloadGot' = 0,
    curConflict' = false,
    headersReturned' = headersReturned,
    decodedIds' = decodedIds, streamedIds' = streamedIds,
    startsDelivered' = startsDelivered, objectsDelivered' = objectsDelivered,
    chunksDecodedTotal' = chunksDecodedTotal,
    payloadPartsDelivered' = payloadPartsDelivered,
    immBadIds' = immBadIds, conflictIds' = conflictIds,
  }

  action stutter: bool = all {
    phase != "new" and not(active(phase)),
    phase' = phase, fixed' = fixed, parts' = parts, hasLedger' = hasLedger,
    prevSeen' = prevSeen,
    open' = open, arriving' = arriving,
    pendingKind' = pendingKind, pendingId' = pendingId, pendingLen' = pendingLen,
    pendingImmBad' = pendingImmBad, pendingConflict' = pendingConflict,
    curId' = curId, payloadLen' = payloadLen, payloadGot' = payloadGot,
    curConflict' = curConflict,
    headersReturned' = headersReturned,
    decodedIds' = decodedIds, streamedIds' = streamedIds,
    startsDelivered' = startsDelivered, objectsDelivered' = objectsDelivered,
    chunksDecodedTotal' = chunksDecodedTotal,
    payloadPartsDelivered' = payloadPartsDelivered,
    immBadIds' = immBadIds, conflictIds' = conflictIds,
  }

  action step = any {
    nondet headerFixed = Set(false, true).oneOf()
    nondet useParts = Set(false, true).oneOf()
    nondet ledgerPresent = Set(false, true).oneOf()
    start(headerFixed, useParts, ledgerPresent),
    receiveHeader,
    nondet id = 0.to(MAX_OBJ).oneOf()
    nondet len = 0.to(MAX_PAYLOAD).oneOf()
    nondet startFrame = Set(false, true).oneOf()
    nondet immBad = Set(false, true).oneOf()
    nondet conflict = Set(false, true).oneOf()
    firstFrame(id, len, startFrame, immBad, conflict),
    deliverPeek,
    nondet id = 0.to(MAX_OBJ).oneOf()
    nondet len = 0.to(MAX_PAYLOAD).oneOf()
    nondet startFrame = Set(false, true).oneOf()
    nondet immBad = Set(false, true).oneOf()
    nondet conflict = Set(false, true).oneOf()
    receiveFrame(id, len, startFrame, immBad, conflict),
    nondet k = 1.to(MAX_PAYLOAD).oneOf()
    payloadChunk(k),
    nondet kind = Set("fin", "reset", "error").oneOf()
    terminate(kind),
    dropReceiver,
    stutter,
  }

  action firstFrameStep = any {
    nondet id = 0.to(MAX_OBJ).oneOf()
    nondet len = 0.to(MAX_PAYLOAD).oneOf()
    nondet startFrame = Set(false, true).oneOf()
    nondet immBad = Set(false, true).oneOf()
    nondet conflict = Set(false, true).oneOf()
    firstFrame(id, len, startFrame, immBad, conflict),
  }

  action receiveFrameStep = any {
    nondet id = 0.to(MAX_OBJ).oneOf()
    nondet len = 0.to(MAX_PAYLOAD).oneOf()
    nondet startFrame = Set(false, true).oneOf()
    nondet immBad = Set(false, true).oneOf()
    nondet conflict = Set(false, true).oneOf()
    receiveFrame(id, len, startFrame, immBad, conflict),
  }

  action payloadChunkStep = any {
    nondet k = 1.to(MAX_PAYLOAD).oneOf()
    payloadChunk(k),
  }

  // `step` for the model-based test: the payload path is common and ending
  // the receiver is rare, or most random traces stop before delivering an
  // object. `stutter` is left out so a finished trace ends instead of
  // repeating no-op steps.
  action traceStep = any {
    nondet headerFixed = Set(false, true).oneOf()
    nondet useParts = Set(false, true).oneOf()
    nondet ledgerPresent = Set(false, true).oneOf()
    start(headerFixed, useParts, ledgerPresent),
    receiveHeader, receiveHeader, receiveHeader, receiveHeader,
    receiveHeader, receiveHeader, receiveHeader, receiveHeader,
    receiveHeader, receiveHeader, receiveHeader, receiveHeader,
    receiveHeader, receiveHeader, receiveHeader, receiveHeader,
    receiveHeader, receiveHeader, receiveHeader, receiveHeader,
    firstFrameStep, firstFrameStep, firstFrameStep, firstFrameStep,
    firstFrameStep, firstFrameStep, firstFrameStep, firstFrameStep,
    firstFrameStep, firstFrameStep, firstFrameStep, firstFrameStep,
    firstFrameStep, firstFrameStep, firstFrameStep, firstFrameStep,
    firstFrameStep, firstFrameStep, firstFrameStep, firstFrameStep,
    deliverPeek, deliverPeek, deliverPeek, deliverPeek,
    deliverPeek, deliverPeek, deliverPeek, deliverPeek,
    deliverPeek, deliverPeek, deliverPeek, deliverPeek,
    deliverPeek, deliverPeek, deliverPeek, deliverPeek,
    deliverPeek, deliverPeek, deliverPeek, deliverPeek,
    receiveFrameStep, receiveFrameStep, receiveFrameStep, receiveFrameStep,
    receiveFrameStep, receiveFrameStep, receiveFrameStep, receiveFrameStep,
    receiveFrameStep, receiveFrameStep, receiveFrameStep, receiveFrameStep,
    receiveFrameStep, receiveFrameStep, receiveFrameStep, receiveFrameStep,
    receiveFrameStep, receiveFrameStep, receiveFrameStep, receiveFrameStep,
    payloadChunkStep, payloadChunkStep, payloadChunkStep, payloadChunkStep,
    payloadChunkStep, payloadChunkStep, payloadChunkStep, payloadChunkStep,
    payloadChunkStep, payloadChunkStep, payloadChunkStep, payloadChunkStep,
    payloadChunkStep, payloadChunkStep, payloadChunkStep, payloadChunkStep,
    payloadChunkStep, payloadChunkStep, payloadChunkStep, payloadChunkStep,
    nondet kind = Set("fin", "reset", "error").oneOf()
    terminate(kind),
    dropReceiver,
  }

  val lifecycle: bool = and {
    Set("new", "await", "peek", "between", "inPayload", "ended", "failed", "dropped").contains(phase),
    open == active(phase),
    arriving implies (hasLedger and (phase == "inPayload" or phase == "failed")),
    phase == "inPayload" implies (arriving == hasLedger),
    headersReturned <= 1,
    Set("peek", "between", "inPayload").contains(phase) implies headersReturned == 1,
    (phase == "new" or phase == "await") implies headersReturned == 0,
  }

  val deliveryOrder: bool = and {
    strictlyIncreasing(decodedIds),
    strictlyIncreasing(streamedIds),
    strictlyIncreasing(objectsDelivered),
    strictlyIncreasing(startsDelivered),
    isSubsetList(streamedIds, decodedIds),
    isPrefixOf(objectsDelivered, decodedIds),
    isPrefixOf(startsDelivered, streamedIds),
    not(parts) implies (startsDelivered == List() and payloadPartsDelivered == 0),
    payloadPartsDelivered >= 0 and payloadPartsDelivered <= chunksDecodedTotal,
    parts implies payloadPartsDelivered + 1 >= chunksDecodedTotal,
    decodedIds.length() <= MAX_OBJ + 1,
  }

  val payloadState: bool = and {
    phase == "inPayload" implies
      (payloadLen > 0 and payloadLen <= MAX_PAYLOAD and
       0 <= payloadGot and payloadGot < payloadLen and curId >= 0 and curId <= prevSeen),
    payloadGot >= 0 and payloadGot <= payloadLen,
    payloadLen >= 0 and payloadLen <= MAX_PAYLOAD,
    Set("new", "await", "peek", "between", "ended", "dropped").contains(phase) implies
      (payloadLen == 0 and payloadGot == 0),
    phase == "new" implies prevSeen == -1 and open == false and headersReturned == 0,
  }

  val noBadDelivery: bool = and {
    objectsDelivered.indices().forall(i =>
      not(immBadIds.contains(objectsDelivered[i])) and
      not(conflictIds.contains(objectsDelivered[i]))),
    startsDelivered.indices().forall(i =>
      not(immBadIds.contains(startsDelivered[i]))),
  }

  val safety: bool = lifecycle and deliveryOrder and payloadState and noBadDelivery

  // Complete object inline (status or payload present with the head).
  run inlineObjectTest = init
    .then(start(true, false, true))
    .expect(phase == "await" and open and not(arriving) and safety)
    .then(receiveHeader)
    .expect(phase == "between" and headersReturned == 1 and safety)
    .then(receiveFrame(0, 2, false, false, false))
    .expect(phase == "between" and objectsDelivered == List(0) and safety)
    .then(terminate("fin"))
    .expect(phase == "ended" and not(open) and objectsDelivered == List(0) and safety)

  // Header from the first object, then a streamed object observed as
  // ObjectStart, one non-final chunk, and the final chunk.
  run partsTest = init
    .then(start(false, true, true))
    .expect(phase == "await" and not(fixed) and parts and safety)
    .then(firstFrame(1, 2, true, false, false))
    .expect(phase == "peek" and headersReturned == 1 and
            pendingKind == "start" and decodedIds == List(1) and safety)
    .then(deliverPeek)
    .expect(phase == "inPayload" and arriving and startsDelivered == List(1) and
            payloadGot == 0 and payloadLen == 2 and safety)
    .then(payloadChunk(1))
    .expect(phase == "inPayload" and payloadGot == 1 and
            payloadPartsDelivered == 1 and objectsDelivered == List() and safety)
    .then(payloadChunk(1))
    .expect(phase == "between" and not(arriving) and
            objectsDelivered == List(1) and payloadPartsDelivered == 2 and safety)
    .then(terminate("fin"))
    .expect(phase == "ended" and safety)

  // Whole-object `receive`: no part is visible until the payload is complete.
  run wholePayloadTest = init
    .then(start(true, false, true))
    .then(receiveHeader)
    .then(receiveFrame(0, 2, true, false, false))
    .expect(phase == "inPayload" and arriving and startsDelivered == List() and safety)
    .then(payloadChunk(1))
    .expect(phase == "inPayload" and payloadGot == 1 and objectsDelivered == List() and safety)
    .then(payloadChunk(1))
    .expect(phase == "between" and objectsDelivered == List(0) and
            payloadPartsDelivered == 0 and safety)

  // A conflicting duplicate is detected only on the final payload chunk; the
  // final part and object are not delivered and the open guard is released.
  run conflictAtLastChunkTest = init
    .then(start(false, true, true))
    .then(firstFrame(0, 2, true, false, true))
    .then(deliverPeek)
    .expect(phase == "inPayload" and startsDelivered == List(0) and
            arriving and open and safety)
    .then(payloadChunk(1))
    .expect(phase == "inPayload" and payloadPartsDelivered == 1 and
            objectsDelivered == List() and safety)
    .then(payloadChunk(1))
    .expect(phase == "failed" and not(open) and not(arriving) and
            objectsDelivered == List() and payloadPartsDelivered == 1 and safety)

  // FIN inside a payload fails and never returns the partial object.
  run finInsidePayloadTest = init
    .then(start(true, true, true))
    .then(receiveHeader)
    .then(receiveFrame(0, 2, true, false, false))
    .expect(phase == "inPayload" and startsDelivered == List(0) and safety)
    .then(payloadChunk(1))
    .then(terminate("fin"))
    .expect(phase == "failed" and not(open) and arriving and payloadGot == 1 and
            objectsDelivered == List() and safety)

  // A first-object header stream that finishes empty returns no header.
  run emptyFirstObjectTest = init
    .then(start(false, true, true))
    .then(terminate("fin"))
    .expect(phase == "ended" and headersReturned == 0 and not(open) and safety)

  // Without a ledger, `arriving` is never set and a conflicting copy is
  // delivered as new.
  run noLedgerTest = init
    .then(start(false, true, false))
    .then(firstFrame(0, 2, true, false, true))
    .then(deliverPeek)
    .expect(phase == "inPayload" and not(arriving) and startsDelivered == List(0) and safety)
    .then(payloadChunk(1))
    .expect(phase == "inPayload" and not(arriving) and safety)
    .then(payloadChunk(1))
    .expect(phase == "between" and objectsDelivered == List(0) and
            payloadPartsDelivered == 2 and safety)

  // Bad immutable properties fail at ObjectStart, before any payload part.
  run immutableStartTest = init
    .then(start(false, true, true))
    .then(firstFrame(0, 2, true, true, false))
    .then(deliverPeek)
    .expect(phase == "failed" and not(open) and not(arriving) and
            startsDelivered == List() and safety)
}

// expect: ok
// mbt: modules::moqt::data_plane::stream::stream_data_receiver::model_based_tests::the_code_follows_every_trace_of_the_model --step traceStep
module stream_data_receiver_current {
  import stream_data_receiver(
    MAX_OBJ = 2,
    MAX_PAYLOAD = 2,
    CHECK_LEDGER = true,
    REQUIRE_IMMUTABLE = true,
  ).*
}

// expect: violation
module stream_data_receiver_without_ledger {
  import stream_data_receiver(
    MAX_OBJ = 2,
    MAX_PAYLOAD = 2,
    CHECK_LEDGER = false,
    REQUIRE_IMMUTABLE = true,
  ).*
}

// expect: violation
module stream_data_receiver_without_immutable {
  import stream_data_receiver(
    MAX_OBJ = 2,
    MAX_PAYLOAD = 2,
    CHECK_LEDGER = true,
    REQUIRE_IMMUTABLE = false,
  ).*
}

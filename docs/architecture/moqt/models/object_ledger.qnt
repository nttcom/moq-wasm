// A model of `ObjectLedger` duplicate checking
// (crates/moqt/src/modules/moqt/data_plane/object_ledger.rs).
//
// `check(copy)` is `ObjectLedger::check`: `copy` stands for one decoded object
// at one fixed Location. Extension headers are named by `ext` and the Object
// Status by `status`; the ledger ignores both. `payload` is a payload-hash
// stand-in (equal means the same hash; a hash collision between different
// payloads is out of scope).
//
// The recorded entry follows `Recorded::new`, `conflicts_with`,
// `forwarding_conflicts_with` and `check_hashed`: an absent entry records the
// copy; an occupied entry conflicts on forwarding preference/subgroup,
// priority or payload, and never changes.
//
// `log` is an independent ghost of every check's copy and decision (bounded
// to MAX_CHECKS). The safety oracle recomputes each decision from the copies
// alone: a copy is accepted iff it does not conflict with any earlier accepted
// copy. It does not inspect the recorded entry's update rule.
//
// Switches:
// - CHECK_CONFLICT (guard): `check_hashed` rejects conflicting entries. Off,
//   every copy is accepted and appended to the ghost log.
//
// Bounds: one location, seven copies in the checked alphabet, at most
// MAX_CHECKS = 3 checks. Deterministic run tests call named copies outside the
// step alphabet for extension headers. Other locations are separate map keys
// with the same independent rule and are not part of the bounded search.
//
// Check (from docs/architecture/moqt/models, Java 21+):
//   npx -y @informalsystems/quint@0.34.0 typecheck object_ledger.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main=object_ledger_current object_ledger.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main=object_ledger_current --invariant=safety --max-samples=10000 --max-steps=20 --seed=1 object_ledger.qnt
//   npx -y @informalsystems/quint@0.34.0 verify --backend=tlc --main=object_ledger_current --invariant=safety object_ledger.qnt
module object_ledger {
  const MAX_CHECKS: int
  const CHECK_CONFLICT: bool

  type Copy = {
    forwarding: str,
    subgroup: int,
    priority: int,
    status: str,
    payload: int,
    ext: int,
  }

  type RecordedEntry = {
    subgroup: int,
    datagram: bool,
    priority: int,
    payload: int,
  }

  type Entry = Absent | Present(RecordedEntry)

  type CheckEntry = { copy: Copy, accepted: bool }

  pure def makeCopy(
    forwarding: str,
    subgroup: int,
    priority: int,
    status: str,
    payload: int,
    ext: int,
  ): Copy = {
    forwarding: forwarding, subgroup: subgroup,
    priority: priority, status: status, payload: payload, ext: ext,
  }

  pure val base = makeCopy("subgroup", 0, 7, "normal", 0, 0)
  pure val baseExt = makeCopy("subgroup", 0, 7, "normal", 0, 1)
  pure val payloadOther = makeCopy("subgroup", 0, 7, "normal", 1, 0)
  pure val priorityOther = makeCopy("subgroup", 0, 8, "normal", 0, 0)
  pure val subgroupOther = makeCopy("subgroup", 1, 7, "normal", 0, 0)
  pure val datagramCopy = makeCopy("datagram", 0, 7, "normal", 0, 0)
  pure val eogCopy = makeCopy("subgroup", 0, 7, "eog", 0, 0)
  pure val eotCopy = makeCopy("subgroup", 0, 7, "eot", 0, 0)

  // Seven-copy alphabet for the bounded TLC search.
  pure val alphabet = List(
    base, payloadOther, priorityOther, subgroupOther,
    datagramCopy, eogCopy, eotCopy,
  )

  var entry: Entry
  var log: List[CheckEntry]

  action init = all {
    entry' = Absent,
    log' = List(),
  }

  pure def newRecorded(copy: Copy): RecordedEntry = {
    subgroup: copy.subgroup,
    datagram: copy.forwarding == "datagram",
    priority: copy.priority,
    payload: copy.payload,
  }

  pure def forwardingConflict(old: RecordedEntry, received: RecordedEntry): bool =
    if (old.datagram or received.datagram) old.datagram != received.datagram
    else old.subgroup != received.subgroup

  pure def actualConflicts(old: RecordedEntry, copy: Copy): bool = {
    val received = newRecorded(copy)
    CHECK_CONFLICT and
      (forwardingConflict(old, received) or old.priority != received.priority
        or old.payload != received.payload)
  }

  // A datagram has no Subgroup ID, so two datagrams compare none.
  pure def oracleConflicts(a: Copy, b: Copy): bool =
    a.forwarding != b.forwarding
      or (a.forwarding == "subgroup" and a.subgroup != b.subgroup)
      or a.priority != b.priority
      or a.payload != b.payload

  pure def acceptedCount(log: List[CheckEntry]): int =
    log.indices().fold(0, (acc, i) => if (log[i].accepted) acc + 1 else acc)

  action check(copy: Copy): bool = {
    val conflict = match entry {
      | Absent => false
      | Present(r) => actualConflicts(r, copy)
    }
    val accepted = not(conflict)
    val nextEntry = match entry {
      | Absent => Present(newRecorded(copy))
      | Present(r) => Present(r)
    }
    all {
      log.length() < MAX_CHECKS,
      entry' = nextEntry,
      log' = log.append({ copy: copy, accepted: accepted }),
    }
  }

  action stutter: bool = all {
    entry' = entry,
    log' = log,
  }

  action step = any {
    nondet i = 0.to(6).oneOf()
    check(alphabet[i]),
    stutter,
  }

  // `step` for the model-based test: `stutter` reaches the MAX_CHECKS bound
  // without checking anything once the log is full, so most random traces
  // would be stutters. Leave it out so a trace ends after the checks it can take.
  action traceStep = {
    nondet i = 0.to(6).oneOf()
    check(alphabet[i])
  }

  pure def decisionMismatch(log: List[CheckEntry], i: int): bool =
    log[i].accepted !=
      log.indices().forall(j =>
        (j < i and log[j].accepted) implies
          not(oracleConflicts(log[j].copy, log[i].copy)))

  val decisionsMatchOracle: bool =
    log.indices().forall(i => not(decisionMismatch(log, i)))

  val acceptedPairwiseCompatible: bool =
    log.indices().forall(i =>
      log.indices().forall(j =>
        (i < j and log[i].accepted and log[j].accepted) implies
          not(oracleConflicts(log[i].copy, log[j].copy))))

  val entryPresence: bool = match entry {
    | Absent => acceptedCount(log) == 0
    | Present(_) => acceptedCount(log) > 0
  }

  val safety: bool = and {
    decisionsMatchOracle,
    acceptedPairwiseCompatible,
    entryPresence,
    log.length() <= MAX_CHECKS,
  }

  // Identical and extension-only duplicates are accepted and leave one entry.
  run identicalTest = init
    .then(check(base))
    .then(check(base))
    .expect(log.length() == 2 and log[0].accepted and log[1].accepted and safety)
    .then(check(baseExt))
    .expect(log.length() == 3 and log[2].accepted and safety)

  // A conflicting payload is rejected and does not replace the entry.
  run payloadConflictTest = init
    .then(check(base))
    .then(check(payloadOther))
    .expect(log.length() == 2 and log[0].accepted and not(log[1].accepted) and safety)

  // A conflicting priority is rejected and does not replace the entry.
  run priorityConflictTest = init
    .then(check(base))
    .then(check(priorityOther))
    .expect(log.length() == 2 and log[0].accepted and not(log[1].accepted) and safety)

  // A duplicate's status is not compared.
  run statusAcceptedTest = init
    .then(check(eogCopy))
    .then(check(eotCopy))
    .expect(log.length() == 2 and log[0].accepted and log[1].accepted and safety)

  // A subgroup copy of a datagram conflicts.
  run datagramInSubgroupConflictTest = init
    .then(check(datagramCopy))
    .then(check(base))
    .expect(log[0].accepted and not(log[1].accepted) and safety)
}

// expect: ok
// mbt: modules::moqt::data_plane::object_ledger::model_based_tests::the_code_follows_every_trace_of_the_model --step traceStep
module object_ledger_current {
  import object_ledger(
    MAX_CHECKS = 3,
    CHECK_CONFLICT = true,
  ).*
}

// expect: violation
module object_ledger_without_check_conflict {
  import object_ledger(
    MAX_CHECKS = 3,
    CHECK_CONFLICT = false,
  ).*
}

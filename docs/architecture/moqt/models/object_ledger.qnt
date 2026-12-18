// A model of `ObjectLedger` duplicate checking
// (crates/moqt/src/modules/moqt/data_plane/object_ledger.rs).
//
// `setUp(version)` picks draft-14 (duplicate status is compared) or draft-18
// (status is not compared). `check(copy)` is `ObjectLedger::check`: `copy`
// stands for one decoded object at one fixed Location and Object ID 0. Its
// `source` is `sub` (subscription) or `fetch`; extension headers are named by
// `ext` and ignored by the ledger. A draft-14 `fetch` copy is inferred from
// its Subgroup ID being the Object ID (whereas draft-18 FETCH carries the
// forwarding preference). `payload` is a payload-hash stand-in (equal means
// the same 51-bit hash; a hash collision between different payloads is out of
// scope).
//
// The recorded entry follows `Recorded::new`, `conflicts_with`,
// `forwarding_conflicts_with` and `check_hashed`: an absent entry records the
// copy; an occupied entry conflicts on forwarding preference/subgroup,
// priority, or (unless one side is `DoesNotExist`) payload plus (draft-14
// only) status. A rejected copy changes nothing. An accepted copy updates
// the forwarding preference/subgroup (an inferred copy keeps the old
// forwarding), and replaces the whole entry only when the old status is
// `missing`; otherwise priority, status and payload stay the old ones.
//
// `log` is an independent ghost of every check's copy and decision (bounded
// to MAX_CHECKS). The safety oracle recomputes each decision from the copies
// alone: a copy is accepted iff it does not conflict with any earlier accepted
// copy. It does not inspect the recorded entry's update rule.
//
// Switches:
// - KEEP_INFERRED_FORWARDING (guard): an inferred copy keeps the recorded
//   forwarding instead of overwriting it. Off, the fetched inferred copy
//   overwrites a missing live datagram's preference, so a later subgroup copy
//   with the same properties is accepted instead of conflicting.
// - CHECK_CONFLICT (guard): `check_hashed` rejects conflicting entries. Off,
//   every copy is accepted and appended to the ghost log.
//
// Bounds: one location, nine copies in the checked alphabet, at most
// MAX_CHECKS = 3 checks. Deterministic run tests call named copies outside the
// step alphabet for extension headers and status comparisons. Other
// locations are separate map keys with the same independent rule and are not
// part of the bounded search.
//
// Check (from docs/architecture/moqt/models, Java 21+):
//   npx -y @informalsystems/quint@0.34.0 typecheck object_ledger.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main=object_ledger_current object_ledger.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main=object_ledger_current --invariant=safety --max-samples=10000 --max-steps=20 --seed=1 object_ledger.qnt
//   npx -y @informalsystems/quint@0.34.0 verify --backend=tlc --main=object_ledger_current --invariant=safety object_ledger.qnt
module object_ledger {
  const MAX_CHECKS: int
  const KEEP_INFERRED_FORWARDING: bool
  const CHECK_CONFLICT: bool

  type Copy = {
    source: str,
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
    inferred: bool,
    priority: int,
    status: str,
    payload: int,
  }

  type Entry = Absent | Present(RecordedEntry)

  type CheckEntry = { copy: Copy, accepted: bool }

  pure def makeCopy(
    source: str,
    forwarding: str,
    subgroup: int,
    priority: int,
    status: str,
    payload: int,
    ext: int,
  ): Copy = {
    source: source, forwarding: forwarding, subgroup: subgroup,
    priority: priority, status: status, payload: payload, ext: ext,
  }

  pure val base = makeCopy("sub", "subgroup", 0, 7, "normal", 0, 0)
  pure val baseExt = makeCopy("sub", "subgroup", 0, 7, "normal", 0, 1)
  pure val payloadOther = makeCopy("sub", "subgroup", 0, 7, "normal", 1, 0)
  pure val priorityOther = makeCopy("sub", "subgroup", 0, 8, "normal", 0, 0)
  pure val subgroupOther = makeCopy("sub", "subgroup", 1, 7, "normal", 0, 0)
  pure val datagramCopy = makeCopy("sub", "datagram", 0, 7, "normal", 0, 0)
  pure val missingDatagram = makeCopy("sub", "datagram", 0, 7, "missing", 0, 0)
  pure val missingSubgroup = makeCopy("sub", "subgroup", 0, 7, "missing", 0, 0)
  pure val missingPayload = makeCopy("sub", "subgroup", 0, 7, "missing", 1, 0)
  pure val fetched = makeCopy("fetch", "subgroup", 0, 7, "normal", 0, 0)
  pure val eogCopy = makeCopy("sub", "subgroup", 0, 7, "eog", 0, 0)
  pure val eotCopy = makeCopy("sub", "subgroup", 0, 7, "eot", 0, 0)

  // Nine-copy alphabet for the bounded TLC search: subgroup and datagram
  // missing copies, a non-normal status copy, and the other variants.
  pure val alphabet = List(
    base, payloadOther, priorityOther, subgroupOther,
    datagramCopy, missingDatagram, missingSubgroup, eogCopy, fetched,
  )

  var version: str
  var entry: Entry
  var log: List[CheckEntry]

  action init = all {
    version' = "unset",
    entry' = Absent,
    log' = List(),
  }

  pure def inferred(v: str, copy: Copy): bool =
    copy.source == "fetch" and v == "d14"

  pure def newRecorded(v: str, copy: Copy): RecordedEntry = {
    subgroup: copy.subgroup,
    datagram: copy.forwarding == "datagram",
    inferred: inferred(v, copy),
    priority: copy.priority,
    status: copy.status,
    payload: copy.payload,
  }

  pure def forwardingConflict(old: RecordedEntry, received: RecordedEntry): bool =
    if (old.datagram and received.datagram) false
    else if (old.datagram) not(received.inferred and received.subgroup == 0)
    else if (received.datagram) not(old.inferred and old.subgroup == 0)
    else old.subgroup != received.subgroup

  pure def actualConflicts(v: str, old: RecordedEntry, copy: Copy): bool = {
    val received = newRecorded(v, copy)
    if (not(CHECK_CONFLICT)) false
    else if (forwardingConflict(old, received) or old.priority != received.priority) true
    else if (old.status == "missing" or received.status == "missing") false
    else ((v == "d14") and old.status != received.status) or old.payload != received.payload
  }

  pure def updatePresent(v: str, old: RecordedEntry, copy: Copy): Entry = {
    val received = newRecorded(v, copy)
    val forwarding = if (received.inferred and KEEP_INFERRED_FORWARDING) old else received
    val replaced = if (old.status == "missing") received else old
    Present({
      subgroup: forwarding.subgroup,
      datagram: forwarding.datagram,
      inferred: forwarding.inferred,
      priority: replaced.priority,
      status: replaced.status,
      payload: replaced.payload,
    })
  }

  pure def updatedEntry(v: str, old: Entry, copy: Copy): Entry = match old {
    | Absent => Present(newRecorded(v, copy))
    | Present(r) => updatePresent(v, r, copy)
  }

  pure def oracleForwardingConflict(v: str, a: Copy, b: Copy): bool = {
    val aDatagram = a.forwarding == "datagram"
    val bDatagram = b.forwarding == "datagram"
    if (aDatagram and bDatagram) false
    else if (aDatagram) not(inferred(v, b) and b.subgroup == 0)
    else if (bDatagram) not(inferred(v, a) and a.subgroup == 0)
    else a.subgroup != b.subgroup
  }

  pure def oracleConflicts(v: str, a: Copy, b: Copy): bool =
    if (oracleForwardingConflict(v, a, b) or a.priority != b.priority) true
    else if (a.status == "missing" or b.status == "missing") false
    else ((v == "d14") and a.status != b.status) or a.payload != b.payload

  pure def acceptedCount(log: List[CheckEntry]): int =
    log.indices().fold(0, (acc, i) => if (log[i].accepted) acc + 1 else acc)

  action setUp(v: str): bool = all {
    version == "unset",
    Set("d14", "d18").contains(v),
    version' = v,
    entry' = entry,
    log' = log,
  }

  action check(copy: Copy): bool = {
    val conflict = match entry {
      | Absent => false
      | Present(r) => actualConflicts(version, r, copy)
    }
    val accepted = not(conflict)
    val nextEntry = if (accepted) updatedEntry(version, entry, copy) else entry
    all {
      version != "unset",
      log.length() < MAX_CHECKS,
      version' = version,
      entry' = nextEntry,
      log' = log.append({ copy: copy, accepted: accepted }),
    }
  }

  action stutter: bool = all {
    version' = version,
    entry' = entry,
    log' = log,
  }

  action step = any {
    nondet v = Set("d14", "d18").oneOf()
    setUp(v),
    nondet i = 0.to(8).oneOf()
    check(alphabet[i]),
    stutter,
  }

  // `step` for the model-based test: `stutter` reaches the MAX_CHECKS bound
  // without checking anything once the log is full, so most random traces
  // would be stutters. Leave it out so a trace ends after the checks it can take.
  action traceStep = any {
    nondet v = Set("d14", "d18").oneOf()
    setUp(v),
    nondet i = 0.to(8).oneOf()
    check(alphabet[i]),
  }

  pure def decisionMismatch(v: str, log: List[CheckEntry], i: int): bool =
    log[i].accepted !=
      log.indices().forall(j =>
        (j < i and log[j].accepted) implies
          not(oracleConflicts(v, log[j].copy, log[i].copy)))

  val decisionsMatchOracle: bool =
    version != "unset" implies
      log.indices().forall(i => not(decisionMismatch(version, log, i)))

  val acceptedPairwiseCompatible: bool =
    log.indices().forall(i =>
      log.indices().forall(j =>
        (i < j and log[i].accepted and log[j].accepted) implies
          not(oracleConflicts(version, log[i].copy, log[j].copy))))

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
    .then(setUp("d14"))
    .then(check(base))
    .then(check(base))
    .expect(log.length() == 2 and log[0].accepted and log[1].accepted and safety)
    .then(check(baseExt))
    .expect(log.length() == 3 and log[2].accepted and safety)

  // A conflicting payload is rejected and does not replace the entry.
  run payloadConflictTest = init
    .then(setUp("d18"))
    .then(check(base))
    .then(check(payloadOther))
    .expect(log.length() == 2 and log[0].accepted and not(log[1].accepted) and safety)

  // A conflicting priority is rejected and does not replace the entry.
  run priorityConflictTest = init
    .then(setUp("d18"))
    .then(check(base))
    .then(check(priorityOther))
    .expect(log.length() == 2 and log[0].accepted and not(log[1].accepted) and safety)

  // Draft-14 compares a duplicate status; draft-18 ignores it, and the old
  // status/payload stay recorded because the old entry is not missing.
  run draft14StatusConflictTest = init
    .then(setUp("d14"))
    .then(check(eogCopy))
    .then(check(eotCopy))
    .expect(log.length() == 2 and log[0].accepted and not(log[1].accepted) and safety)

  run draft18StatusAcceptedTest = init
    .then(setUp("d18"))
    .then(check(eogCopy))
    .then(check(eotCopy))
    .expect(log.length() == 2 and log[0].accepted and log[1].accepted and safety)

  // DoesNotExist ignores payload/status differences, and a later normal copy
  // with another payload still conflicts with the recorded normal object.
  run missingIgnoredTest = init
    .then(setUp("d14"))
    .then(check(base))
    .then(check(missingPayload))
    .expect(log[1].accepted and safety)
    .then(check(payloadOther))
    .expect(not(log[2].accepted) and safety)

  // A draft-14 FETCH copy is inferred from subgroup of the object id and
  // keeps a missing live datagram's preference.
  run draft14FetchedDatagramTest = init
    .then(setUp("d14"))
    .then(check(missingDatagram))
    .then(check(fetched))
    .expect(log[1].accepted and safety)
    .then(check(base))
    .expect(not(log[2].accepted) and safety)

  // A draft-18 FETCH copy carries its own preference, so a subgroup copy of
  // the live datagram conflicts.
  run draft18FetchedDatagramConflictTest = init
    .then(setUp("d18"))
    .then(check(datagramCopy))
    .then(check(fetched))
    .expect(log[0].accepted and not(log[1].accepted) and safety)

  // A draft-14 FETCH copy of a live datagram in the object's subgroup passes.
  run draft14FetchedLiveDatagramTest = init
    .then(setUp("d14"))
    .then(check(datagramCopy))
    .then(check(fetched))
    .expect(log[0].accepted and log[1].accepted and safety)
}

// expect: ok
// mbt: modules::moqt::data_plane::object_ledger::model_based_tests::the_code_follows_every_trace_of_the_model --step traceStep
module object_ledger_current {
  import object_ledger(
    MAX_CHECKS = 3,
    KEEP_INFERRED_FORWARDING = true,
    CHECK_CONFLICT = true,
  ).*
}

// expect: violation
module object_ledger_without_keep_inferred_forwarding {
  import object_ledger(
    MAX_CHECKS = 3,
    KEEP_INFERRED_FORWARDING = false,
    CHECK_CONFLICT = true,
  ).*
}

// expect: violation
module object_ledger_without_check_conflict {
  import object_ledger(
    MAX_CHECKS = 3,
    KEEP_INFERRED_FORWARDING = true,
    CHECK_CONFLICT = false,
  ).*
}

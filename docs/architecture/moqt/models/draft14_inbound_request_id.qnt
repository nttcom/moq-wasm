// A model of the peer's Request ID window of one draft-14 session
// (crates/moqt/src/modules/moqt/version/draft14.rs
// `ControlChannel::accept_peer_request_id`, `new_request_id` in
// version/draft14/control_message_receive_task.rs).
//
// `accept_peer_request_id` is called for every message that starts a new
// request (SUBSCRIBE, TRACK_STATUS, SUBSCRIBE_UPDATE, FETCH, PUBLISH,
// PUBLISH_NAMESPACE, SUBSCRIBE_NAMESPACE); it checks, in order:
// 1. parity: the Request ID must have the peer's parity, else
//    INVALID_REQUEST_ID;
// 2. window: a Request ID at or above `request_id_limit` closes with
//    TOO_MANY_REQUESTS;
// 3. order: the Request ID must be exactly `next_peer_request_id`, else
//    INVALID_REQUEST_ID. A reused (duplicate) Request ID and a gap both fail
//    here;
// 4. accepted IDs advance by two; once fewer than `WINDOW / 2` IDs remain,
//    `request_id_limit` is raised to `next + WINDOW` and the control task
//    notifies MAX_REQUEST_ID(raised).
//
// One action (`receive`) is one input message handled by the control receive
// task. `WINDOW` scales REQUEST_ID_WINDOW (1000) down; IDs are in `IDS`,
// including wrong-parity IDs. `CHECK_*` are the code's guards; turning one
// off is a negative control. PEER window state is finite: IDs beyond `IDS`
// are not received, and the limit is at most `MAX_ID + 2 + WINDOW`.
//
// From docs/architecture/moqt/models (Java 21+ for TLC):
//   npx -y @informalsystems/quint@0.34.0 typecheck draft14_inbound_request_id.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main draft14_inbound_request_id draft14_inbound_request_id.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main draft14_inbound_request_id --invariant safety --max-samples 10000 draft14_inbound_request_id.qnt
//   docs/architecture/moqt/models/check.sh draft14_inbound_request_id.qnt
// models: crates/moqt/src/modules/moqt/version/draft14.rs
// models: crates/moqt/src/modules/moqt/version/draft14/control_message_receive_task.rs
module draft14_inbound_request_id {
  const WINDOW: int
  const MAX_ID: int
  // The first Request ID the peer is expected to send.
  const FIRST: int
  const CHECK_PARITY: bool
  const CHECK_LIMIT: bool
  const CHECK_NEXT: bool
  const RAISE_WINDOW: bool

  pure val IDS = 0.to(MAX_ID)
  pure val HALF = WINDOW / 2

  type Violation = VNone | VParity | VTooMany | VNotNext

  type Accepted = { id: int, limit: int }

  type State = {
    // `next_peer_request_id`
    next: int,
    // `request_id_limit`
    limit: int,
    // `closed`: the control task closed the session with a RequestIdViolation.
    closed: bool,
    violation: Violation,
    // The Request ID that caused the violation, -1 before one.
    badId: int,
    // MAX_REQUEST_ID values sent, in order.
    raisedSent: List[int],
    // Accepted Request IDs, in order, with the limit at acceptance.
    accepted: List[Accepted],
  }

  var s: State

  def bad(v: Violation, id: int): State = {
    ...s,
    closed: true,
    violation: v,
    badId: id,
  }

  action init = s' = {
    next: FIRST,
    limit: WINDOW,
    closed: false,
    violation: VNone,
    badId: -1,
    raisedSent: List(),
    accepted: List(),
  }

  action receive(id: int): bool = all {
    not(s.closed),
    val parityOk = id % 2 == s.next % 2
    if (CHECK_PARITY and not(parityOk))
      s' = bad(VParity, id)
    else if (CHECK_LIMIT and id >= s.limit)
      s' = bad(VTooMany, id)
    else if (CHECK_NEXT and id != s.next)
      s' = bad(VNotNext, id)
    else {
      val next0 = s.next + 2
      val needsRaise = RAISE_WINDOW and s.limit - next0 < HALF
      val raised = if (needsRaise) next0 + WINDOW else s.limit
      s' = {
        ...s,
        next: next0,
        limit: raised,
        raisedSent:
          if (needsRaise) s.raisedSent.append(raised) else s.raisedSent,
        accepted: s.accepted.append({ id: id, limit: s.limit }),
      }
    },
  }

  action step = all {
    not(s.closed),
    nondet id = oneOf(IDS)
    receive(id),
  }

  // Every accepted Request ID is the next expected one, so the accepted
  // sequence is `FIRST, FIRST+2, ...` with no duplicate and no gap.
  val acceptedInOrder: bool =
    s.accepted.indices().forall(i =>
      s.accepted[i].id == FIRST + 2 * i)

  // A Request ID of the other endpoint's parity is never accepted.
  val acceptedPeerParity: bool =
    s.accepted.indices().forall(i =>
      s.accepted[i].id % 2 == FIRST % 2)

  // No request at or above the Maximum Request ID is accepted.
  val acceptedUnderLimit: bool =
    s.accepted.indices().forall(i =>
      s.accepted[i].id < s.accepted[i].limit)

  // §9.5: the next expected valid ID is always inside the window, so an
  // honest peer never hits the limit.
  val nextInsideWindow: bool =
    not(s.closed) implies s.next < s.limit

  // The window stays finite above the next ID and spans at most one window.
  val windowBounded: bool =
    s.limit - s.next <= WINDOW and s.limit > s.next - 2

  // §9.5/§9.6: each MAX_REQUEST_ID sent raises the limit, and the last one
  // is the current limit.
  val raisedMaximaIncrease: bool =
    s.raisedSent.indices().forall(i =>
      s.raisedSent[i] > WINDOW and
      (i == 0 or s.raisedSent[i] > s.raisedSent[i - 1])) and
    (s.raisedSent.length() == 0 or
      s.raisedSent[s.raisedSent.length() - 1] == s.limit)

  // The violation code depends on where the bad ID failed: wrong parity is
  // INVALID_REQUEST_ID with the parity reason, at/above the limit is
  // TOO_MANY_REQUESTS, and a same-parity in-window gap or duplicate is
  // INVALID_REQUEST_ID with the order reason.
  val violationKind: bool =
    match s.violation {
      | VParity =>
        s.closed and s.badId % 2 != s.next % 2
      | VTooMany =>
        s.closed and s.badId >= s.limit and s.badId % 2 == s.next % 2
      | VNotNext =>
        s.closed and s.badId < s.limit and s.badId % 2 == s.next % 2 and
        s.badId != s.next
      | VNone => not(s.closed)
    }

  val safety: bool = and {
    acceptedInOrder,
    acceptedPeerParity,
    acceptedUnderLimit,
    nextInsideWindow,
    windowBounded,
    raisedMaximaIncrease,
    violationKind,
  }

  // Deterministic run tests of the exact behaviors the code implements.
  action check(p) = all { assert(p), s' = s }

  // A consecutive peer is accepted and the window is raised at half usage
  // without closing the session.
  run acceptAndRaiseTest = init.then(receive(0)).then(receive(2))
    .then(check(safety and not(s.closed) and s.limit == 8 and s.raisedSent == [8]))

  // A reused Request ID (duplicate) closes with INVALID_REQUEST_ID.
  run duplicateTest = init.then(receive(0)).then(receive(0))
    .then(check(safety and s.closed and s.violation == VNotNext))

  // A Request ID of the other endpoint's parity closes with INVALID_REQUEST_ID.
  run wrongParityTest = init.then(receive(1))
    .then(check(safety and s.closed and s.violation == VParity))

  // A same-parity gap skips the next ID and closes with INVALID_REQUEST_ID.
  run gapTest = init.then(receive(0)).then(receive(2)).then(receive(6))
    .then(check(safety and s.closed and s.violation == VNotNext))

  // A Request ID at the current Maximum Request ID closes with TOO_MANY_REQUESTS,
  // even though it is also not the next expected ID.
  run tooManyTest = init.then(receive(4))
    .then(check(safety and s.closed and s.violation == VTooMany))
}

// The implementation's guards, all on.
// expect: ok
module draft14_inbound_request_id_current {
  import draft14_inbound_request_id(
    WINDOW = 4,
    MAX_ID = 12,
    FIRST = 0,
    CHECK_PARITY = true,
    CHECK_LIMIT = true,
    CHECK_NEXT = true,
    RAISE_WINDOW = true,
  ).*
}

// Negative control: without the parity guard a wrong-parity ID is judged only
// by the next-ID check, so its violation is reported as VNotNext instead of
// VParity (INVALID_REQUEST_ID either way).
// expect: violation
module draft14_inbound_request_id_without_parity {
  import draft14_inbound_request_id(
    WINDOW = 4,
    MAX_ID = 12,
    FIRST = 0,
    CHECK_PARITY = false,
    CHECK_LIMIT = true,
    CHECK_NEXT = true,
    RAISE_WINDOW = true,
  ).*
}

// Negative control: without the limit guard an ID at the Maximum Request ID
// is reported as VNotNext instead of TOO_MANY_REQUESTS.
// expect: violation
module draft14_inbound_request_id_without_limit {
  import draft14_inbound_request_id(
    WINDOW = 4,
    MAX_ID = 12,
    FIRST = 0,
    CHECK_PARITY = true,
    CHECK_LIMIT = false,
    CHECK_NEXT = true,
    RAISE_WINDOW = true,
  ).*
}

// Negative control: without the next-ID guard a gap or duplicate is accepted.
// expect: violation
module draft14_inbound_request_id_without_next {
  import draft14_inbound_request_id(
    WINDOW = 4,
    MAX_ID = 12,
    FIRST = 0,
    CHECK_PARITY = true,
    CHECK_LIMIT = true,
    CHECK_NEXT = false,
    RAISE_WINDOW = true,
  ).*
}

// Negative control: without raising the window an honest peer reaches the
// limit and `nextInsideWindow` breaks.
// expect: violation
module draft14_inbound_request_id_without_raise {
  import draft14_inbound_request_id(
    WINDOW = 4,
    MAX_ID = 12,
    FIRST = 0,
    CHECK_PARITY = true,
    CHECK_LIMIT = true,
    CHECK_NEXT = true,
    RAISE_WINDOW = false,
  ).*
}

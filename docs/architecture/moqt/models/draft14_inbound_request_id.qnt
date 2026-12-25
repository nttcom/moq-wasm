// A model of the peer's Request ID window of one draft-14 session.
//
// `receive` is one message that starts a new request, handled by the control
// receive task: `PeerRequests::accept` checks the peer parity, then the
// Maximum Request ID limit, then exact order, advances the next expected ID by
// two and records the request as open. `end` is any message, of either side,
// that ends an open request (`PeerRequests::end`). Both then offer the peer
// `min(WINDOW, 2 * (ALLOWED - open))` IDs past the next one
// (`PeerRequests::raise_limit`), once that raises the limit by half a window or
// the peer has no ID left, and send MAX_REQUEST_ID. A SUBSCRIBE_UPDATE, which
// opens nothing, is a `receive` whose request has already ended.
//
// `WINDOW` scales REQUEST_ID_WINDOW (1000) down and `ALLOWED` the endpoint's
// `max_concurrent_bidi_streams`, at least WINDOW / 2: the first window, sent in
// SETUP, is not bounded by it. Peer Request IDs are received only from `IDS`.
// `CHECK_*`, `RAISE_WINDOW`, `COUNT_OPEN` and `RAISE_ON_END` are the code's
// guards; turning one off is a negative control.
//
// From docs/architecture/moqt/models (Java 21+ for TLC):
//   npx -y @informalsystems/quint@0.34.0 typecheck draft14_inbound_request_id.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main draft14_inbound_request_id_tests draft14_inbound_request_id.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main draft14_inbound_request_id_current --invariant=safety --max-samples=10000 --seed=1 draft14_inbound_request_id.qnt
//   ./check.sh draft14_inbound_request_id.qnt
module draft14_inbound_request_id {
  const WINDOW: int
  // Requests the peer may have open at once.
  const ALLOWED: int
  const MAX_ID: int
  // The first Request ID the peer is expected to send.
  const FIRST: int
  const CHECK_PARITY: bool
  const CHECK_LIMIT: bool
  const CHECK_NEXT: bool
  const RAISE_WINDOW: bool
  const COUNT_OPEN: bool
  const RAISE_ON_END: bool

  pure val IDS = 0.to(MAX_ID)
  pure val HALF = WINDOW / 2

  type Violation = VNone | VParity | VTooMany | VNotNext

  type Accepted = { id: int, limit: int }

  type State = {
    // `PeerRequests::next`
    next: int,
    // `PeerRequests::limit`
    limit: int,
    // `PeerRequests::open`
    open: Set[int],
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
    open: Set(),
    closed: false,
    violation: VNone,
    badId: -1,
    raisedSent: List(),
    accepted: List(),
  }

  // `PeerRequests::raise_limit`
  pure def raised(state: State): State = {
    val counted = if (COUNT_OPEN) state.open.size() else 0
    val free = if (ALLOWED > counted) ALLOWED - counted else 0
    val offered = state.next + (if (2 * free < WINDOW) 2 * free else WINDOW)
    val needsRaise = RAISE_WINDOW and offered > state.limit and
      (offered - state.limit >= HALF or state.next >= state.limit)
    if (needsRaise)
      { ...state, limit: offered, raisedSent: state.raisedSent.append(offered) }
    else
      state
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
    else
      s' = raised({
        ...s,
        next: s.next + 2,
        open: s.open.union(Set(id)),
        accepted: s.accepted.append({ id: id, limit: s.limit }),
      }),
  }

  action end(id: int): bool = all {
    not(s.closed),
    s.open.contains(id),
    val ended = { ...s, open: s.open.exclude(Set(id)) }
    s' = if (RAISE_ON_END) raised(ended) else ended,
  }

  action step = any {
    nondet id = oneOf(IDS)
    receive(id),
    all {
      s.open != Set(),
      nondet ending = oneOf(s.open)
      end(ending),
    },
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

  val openBounded: bool =
    s.open.size() <= ALLOWED

  // The IDs the peer still holds never let it open more than ALLOWED.
  val creditBounded: bool =
    not(s.closed) implies s.open.size() + (s.limit - s.next) / 2 <= ALLOWED

  // §9.5: a peer with fewer than ALLOWED requests open has a Request ID left,
  // so one whose requests ended can always send again.
  val canSendAgain: bool =
    not(s.closed) and s.open.size() < ALLOWED implies s.next < s.limit

  // The window stays within one window above the next ID.
  val windowBounded: bool =
    s.limit - s.next <= WINDOW

  // §9.5/§9.6: each MAX_REQUEST_ID sent raises the limit above the previous
  // limit, and the last sent value is the current limit.
  val raisedMaximaIncrease: bool =
    s.raisedSent.indices().forall(i =>
      s.raisedSent[i] > (if (i == 0) WINDOW else s.raisedSent[i - 1])) and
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
    openBounded,
    creditBounded,
    canSendAgain,
    windowBounded,
    raisedMaximaIncrease,
    violationKind,
  }

  // Deterministic run helpers.
  action check(p) = all { assert(p), s' = s }
}

// Deterministic run tests of the exact behaviors the code implements.
module draft14_inbound_request_id_tests {
  import draft14_inbound_request_id(
    WINDOW = 8,
    ALLOWED = 5,
    MAX_ID = 16,
    FIRST = 0,
    CHECK_PARITY = true,
    CHECK_LIMIT = true,
    CHECK_NEXT = true,
    RAISE_WINDOW = true,
    COUNT_OPEN = true,
    RAISE_ON_END = true,
  ).*

  // Consecutive peer IDs are accepted while the open requests leave room, and
  // no MAX_REQUEST_ID comes while ALLOWED of them stay open.
  run openAtTheBoundTest = init
    .then(receive(0)).then(receive(2)).then(receive(4))
    .then(check(safety and not(s.closed) and s.limit == 8 and s.raisedSent == List()))
    .then(receive(6))
    .then(check(safety and s.limit == 10 and s.raisedSent == [10]))
    .then(receive(8))
    .then(check(safety and s.limit == 10 and s.open.size() == ALLOWED))
    .then(receive(10))
    .then(check(safety and s.closed and s.violation == VTooMany))

  // A peer with no ID left gets one as soon as a request ends.
  run endRaisesTest = init
    .then(receive(0)).then(receive(2)).then(receive(4)).then(receive(6)).then(receive(8))
    .then(end(0))
    .then(check(safety and s.limit == 12 and s.raisedSent == [10, 12]))

  // Ended requests leave a whole window.
  run endedRequestsRaiseByAWindowTest = init
    .then(receive(0)).then(end(0)).then(receive(2)).then(end(2))
    .then(check(safety and s.limit == 12 and s.raisedSent == [12]))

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
  run tooManyTest = init.then(receive(8))
    .then(check(safety and s.closed and s.violation == VTooMany))
}

// The implementation's guards, all on.
// expect: ok
// mbt: modules::moqt::version::draft14::control_message_receive_task::model_based_tests::inbound_request_id::the_code_follows_every_trace_of_the_model
module draft14_inbound_request_id_current {
  import draft14_inbound_request_id(
    WINDOW = 8,
    ALLOWED = 5,
    MAX_ID = 16,
    FIRST = 0,
    CHECK_PARITY = true,
    CHECK_LIMIT = true,
    CHECK_NEXT = true,
    RAISE_WINDOW = true,
    COUNT_OPEN = true,
    RAISE_ON_END = true,
  ).*
}

// Negative control: without the parity guard a wrong-parity ID is judged only
// by the next-ID check, so its violation is reported as VNotNext instead of
// VParity (INVALID_REQUEST_ID either way).
// expect: violation
module draft14_inbound_request_id_without_parity {
  import draft14_inbound_request_id(
    WINDOW = 8,
    ALLOWED = 5,
    MAX_ID = 16,
    FIRST = 0,
    CHECK_PARITY = false,
    CHECK_LIMIT = true,
    CHECK_NEXT = true,
    RAISE_WINDOW = true,
    COUNT_OPEN = true,
    RAISE_ON_END = true,
  ).*
}

// Negative control: without the limit guard an ID at the Maximum Request ID
// is reported as VNotNext instead of TOO_MANY_REQUESTS.
// expect: violation
module draft14_inbound_request_id_without_limit {
  import draft14_inbound_request_id(
    WINDOW = 8,
    ALLOWED = 5,
    MAX_ID = 16,
    FIRST = 0,
    CHECK_PARITY = true,
    CHECK_LIMIT = false,
    CHECK_NEXT = true,
    RAISE_WINDOW = true,
    COUNT_OPEN = true,
    RAISE_ON_END = true,
  ).*
}

// Negative control: without the next-ID guard a gap or duplicate is accepted.
// expect: violation
module draft14_inbound_request_id_without_next {
  import draft14_inbound_request_id(
    WINDOW = 8,
    ALLOWED = 5,
    MAX_ID = 16,
    FIRST = 0,
    CHECK_PARITY = true,
    CHECK_LIMIT = true,
    CHECK_NEXT = false,
    RAISE_WINDOW = true,
    COUNT_OPEN = true,
    RAISE_ON_END = true,
  ).*
}

// Negative control: without raising the window an honest peer reaches the
// limit and `nextInsideWindow` breaks.
// expect: violation
module draft14_inbound_request_id_without_raise {
  import draft14_inbound_request_id(
    WINDOW = 8,
    ALLOWED = 5,
    MAX_ID = 16,
    FIRST = 0,
    CHECK_PARITY = true,
    CHECK_LIMIT = true,
    CHECK_NEXT = true,
    RAISE_WINDOW = false,
    COUNT_OPEN = true,
    RAISE_ON_END = true,
  ).*
}

// Negative control: a limit that ignores the open requests lets the peer keep
// more than ALLOWED of them.
// expect: violation
module draft14_inbound_request_id_without_open_count {
  import draft14_inbound_request_id(
    WINDOW = 8,
    ALLOWED = 5,
    MAX_ID = 16,
    FIRST = 0,
    CHECK_PARITY = true,
    CHECK_LIMIT = true,
    CHECK_NEXT = true,
    RAISE_WINDOW = true,
    COUNT_OPEN = false,
    RAISE_ON_END = true,
  ).*
}

// Negative control: without raising when a request ends, a peer that filled
// the bound never sends again.
// expect: violation
module draft14_inbound_request_id_without_raise_on_end {
  import draft14_inbound_request_id(
    WINDOW = 8,
    ALLOWED = 5,
    MAX_ID = 16,
    FIRST = 0,
    CHECK_PARITY = true,
    CHECK_LIMIT = true,
    CHECK_NEXT = true,
    RAISE_WINDOW = true,
    COUNT_OPEN = true,
    RAISE_ON_END = false,
  ).*
}

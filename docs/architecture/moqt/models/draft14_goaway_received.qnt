// A model of GOAWAY received on one draft-14 connection.
//
// One action (`receive`) is one GOAWAY message handled by the control receive
// task: `note_go_away_received` sets `go_away_received` before checking the
// New Session URI, so a first GOAWAY that fails the URI check still sets the
// flag, and a second GOAWAY closes with PROTOCOL_VIOLATION without emitting a
// second GoAway event. Only the connection and task closure are modeled; a
// closed connection receives no further messages and at most two GOAWAYs are
// processed (a finite bound).
//
// `CHECK_SERVER_URI` and `CHECK_DUPLICATE` are the code's guards; turning one
// off is a negative control.
//
// From docs/architecture/moqt/models (Java 21+ for TLC):
//   npx -y @informalsystems/quint@0.34.0 typecheck draft14_goaway_received.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main draft14_goaway_received_tests draft14_goaway_received.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main draft14_goaway_received_server_tests draft14_goaway_received.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main draft14_goaway_received_client --invariant=safety --max-samples=10000 --seed=1 draft14_goaway_received.qnt
//   ./check.sh draft14_goaway_received.qnt
module draft14_goaway_received {
  const IS_SERVER: bool
  const CHECK_SERVER_URI: bool
  const CHECK_DUPLICATE: bool

  type Phase = NotReceived | Received | Violation
  type Reason = RNone | RSecondGoAway | RServerUri

  type State = {
    phase: Phase,
    // `Connection.go_away_received`
    flag: bool,
    // GoAwaySessionEvent emitted to the application (one per accepted GOAWAY).
    events: int,
    // Number of GOAWAY messages processed.
    receivedMessages: int,
    // Whether the first accepted GOAWAY carried a non-empty URI.
    acceptedUri: bool,
    closed: bool,
    reason: Reason,
  }

  var s: State

  action init = s' = {
    phase: NotReceived,
    flag: false,
    events: 0,
    receivedMessages: 0,
    acceptedUri: false,
    closed: false,
    reason: RNone,
  }

  action receive(uriNonEmpty: bool): bool = all {
    not(s.closed),
    s.receivedMessages < 2,
    if (s.flag and CHECK_DUPLICATE)
      s' = {
        ...s,
        phase: Violation,
        flag: true,
        receivedMessages: s.receivedMessages + 1,
        closed: true,
        reason: RSecondGoAway,
      }
    else if (IS_SERVER and uriNonEmpty and CHECK_SERVER_URI)
      s' = {
        ...s,
        phase: Violation,
        flag: true,
        receivedMessages: s.receivedMessages + 1,
        closed: true,
        reason: RServerUri,
      }
    else
      s' = {
        ...s,
        phase: Received,
        flag: true,
        receivedMessages: s.receivedMessages + 1,
        events: s.events + 1,
        acceptedUri: s.acceptedUri or (s.receivedMessages == 0 and uriNonEmpty),
      },
  }

  action step = all {
    not(s.closed),
    nondet uri = oneOf(Set(true, false))
    receive(uri),
  }

  // The flag is set by the first GOAWAY, including a rejected first GOAWAY.
  val flagSetOnFirst: bool =
    (s.phase == NotReceived) == not(s.flag)

  // A second GOAWAY never produces a second GoAway event.
  val atMostOneEvent: bool = s.events <= 1

  // A server never accepts a GOAWAY carrying a New Session URI.
  val serverRejectsUri: bool =
    not(IS_SERVER and s.acceptedUri)

  // A protocol violation closes the connection with PROTOCOL_VIOLATION.
  val violationCloses: bool =
    (s.phase == Violation) == s.closed and
    (s.closed implies s.reason != RNone) and
    (s.phase != Violation implies s.reason == RNone)

  val safety: bool = and {
    flagSetOnFirst,
    atMostOneEvent,
    serverRejectsUri,
    violationCloses,
  }

  action check(p) = all { assert(p), s' = s }
}

// The implementation on a client, with both guards on.
// expect: ok
// mbt: modules::moqt::version::draft14::control_message_receive_task::model_based_tests::goaway_received::the_code_follows_every_trace_of_the_model
module draft14_goaway_received_client {
  import draft14_goaway_received(
    IS_SERVER = false,
    CHECK_SERVER_URI = true,
    CHECK_DUPLICATE = true,
  ).*
}

// The implementation on a server, with both guards on.
// expect: ok
// mbt: modules::moqt::version::draft14::control_message_receive_task::model_based_tests::goaway_received::the_code_follows_every_trace_of_the_model
module draft14_goaway_received_server {
  import draft14_goaway_received(
    IS_SERVER = true,
    CHECK_SERVER_URI = true,
    CHECK_DUPLICATE = true,
  ).*
}

// Negative control: without the duplicate guard a second GOAWAY emits a
// second GoAway event.
// expect: violation
module draft14_goaway_received_without_duplicate {
  import draft14_goaway_received(
    IS_SERVER = false,
    CHECK_SERVER_URI = true,
    CHECK_DUPLICATE = false,
  ).*
}

// Negative control: without the URI guard a server accepts a GOAWAY with a
// New Session URI.
// expect: violation
module draft14_goaway_received_without_server_uri {
  import draft14_goaway_received(
    IS_SERVER = true,
    CHECK_SERVER_URI = false,
    CHECK_DUPLICATE = true,
  ).*
}

// Deterministic run tests on a client model.
module draft14_goaway_received_tests {
  import draft14_goaway_received(
    IS_SERVER = false,
    CHECK_SERVER_URI = true,
    CHECK_DUPLICATE = true,
  ).*

  // A client accepts a GOAWAY (with or without URI) and emits one event.
  run clientAcceptsTest = init.then(receive(false))
    .then(check(safety and s.phase == Received and s.events == 1 and s.flag))

  // A second GOAWAY closes with PROTOCOL_VIOLATION and emits nothing more.
  run duplicateTest = init.then(receive(false)).then(receive(false))
    .then(check(safety and s.phase == Violation and s.reason == RSecondGoAway and s.events == 1))

  // A GOAWAY carrying a URI is accepted by a client.
  run uriAcceptedTest = init.then(receive(true))
    .then(check(safety and s.phase == Received and s.events == 1))
}

// Deterministic run tests on a server model.
module draft14_goaway_received_server_tests {
  import draft14_goaway_received(
    IS_SERVER = true,
    CHECK_SERVER_URI = true,
    CHECK_DUPLICATE = true,
  ).*

  // A server rejects a GOAWAY with a New Session URI as PROTOCOL_VIOLATION
  // without emitting a GoAway event, and sets the flag first.
  run serverRejectsUriTest = init.then(receive(true))
    .then(check(safety and s.phase == Violation and s.reason == RServerUri and
      s.closed and s.events == 0 and s.flag))

  // A server accepts a GOAWAY without a New Session URI.
  run serverAcceptsWithoutUriTest = init.then(receive(false))
    .then(check(safety and s.phase == Received and s.events == 1 and s.flag))
}

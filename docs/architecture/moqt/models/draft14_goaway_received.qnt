// A model of GOAWAY received on one draft-14 connection
// (crates/moqt/src/modules/moqt/domains/connection.rs
// `Connection::note_go_away_received`, `check_go_away_uri`, and
// version/draft14/control_message_receive_task.rs handling of
// `ReceivedMessage::GoAway`).
//
// `note_go_away_received` first swaps `go_away_received` to true, then checks
// the URI:
// - a first GOAWAY sets the flag even when the URI check fails;
// - a second GOAWAY finds the flag already set and closes with
//   PROTOCOL_VIOLATION ("received a second GOAWAY"), without emitting a
//   second SessionEvent::GoAway;
// - on a server (IS_SERVER), a non-empty New Session URI closes with
//   PROTOCOL_VIOLATION ("GOAWAY sent to a server carries a New Session URI");
//   on a client any URI is accepted and emitted once.
// The control task stops on a violation, so a closed connection receives no
// further messages. The model allows at most two received GOAWAYs (finite;
// one accepted one and one duplicate is the behavior of interest).
//
// Switches `CHECK_SERVER_URI` and `CHECK_DUPLICATE` are the code's guards;
// turning one off is a negative control.
//
// From docs/architecture/moqt/models (Java 21+ for TLC):
//   npx -y @informalsystems/quint@0.34.0 typecheck draft14_goaway_received.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main draft14_goaway_received_client draft14_goaway_received.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main draft14_goaway_received_client --invariant safety --max-samples 10000 draft14_goaway_received.qnt
//   docs/architecture/moqt/models/check.sh draft14_goaway_received.qnt
// models: crates/moqt/src/modules/moqt/domains/connection.rs
// models: crates/moqt/src/modules/moqt/version/draft14/control_message_receive_task.rs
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
    // `go_away_received.swap(true)` runs before the URI check.
    val flagAfterSwap = true
    if (s.flag and CHECK_DUPLICATE)
      s' = {
        ...s,
        phase: Violation,
        flag: flagAfterSwap,
        receivedMessages: s.receivedMessages + 1,
        closed: true,
        reason: RSecondGoAway,
      }
    else if (IS_SERVER and uriNonEmpty and CHECK_SERVER_URI)
      s' = {
        ...s,
        phase: Violation,
        flag: flagAfterSwap,
        receivedMessages: s.receivedMessages + 1,
        closed: true,
        reason: RServerUri,
      }
    else
      s' = {
        ...s,
        phase: Received,
        flag: flagAfterSwap,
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

  // The reported reason is the one the code selects: duplicate before URI.
  val reasonMatches: bool =
    match s.reason {
      | RSecondGoAway =>
        s.receivedMessages == 2 and s.events == 1
      | RServerUri =>
        IS_SERVER and s.receivedMessages == 1 and s.events == 0
      | RNone =>
        s.receivedMessages <= s.events or not(s.closed)
    }

  val safety: bool = and {
    flagSetOnFirst,
    atMostOneEvent,
    serverRejectsUri,
    violationCloses,
    reasonMatches,
  }

  action check(p) = all { assert(p), s' = s }

  // A client accepts a GOAWAY (with or without URI) and emits one event.
  run clientAcceptsTest = init.then(receive(false))
    .then(check(safety and s.phase == Received and s.events == 1 and s.flag))

  // A second GOAWAY closes with PROTOCOL_VIOLATION and emits nothing more.
  run duplicateTest = init.then(receive(false)).then(receive(false))
    .then(check(safety and s.phase == Violation and s.reason == RSecondGoAway and s.events == 1))

  // A server rejects a GOAWAY carrying a URI, even as its first GOAWAY; a
  // client accepts it.
  run serverUriTest = init.then(receive(true))
    .then(check(safety and if (IS_SERVER)
      s.phase == Violation and s.reason == RServerUri and s.events == 0
      else s.phase == Received and s.events == 1))
  // An empty-URI GOAWAY is accepted; a duplicate still closes.
  run serverEmptyThenDuplicateTest = init.then(receive(false)).then(receive(true))
    .then(check(safety and s.phase == Violation and s.reason == RSecondGoAway and s.events == 1))
}

// The implementation on a client, with both guards on.
// expect: ok
module draft14_goaway_received_client {
  import draft14_goaway_received(
    IS_SERVER = false,
    CHECK_SERVER_URI = true,
    CHECK_DUPLICATE = true,
  ).*
}

// The implementation on a server, with both guards on.
// expect: ok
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

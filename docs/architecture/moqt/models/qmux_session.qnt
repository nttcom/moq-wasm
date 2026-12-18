// A model of `SessionState` lifecycle, stream-id allocation, peer stream
// credits and close propagation (crates/moqt/src/modules/transport/qmux/):
// - session_state.rs: `closed` watch / `set_closed` (first close wins, sets
//   every registered `SendQuota` and `ReceiveShared` connection_lost, wakes
//   openers), `Opening` (`next_*`, `peer_max_*`), `allocate_stream_id` /
//   `try_allocate_stream_id`, `released_peer_streams`, `register_send_stream`,
//   `register_receive_stream`.
// - tasks/qmux_receive_task.rs: the first frame must be
//   QX_TRANSPORT_PARAMETERS; duplicate parameters are a ProtocolViolation;
//   `receive_shared` opens implicit lower peer streams, ignores stream data
//   for an index below `peer_opened` (ended streams produce StreamStateError),
//   rejects indices at `advertised_max_streams = initial + released`, and
//   `Frame::ConnectionClose` carries the peer code to `set_closed`.
// - tasks/qmux_send_task.rs: `grant_released_streams` sends one MAX_STREAMS
//   with `initial + released` when released exceeds granted.
//
// Role is fixed to Client: bidirectional ids are 4*index, unidirectional ids
// are 4*index+2. One kind of peer streams (unidirectional) is modelled with
// three slots (indices 0..2) and `LOCAL_MAX_UNI = 2`, so opening index 1 or 2
// runs RFC 9000 §3.2 implicit opening of the lower peer streams; bidirectional
// allocation uses the same `Opening` arithmetic and is included in the
// send-allocation counters. The
// handshake ends when the peer parameters arrive; a close during Handshaking
// still leaves the session Closed (the caller's `establish` then fails).
//
// Actions:
// - `receiveParameters(maxBidi, maxUni)`: first parameters set peer limits
//   and move Handshaking to Open; a second is a ProtocolViolation close.
// - `receiveMaxStreams(kind, maximum)`: MaxStreams max-updates the peer limit;
//   before parameters it is the first-frame violation.
// - `tryAllocate(kind)`: `try_allocate_stream_id` result ghost (`ok`,
//   `no_credit` at the peer limit, `closed` after close).
// - `peerStream(index)`: Stream data on a peer uni stream. An already-live
//   stream is a normal data delivery (no session state change); an index
//   already opened but not live is `StreamStateError`; a new index opens all
//   implicit lower streams up to it if below `LOCAL_MAX_UNI + released` and
//   otherwise closes with `StreamLimitError`.
// - `peerFinish(index)`: the stream ends (FIN/reset observed by the receive
//   task); it leaves `live` and enters `ended`, releasing its peer slot at
//   once if the receive handle was already dropped.
// - `peerDrop(index)`: the handle is dropped (`Drop` sets abandoned); if the
//   stream already ended it releases the slot now.
// - `grantReleased`: send task sends MAX_STREAMS `LOCAL_MAX_UNI + released`.
// - `localClose` / `peerClose(code)` / `transportLost`: first close wins;
//   local close has no code (TransportClose.code None), peer close carries the
//   application code, transport loss/ProtocolViolation have no code. A peer
//   close before the parameters is the first-frame violation like any other
//   frame.
// - `insertSendQuota` / `checkSendQuotaClosed` and `insertReceiveStream` /
//   `checkReceiveStreamClosed`: `register_send_stream` / `register_receive_stream`
//   insert the resource into the session map, then check `is_closed`. A close
//   in between marks the inserted resource lost; a resource inserted after
//   close is marked lost by its own check. The invariant holds once the check
//   has run.
//
// Bounds: three peer uni indices (0,1,2), peer stream credit max 2, stream
// limits 0..2, `LOCAL_MAX_UNI = 2`. `allocIds`, `maxStreamsSent`,
// `lastAllocResult`/`lastAllocId`, and `closeDetail` are independent ghosts.
//
// Switches:
// - ENFORCE_STREAM_LIMIT (guard): `receive_shared` rejects
//   `index >= advertised_max_streams`. Off, a peer stream opens past its
//   credit.
// - PROPAGATE_LOST (guard): `set_closed` marks registered quotas/shared
//   streams lost. Off, they never learn the session closed.
//
// Check (from docs/architecture/moqt/models, Java 21+):
//   npx -y @informalsystems/quint@0.34.0 typecheck qmux_session.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main=qmux_session_current qmux_session.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main=qmux_session_current --invariant=safety --max-samples=10000 --max-steps=20 --seed=1 qmux_session.qnt
//   ./check.sh qmux_session.qnt
module qmux_session {
  const LOCAL_MAX_UNI: int
  const MAX_PEER_INDEX: int
  const MAX_STREAMS_CREDIT: int
  const ENFORCE_STREAM_LIMIT: bool
  const PROPAGATE_LOST: bool

  type State = {
    closedSource: str, // none, local, peer, lost, violation
    closeCode: int, // -1 unless peer close
    closeDetail: str,
    peerParams: bool,
    nextBidi: int,
    nextUni: int,
    peerMaxBidi: int,
    peerMaxUni: int,
    peerOpened: int,
    live: Set[int],
    ended: Set[int],
    dropped: Set[int],
    released: Set[int],
    granted: int,
    sendQuotaExists: bool,
    sendQuotaChecked: bool,
    sendQuotaLost: bool,
    recvStreamExists: bool,
    recvStreamChecked: bool,
    recvStreamLost: bool,
    allocIds: List[int],
    lastAllocResult: str,
    lastAllocId: int,
    maxStreamsSent: List[int],
    // Ghost: data arrived on a peer stream that already ended.
    endedDataSeen: bool,
  }

  var s: State

  pure def maxVal(a: int, b: int): int = if (a > b) a else b
  pure def minVal(a: int, b: int): int = if (a < b) a else b

  pure def phase(st: State): str =
    if (st.closedSource != "none") "Closed"
    else if (st.peerParams) "Open"
    else "Handshaking"

  pure def withLost(st: State, existsFlag: bool, lostFlag: bool): bool =
    lostFlag or (PROPAGATE_LOST and existsFlag)

  pure def closedWith(st: State, source: str, code: int, detail: str): State = {
    ...st,
    closedSource: source,
    closeCode: code,
    closeDetail: detail,
    sendQuotaLost: withLost(st, st.sendQuotaExists, st.sendQuotaLost),
    recvStreamLost: withLost(st, st.recvStreamExists, st.recvStreamLost),
  }

  action init = all {
    s' = {
      closedSource: "none",
      closeCode: -1,
      closeDetail: "none",
      peerParams: false,
      nextBidi: 0,
      nextUni: 0,
      peerMaxBidi: 0,
      peerMaxUni: 0,
      peerOpened: 0,
      live: Set(),
      ended: Set(),
      dropped: Set(),
      released: Set(),
      granted: 0,
      sendQuotaExists: false,
      sendQuotaChecked: false,
      sendQuotaLost: false,
      recvStreamExists: false,
      recvStreamChecked: false,
      recvStreamLost: false,
      allocIds: List(),
      lastAllocResult: "unset",
      lastAllocId: -1,
      maxStreamsSent: List(),
      endedDataSeen: false,
    },
  }

  action receiveParameters(maxBidi: int, maxUni: int): bool = all {
    s.closedSource == "none",
    0 <= maxBidi and maxBidi <= MAX_STREAMS_CREDIT,
    0 <= maxUni and maxUni <= MAX_STREAMS_CREDIT,
    if (s.peerParams) all {
      s' = closedWith(s, "violation", -1, "duplicate_parameters")
    } else all {
      s' = {
        ...s,
        peerParams: true,
        peerMaxBidi: maxVal(s.peerMaxBidi, maxBidi),
        peerMaxUni: maxVal(s.peerMaxUni, maxUni),
      }
    },
  }

  action receiveMaxStreams(kind: str, maximum: int): bool = all {
    s.closedSource == "none",
    Set("bidi", "uni").contains(kind),
    0 <= maximum and maximum <= MAX_STREAMS_CREDIT,
    if (not(s.peerParams)) all {
      s' = closedWith(s, "violation", -1, "first_frame_not_parameters")
    } else if (kind == "bidi") all {
      s' = { ...s, peerMaxBidi: maxVal(s.peerMaxBidi, maximum) }
    } else all {
      s' = { ...s, peerMaxUni: maxVal(s.peerMaxUni, maximum) }
    },
  }

  action tryAllocate(kind: str): bool = all {
    Set("bidi", "uni").contains(kind),
    if (s.closedSource != "none") all {
      s' = { ...s, lastAllocResult: "closed", lastAllocId: -1 }
    } else if (kind == "bidi") all {
      if (s.nextBidi >= s.peerMaxBidi) all {
        s' = { ...s, lastAllocResult: "no_credit", lastAllocId: -1 }
      } else all {
        s' = {
          ...s,
          nextBidi: s.nextBidi + 1,
          allocIds: s.allocIds.append(4 * s.nextBidi),
          lastAllocResult: "ok",
          lastAllocId: 4 * s.nextBidi,
        }
      }
    } else all {
      if (s.nextUni >= s.peerMaxUni) all {
        s' = { ...s, lastAllocResult: "no_credit", lastAllocId: -1 }
      } else all {
        s' = {
          ...s,
          nextUni: s.nextUni + 1,
          allocIds: s.allocIds.append(4 * s.nextUni + 2),
          lastAllocResult: "ok",
          lastAllocId: 4 * s.nextUni + 2,
        }
      }
    },
  }

  action peerStream(index: int): bool = {
    val creditLimit = LOCAL_MAX_UNI + s.released.size()
    val endedData = s.peerParams and not(s.live.contains(index)) and
      index < s.peerOpened
    all {
      s.closedSource == "none",
      0 <= index and index <= MAX_PEER_INDEX,
      s' = {
        ...(if (not(s.peerParams))
          closedWith(s, "violation", -1, "first_frame_not_parameters")
        else if (s.live.contains(index)) s
        else if (index < s.peerOpened)
          closedWith(s, "violation", -1, "stream_after_ended")
        else if (ENFORCE_STREAM_LIMIT and index >= creditLimit)
          closedWith(s, "violation", -1, "stream_limit")
        else {
          ...s,
          peerOpened: index + 1,
          live: s.live.union(s.peerOpened.to(index)),
        }),
        endedDataSeen: s.endedDataSeen or endedData,
      },
    }
  }

  action peerFinish(index: int): bool = all {
    s.closedSource == "none",
    0 <= index and index <= MAX_PEER_INDEX,
    s.live.contains(index),
    s' = {
      ...s,
      live: s.live.exclude(Set(index)),
      ended: s.ended.union(Set(index)),
      released: if (s.dropped.contains(index))
        s.released.union(Set(index)) else s.released,
    },
  }

  action peerDrop(index: int): bool = all {
    s.closedSource == "none",
    0 <= index and index <= MAX_PEER_INDEX,
    not(s.dropped.contains(index)),
    index < s.peerOpened,
    s' = {
      ...s,
      dropped: s.dropped.union(Set(index)),
      released: if (s.ended.contains(index))
        s.released.union(Set(index)) else s.released,
    },
  }

  action grantReleased: bool = all {
    s.closedSource == "none",
    s.released.size() > s.granted,
    s' = {
      ...s,
      granted: s.released.size(),
      maxStreamsSent: s.maxStreamsSent.append(LOCAL_MAX_UNI + s.released.size()),
    },
  }

  action localClose: bool = all {
    if (s.closedSource != "none") all {
      s' = s
    } else all {
      s' = closedWith(s, "local", -1, "local")
    },
  }

  action peerClose(code: int): bool = all {
    0 <= code and code <= 16,
    if (s.closedSource != "none") all {
      s' = s
    } else if (not(s.peerParams)) all {
      s' = closedWith(s, "violation", -1, "first_frame_not_parameters")
    } else all {
      s' = closedWith(s, "peer", code, "peer")
    },
  }

  action transportLost: bool = all {
    if (s.closedSource != "none") all {
      s' = s
    } else all {
      s' = closedWith(s, "lost", -1, "transport_lost")
    },
  }

  action insertSendQuota: bool = all {
    not(s.sendQuotaExists),
    s' = {
      ...s,
      sendQuotaExists: true,
      sendQuotaChecked: false,
      sendQuotaLost: s.closedSource != "none",
    },
  }

  action checkSendQuotaClosed: bool = all {
    s.sendQuotaExists, not(s.sendQuotaChecked),
    s' = {
      ...s,
      sendQuotaChecked: true,
      sendQuotaLost: s.sendQuotaLost or (s.closedSource != "none"),
    },
  }

  action insertReceiveStream: bool = all {
    not(s.recvStreamExists),
    s' = {
      ...s,
      recvStreamExists: true,
      recvStreamChecked: false,
      recvStreamLost: s.closedSource != "none",
    },
  }

  action checkReceiveStreamClosed: bool = all {
    s.recvStreamExists, not(s.recvStreamChecked),
    s' = {
      ...s,
      recvStreamChecked: true,
      recvStreamLost: s.recvStreamLost or (s.closedSource != "none"),
    },
  }

  action stutter: bool = all { s' = s }

  action step = any {
    nondet maxBidi = 0.to(MAX_STREAMS_CREDIT).oneOf()
    nondet maxUni = 0.to(MAX_STREAMS_CREDIT).oneOf()
    receiveParameters(maxBidi, maxUni),
    nondet kind = Set("bidi", "uni").oneOf()
    nondet maximum = 0.to(MAX_STREAMS_CREDIT).oneOf()
    receiveMaxStreams(kind, maximum),
    nondet kind = Set("bidi", "uni").oneOf()
    tryAllocate(kind),
    nondet index = 0.to(MAX_PEER_INDEX).oneOf()
    peerStream(index),
    nondet index = 0.to(MAX_PEER_INDEX).oneOf()
    peerFinish(index),
    nondet index = 0.to(MAX_PEER_INDEX).oneOf()
    peerDrop(index),
    grantReleased,
    localClose,
    nondet code = 0.to(2).oneOf()
    peerClose(code),
    transportLost,
    insertSendQuota,
    checkSendQuotaClosed,
    insertReceiveStream,
    checkReceiveStreamClosed,
    stutter,
  }

  // Weighted for the model-based test: `stutter` is dropped; parameters and
  // progress actions dominate so most traces reach the open state and release
  // slots, while closing or violating actions are gated to a rare pick.
  action traceStep = if (s.closedSource != "none") {
    any {
      nondet kind = Set("bidi", "uni").oneOf()
      tryAllocate(kind),
      nondet kind = Set("bidi", "uni").oneOf()
      tryAllocate(kind),
      nondet kind = Set("bidi", "uni").oneOf()
      tryAllocate(kind),
      insertSendQuota,
      checkSendQuotaClosed,
      insertReceiveStream,
      checkReceiveStreamClosed,
      localClose,
      nondet code = 0.to(2).oneOf()
      peerClose(code),
      transportLost,
    }
  } else if (not(s.peerParams)) {
    nondet gate = 0.to(7).oneOf()
    if (gate != 0) {
      any {
        nondet maxBidi = 0.to(MAX_STREAMS_CREDIT).oneOf()
        nondet maxUni = 0.to(MAX_STREAMS_CREDIT).oneOf()
        receiveParameters(maxBidi, maxUni),
      }
    } else {
      any {
        nondet kind = Set("bidi", "uni").oneOf()
        nondet maximum = 0.to(MAX_STREAMS_CREDIT).oneOf()
        receiveMaxStreams(kind, maximum),
        nondet index = Set(s.peerOpened).oneOf()
        peerStream(index),
        localClose,
        nondet code = 0.to(2).oneOf()
        peerClose(code),
        transportLost,
      }
    }
  } else {
    nondet gate = 0.to(63).oneOf()
    if (gate != 0) {
      any {
        nondet kind = Set("bidi", "uni").oneOf()
        tryAllocate(kind),
        nondet kind = Set("bidi", "uni").oneOf()
        tryAllocate(kind),
        nondet kind = Set("bidi", "uni").oneOf()
        tryAllocate(kind),
        nondet kind = Set("bidi", "uni").oneOf()
        nondet maximum = 0.to(MAX_STREAMS_CREDIT).oneOf()
        receiveMaxStreams(kind, maximum),
        nondet kind = Set("bidi", "uni").oneOf()
        nondet maximum = 0.to(MAX_STREAMS_CREDIT).oneOf()
        receiveMaxStreams(kind, maximum),
        nondet index = Set(minVal(s.peerOpened, MAX_PEER_INDEX)).oneOf()
        all {
          s.peerOpened <= MAX_PEER_INDEX,
          s.peerOpened < LOCAL_MAX_UNI + s.released.size(),
          peerStream(index),
        },
        nondet index = Set(minVal(s.peerOpened, MAX_PEER_INDEX)).oneOf()
        all {
          s.peerOpened <= MAX_PEER_INDEX,
          s.peerOpened < LOCAL_MAX_UNI + s.released.size(),
          peerStream(index),
        },
        nondet index = Set(minVal(s.peerOpened, MAX_PEER_INDEX)).oneOf()
        all {
          s.peerOpened <= MAX_PEER_INDEX,
          s.peerOpened < LOCAL_MAX_UNI + s.released.size(),
          peerStream(index),
        },
        nondet index = 0.to(MAX_PEER_INDEX).oneOf()
        peerFinish(index),
        nondet index = 0.to(MAX_PEER_INDEX).oneOf()
        peerFinish(index),
        nondet index = 0.to(MAX_PEER_INDEX).oneOf()
        peerFinish(index),
        nondet index = 0.to(MAX_PEER_INDEX).oneOf()
        peerDrop(index),
        nondet index = 0.to(MAX_PEER_INDEX).oneOf()
        peerDrop(index),
        nondet index = 0.to(MAX_PEER_INDEX).oneOf()
        peerDrop(index),
        grantReleased,
        grantReleased,
        grantReleased,
        insertSendQuota,
        checkSendQuotaClosed,
        insertSendQuota,
        checkSendQuotaClosed,
        insertReceiveStream,
        checkReceiveStreamClosed,
        insertReceiveStream,
        checkReceiveStreamClosed,
      }
    } else {
      any {
        nondet maxBidi = 0.to(MAX_STREAMS_CREDIT).oneOf()
        nondet maxUni = 0.to(MAX_STREAMS_CREDIT).oneOf()
        receiveParameters(maxBidi, maxUni),
        nondet index = 0.to(MAX_PEER_INDEX).oneOf()
        peerStream(index),
        localClose,
        nondet code = 0.to(2).oneOf()
        peerClose(code),
        transportLost,
      }
    }
  }

  val phaseInvariants: bool = and {
    Set("Handshaking", "Open", "Closed").contains(phase(s)),
    Set("none", "local", "peer", "lost", "violation").contains(s.closedSource),
    Set("none", "local", "peer", "transport_lost", "duplicate_parameters",
      "first_frame_not_parameters", "stream_after_ended", "stream_limit").contains(s.closeDetail),
    (s.closedSource == "none") == (s.closeDetail == "none"),
    s.closeCode == -1 or (s.closedSource == "peer" and s.closeCode >= 0 and s.closeCode <= 16),
    (s.closedSource != "none" and s.sendQuotaExists and s.sendQuotaChecked) implies
      s.sendQuotaLost,
    (s.closedSource != "none" and s.recvStreamExists and s.recvStreamChecked) implies
      s.recvStreamLost,
    s.sendQuotaChecked implies s.sendQuotaExists,
    s.recvStreamChecked implies s.recvStreamExists,
    s.closedSource == "none" implies
      (not(s.sendQuotaLost) and not(s.recvStreamLost)),
  }

  val streamCreditInvariants: bool = and {
    0 <= s.nextBidi and s.nextBidi <= s.peerMaxBidi,
    0 <= s.nextUni and s.nextUni <= s.peerMaxUni,
    s.peerMaxBidi <= MAX_STREAMS_CREDIT,
    s.peerMaxUni <= MAX_STREAMS_CREDIT,
    s.allocIds.length() == s.nextBidi + s.nextUni,
    s.allocIds.indices().forall(i =>
      s.allocIds[i] == 0 or s.allocIds[i] == 2 or
      s.allocIds[i] == 4 or s.allocIds[i] == 6),
    s.allocIds.indices().forall(i =>
      s.allocIds.indices().forall(j =>
        i < j implies s.allocIds[i] != s.allocIds[j])),
    Set("unset", "ok", "no_credit", "closed").contains(s.lastAllocResult),
    if (s.lastAllocResult == "ok") all {
      s.lastAllocId >= 0,
      s.allocIds.indices().exists(i => s.allocIds[i] == s.lastAllocId),
    } else all {
      s.lastAllocId == -1,
    },
  }

  val peerSlotInvariants: bool = and {
    0 <= s.peerOpened and s.peerOpened <= MAX_PEER_INDEX + 1,
    s.peerOpened <= LOCAL_MAX_UNI + s.released.size(),
    s.live.union(s.ended).size() == s.peerOpened,
    s.live.intersect(s.ended).size() == 0,
    s.dropped.subseteq(s.live.union(s.ended)),
    s.released == s.ended.intersect(s.dropped),
    0 <= s.granted and s.granted <= s.released.size(),
    s.maxStreamsSent.length() <= MAX_PEER_INDEX + 1,
    s.maxStreamsSent.indices().forall(i =>
      s.maxStreamsSent[i] > 0 and
      s.maxStreamsSent[i] <= LOCAL_MAX_UNI + s.released.size()),
    s.maxStreamsSent.indices().forall(i =>
      s.maxStreamsSent.indices().forall(j =>
        i < j implies s.maxStreamsSent[i] < s.maxStreamsSent[j])),
    if (s.maxStreamsSent.length() == 0) s.granted == 0
    else s.maxStreamsSent[s.maxStreamsSent.length() - 1] == LOCAL_MAX_UNI + s.granted,
  }

  // Data on an already-ended peer stream closes the session with
  // `stream_after_ended` instead of being ignored.
  val endedDataClosesSession: bool =
    not(s.endedDataSeen) or
      (s.closedSource == "violation" and s.closeDetail == "stream_after_ended")

  val safety: bool = phaseInvariants and streamCreditInvariants and
    peerSlotInvariants and endedDataClosesSession

  // Handshake, stream id allocation across the peer's MAX_STREAMS limits.
  run handshakeAndAllocationTest = init
    .expect(phase(s) == "Handshaking" and safety)
    .then(receiveParameters(1, 1))
    .expect(phase(s) == "Open" and s.peerMaxBidi == 1 and s.peerMaxUni == 1 and safety)
    .then(tryAllocate("uni"))
    .expect(s.lastAllocResult == "ok" and s.lastAllocId == 2 and s.nextUni == 1 and safety)
    .then(tryAllocate("uni"))
    .expect(s.lastAllocResult == "no_credit" and s.lastAllocId == -1 and safety)
    .then(receiveMaxStreams("uni", 2))
    .expect(s.peerMaxUni == 2 and safety)
    .then(tryAllocate("uni"))
    .expect(s.lastAllocResult == "ok" and s.lastAllocId == 6 and safety)
    .then(tryAllocate("bidi"))
    .expect(s.lastAllocResult == "ok" and s.lastAllocId == 0 and safety)
    .then(receiveMaxStreams("uni", 1))
    .expect(s.peerMaxUni == 2 and safety)

  // Duplicate parameters close with ProtocolViolation; further allocations
  // are refused and resources registered afterwards start lost.
  run duplicateParametersTest = init
    .then(receiveParameters(1, 1))
    .then(receiveParameters(2, 2))
    .expect(phase(s) == "Closed" and s.closedSource == "violation" and
            s.closeDetail == "duplicate_parameters" and s.closeCode == -1 and safety)
    .then(tryAllocate("uni"))
    .expect(s.lastAllocResult == "closed" and s.nextUni == 0 and safety)
    .then(insertSendQuota)
    .then(checkSendQuotaClosed)
    .expect(s.sendQuotaExists and s.sendQuotaLost and safety)
    .then(insertReceiveStream)
    .then(checkReceiveStreamClosed)
    .expect(s.recvStreamExists and s.recvStreamLost and safety)

  // Before parameters, MaxStreams is the first-frame violation.
  run firstFrameTest = init
    .then(receiveMaxStreams("uni", 1))
    .expect(s.closedSource == "violation" and s.closeDetail == "first_frame_not_parameters" and safety)

  // A peer close before parameters is also the first-frame violation, not an
  // application close.
  run peerCloseBeforeParametersTest = init
    .then(peerClose(16))
    .expect(s.closedSource == "violation" and s.closeCode == -1 and
            s.closeDetail == "first_frame_not_parameters" and safety)

  // A resource registered after close starts lost.
  run insertAfterCloseTest = init
    .then(localClose)
    .then(insertSendQuota)
    .expect(s.sendQuotaExists and s.sendQuotaLost and not(s.sendQuotaChecked) and safety)
    .then(checkSendQuotaClosed)
    .expect(s.sendQuotaChecked and s.sendQuotaLost and safety)

  // A new peer stream past the local MAX_STREAMS credit violates; opening
  // index 0, releasing it, then opening index 2 stays within credit and sends
  // MAX_STREAMS once.
  run streamLimitTest = init
    .then(receiveParameters(1, 1))
    .then(peerStream(2))
    .expect(s.closedSource == "violation" and s.closeDetail == "stream_limit" and
            s.peerOpened == 0 and safety)

  // Opening a peer stream implicitly opens all lower peer streams of its kind.
  run implicitOpenTest = init
    .then(receiveParameters(1, 1))
    .then(peerStream(1))
    .expect(s.peerOpened == 2 and s.live == Set(0, 1) and
            s.closedSource == "none" and safety)

  run peerStreamCreditTest = init
    .then(receiveParameters(1, 1))
    .then(peerStream(0))
    .expect(s.peerOpened == 1 and s.live == Set(0) and safety)
    .then(peerStream(0))
    .expect(s.live == Set(0) and s.closedSource == "none" and safety)
    .then(peerDrop(0))
    .expect(s.dropped == Set(0) and s.released == Set() and safety)
    .then(peerFinish(0))
    .expect(s.live == Set() and s.ended == Set(0) and s.released == Set(0) and safety)
    .then(grantReleased)
    .expect(s.granted == 1 and s.maxStreamsSent == List(3) and safety)
    .then(peerStream(2))
    .expect(s.peerOpened == 3 and s.live == Set(1, 2) and safety)

  // Ending a live stream releases only on Drop; dropping an ended stream
  // releases the slot immediately.
  run finishThenDropTest = init
    .then(receiveParameters(1, 1))
    .then(peerStream(0))
    .then(peerFinish(0))
    .expect(s.ended == Set(0) and s.released == Set() and safety)
    .then(peerStream(0))
    .expect(s.closedSource == "violation" and s.closeDetail == "stream_after_ended" and safety)

  run dropAfterFinishTest = init
    .then(receiveParameters(1, 1))
    .then(peerStream(0))
    .then(peerFinish(0))
    .then(peerDrop(0))
    .expect(s.released == Set(0) and safety)
    .then(grantReleased)
    .expect(s.maxStreamsSent == List(3) and s.granted == 1 and safety)

  // First close wins and marks every registered resource lost.
  run localClosePropagatesTest = init
    .then(insertSendQuota)
    .then(checkSendQuotaClosed)
    .then(insertReceiveStream)
    .then(checkReceiveStreamClosed)
    .then(receiveParameters(1, 1))
    .then(localClose)
    .expect(phase(s) == "Closed" and s.closedSource == "local" and
            s.closeCode == -1 and s.closeDetail == "local" and
            s.sendQuotaLost and s.recvStreamLost and safety)
    .then(peerClose(16))
    .expect(s.closedSource == "local" and s.closeCode == -1 and safety)
    .then(transportLost)
    .expect(s.closedSource == "local" and safety)

  run peerCloseTest = init
    .then(receiveParameters(1, 1))
    .then(insertSendQuota)
    .then(checkSendQuotaClosed)
    .then(peerClose(16))
    .expect(s.closedSource == "peer" and s.closeCode == 16 and
            s.closeDetail == "peer" and s.sendQuotaLost and safety)
    .then(localClose)
    .expect(s.closedSource == "peer" and s.closeCode == 16 and safety)

  run transportLostTest = init
    .then(insertReceiveStream)
    .then(checkReceiveStreamClosed)
    .then(transportLost)
    .expect(s.closedSource == "lost" and s.closeCode == -1 and
            s.closeDetail == "transport_lost" and s.recvStreamLost and safety)
}

// expect: ok
// mbt: modules::transport::qmux::session_state::model_based_tests::the_code_follows_every_trace_of_the_model --step traceStep
module qmux_session_current {
  import qmux_session(
    LOCAL_MAX_UNI = 2,
    MAX_PEER_INDEX = 2,
    MAX_STREAMS_CREDIT = 2,
    ENFORCE_STREAM_LIMIT = true,
    PROPAGATE_LOST = true,
  ).*
}

// expect: violation
module qmux_session_without_stream_limit {
  import qmux_session(
    LOCAL_MAX_UNI = 2,
    MAX_PEER_INDEX = 2,
    MAX_STREAMS_CREDIT = 2,
    ENFORCE_STREAM_LIMIT = false,
    PROPAGATE_LOST = true,
  ).*
}

// expect: violation
module qmux_session_without_lost_propagation {
  import qmux_session(
    LOCAL_MAX_UNI = 2,
    MAX_PEER_INDEX = 2,
    MAX_STREAMS_CREDIT = 2,
    ENFORCE_STREAM_LIMIT = true,
    PROPAGATE_LOST = false,
  ).*
}

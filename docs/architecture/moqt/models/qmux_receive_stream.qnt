// A model of one QMux receive stream (`QmuxReceiveStream`, `ReceiveShared`)
// and its accounting in `QmuxReceiveTask`
// (crates/moqt/src/modules/transport/qmux/qmux_receive_stream.rs,
//  crates/moqt/src/modules/transport/qmux/tasks/qmux_receive_task.rs,
//  crates/moqt/src/modules/transport/qmux/session_state.rs).
//
// Units are small bytes (WINDOW / CONN_WINDOW scaled down). The stream is a
// peer-initiated stream (the `MAX_STREAMS` slot release path); local streams
// have the same data path and never release a peer slot.
//
// - `push(offset, len, fin)`: `ReceiveShared::push` plus
//   `QmuxReceiveTask::account`. An unknown/ended stream is a StreamStateError;
//   a non-contiguous offset a ProtocolViolation; data past a known final size
//   or an inconsistent FIN a FinalSizeError; data past the advertised stream
//   window a FlowControlError. Those `shared.push` errors change no shared
//   field and close the session (receive task `fail`). The connection-window
//   check runs in `account` after `push` mutated the shared state; a violation
//   closes the session before `stream_ended` removes the map entry. When
//   `abandoned` (`dropped`) the bytes are counted, marked consumed and
//   `session.consumed(discarded)` releases connection credit. A FIN sets
//   `finalSize`; the stream ends when `finalSize == received`, removes itself
//   from `receive_streams`, and if it was already abandoned releases the peer
//   stream slot.
// - `reset(finalSize, code)`: `ReceiveShared::reset` plus `account`. An absent
//   map entry ignores the RESET_STREAM (RFC 9000 §3.1 allows a reset after
//   FIN); otherwise a smaller/conflicting final size is a FinalSizeError, a
//   final size past the advertised stream window is a FlowControlError (both
//   change no shared state and close the session), and a connection-window
//   violation closes the session after the shared state was updated but
//   before `stream_ended`. Otherwise it sets `finalSize`, `resetCode`,
//   `received = consumed = finalSize`, clears buffered chunks, ends/removes
//   the stream, releases connection credit (`withConnConsumed`), and releases
//   the peer slot if it was abandoned.
// - `read(k)`: `QmuxReceiveStream::poll_read`. A reset reads as `Reset(code)`;
//   buffered chunks advance `consumed` and may send `MAX_STREAM_DATA` at half
//   the window (`replenish` skips after a final size is known), then
//   `session.consumed` may raise `MAX_DATA` the same way. With no chunk it
//   yields EOF if `finalSize == received`, otherwise `ConnectionLost` after
//   `connectionLost`, otherwise Pending. The model keeps the state unchanged
//   for those no-state-change cases and records every read outcome in the
//   `lastRead`/`lastReadCode`/`lastReadBytes` ghosts (`none`, `data`, `reset`,
//   `eof`, `lost`, `pending`).
// - `stop(code)`: `QmuxReceiveStream::stop` sends STOP_SENDING once while the
//   stream has not ended. Sending the command after the session closed still
//   sets `stop_sent` before the ignored send error.
// - `dropHandle`: `QmuxReceiveStream::drop` sets `abandoned`, drains buffered
//   chunks into `consumed`/`session.consumed`, sends STOP_SENDING 0 if the
//   stream did not end and no stop was sent, or releases the peer slot once
//   the stream has ended.
// - `connectionLost`: `SessionState::set_closed` calls `connection_lost()` on
//   every shared stream still in `receive_streams`. A stream already ended
//   and removed from the map is not updated; its later reads still see EOF or
//   Reset before ConnectionLost.
//
// Switches:
// - RELEASE_ABANDONED: an abandoned (dropped) stream whose FIN or reset ends
//   it releases its peer stream slot (true in the code). Off, that release is
//   skipped.
// - RESET_WINDOW_CHECK: `ReceiveShared::reset` rejects a final size past the
//   advertised stream window (true in the code). Off, a reset can raise
//   `consumed` past `advertised`.
//
// Bounds: stream window 2, connection window 1 (CONN_WINDOW < STREAM_WINDOW so
// the connection-window error branches in `push` and `reset` are reachable
// within the stream window), total bytes up to 4, reads 1..2 bytes. `dropped`
// is both the handle dropped and the shared `abandoned` flag (`Drop` sets
// them in one step). `failed` stands for a protocol error that closed the
// session; `sessionClosed` also covers a clean connection loss.
// `peerReleased` is a counter ghost of `release_peer_stream` for this stream
// (at most once). `prevConnAdvertised` is a ghost of the pre-step
// `connAdvertised`, so the connection-credit replenishment rule (and a reset
// crediting the connection wrongly) is checked as an invariant.
//
// Check (from docs/architecture/moqt/models, Java 21+):
//   npx -y @informalsystems/quint@0.34.0 typecheck qmux_receive_stream.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main=qmux_receive_stream_current qmux_receive_stream.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main=qmux_receive_stream_current --invariant=safety --max-samples=10000 --max-steps=20 --seed=1 qmux_receive_stream.qnt
//   ./check.sh qmux_receive_stream.qnt
module qmux_receive_stream {
  const STREAM_WINDOW: int
  const CONN_WINDOW: int
  const MAX_TOTAL: int
  const RELEASE_ABANDONED: bool
  const RESET_WINDOW_CHECK: bool

  type State = {
    sessionClosed: bool,
    failed: bool,
    inMap: bool,
    received: int,
    consumed: int,
    advertised: int,
    advertisedAtFinal: int,
    finalSize: int,
    resetCode: int,
    chunks: int,
    dropped: bool,
    connectionLost: bool,
    stopSent: bool,
    stopCode: int,
    lastRead: str,
    lastReadCode: int,
    lastReadBytes: int,
    peerReleased: int,
    connReceived: int,
    connConsumed: int,
    connAdvertised: int,
    prevConnAdvertised: int,
  }

  var s: State

  pure def ended(st: State): bool =
    st.resetCode != -1 or (st.finalSize != -1 and st.finalSize == st.received)

  pure def minVal(a: int, b: int): int = if (a < b) a else b

  pure def withConnConsumed(st: State, bytes: int): State = {
    val consumed = st.connConsumed + bytes
    if (st.connAdvertised - minVal(consumed, st.connAdvertised) > CONN_WINDOW / 2)
      { ...st, connConsumed: consumed }
    else
      { ...st, connConsumed: consumed, connAdvertised: consumed + CONN_WINDOW }
  }

  action init = all {
    s' = {
      sessionClosed: false,
      failed: false,
      inMap: true,
      received: 0,
      consumed: 0,
      advertised: STREAM_WINDOW,
      advertisedAtFinal: -1,
      finalSize: -1,
      resetCode: -1,
      chunks: 0,
      dropped: false,
      connectionLost: false,
      stopSent: false,
      stopCode: -1,
      lastRead: "none",
      lastReadCode: -1,
      lastReadBytes: 0,
      peerReleased: 0,
      connReceived: 0,
      connConsumed: 0,
      connAdvertised: CONN_WINDOW,
      prevConnAdvertised: CONN_WINDOW,
    },
  }

  action push(offset: int, len: int, fin: bool): bool = {
    val end = offset + len
    val sizeBad = s.finalSize != -1 and
      (end > s.finalSize or (fin and end != s.finalSize))
    val flowBad = end > s.advertised
    val newFinal = if (fin) end else s.finalSize
    val endedNow = newFinal != -1 and newFinal == end
    val freed = endedNow and s.dropped and RELEASE_ABANDONED
    val afterStream = {
      ...s,
      received: end,
      finalSize: newFinal,
      advertisedAtFinal: if (s.finalSize == -1 and newFinal != -1)
        s.advertised else s.advertisedAtFinal,
      chunks: if (s.dropped) s.chunks else s.chunks + len,
      consumed: if (s.dropped) end else s.consumed,
    }
    val connReceived = s.connReceived + len
    val after =
      if (not(s.inMap)) { ...s, failed: true, sessionClosed: true }
      else if (offset != s.received) { ...s, failed: true, sessionClosed: true, connectionLost: true }
      else if (sizeBad) { ...s, failed: true, sessionClosed: true, connectionLost: true }
      else if (flowBad) { ...s, failed: true, sessionClosed: true, connectionLost: true }
      else if (connReceived > s.connAdvertised) {
        // `account` fails after `push` already mutated the shared state;
        // `stream_ended` and the peer-slot release have not run yet.
        {
          ...afterStream,
          connReceived: connReceived,
          failed: true,
          sessionClosed: true,
          connectionLost: true,
        }
      } else {
        val afterAccount = {
          ...afterStream,
          connReceived: connReceived,
          inMap: if (endedNow) false else s.inMap,
          peerReleased: s.peerReleased + (if (freed) 1 else 0),
        }
        if (s.dropped and len > 0)
          withConnConsumed(afterAccount, len)
        else afterAccount
      }
    all {
      not(s.failed), not(s.sessionClosed),
      0 <= offset and 0 <= len and len <= 2 and end <= MAX_TOTAL,
      s' = { ...after, prevConnAdvertised: s.connAdvertised },
    }
  }

  action reset(finalSize: int, errorCode: int): bool = {
    val sizeBad = finalSize < s.received or
      (s.finalSize != -1 and s.finalSize != finalSize)
    val flowBad = RESET_WINDOW_CHECK and finalSize > s.advertised
    val counted = finalSize - s.received
    val discarded = finalSize - s.consumed
    val afterStream = {
      ...s,
      received: finalSize,
      consumed: finalSize,
      finalSize: finalSize,
      advertisedAtFinal: if (s.finalSize == -1) s.advertised else s.advertisedAtFinal,
      resetCode: if (s.resetCode == -1) errorCode else s.resetCode,
      chunks: 0,
    }
    val connReceived = s.connReceived + counted
    val after =
      if (not(s.inMap)) s
      else if (sizeBad) { ...s, failed: true, sessionClosed: true, connectionLost: true }
      else if (flowBad) { ...s, failed: true, sessionClosed: true, connectionLost: true }
      else if (connReceived > s.connAdvertised) {
        {
          ...afterStream,
          connReceived: connReceived,
          failed: true,
          sessionClosed: true,
          connectionLost: true,
        }
      } else {
        val afterAccount = {
          ...afterStream,
          connReceived: connReceived,
          inMap: false,
          peerReleased: s.peerReleased +
            (if (s.dropped and RELEASE_ABANDONED) 1 else 0),
        }
        if (discarded > 0)
          withConnConsumed(afterAccount, discarded)
        else afterAccount
      }
    all {
      not(s.failed), not(s.sessionClosed),
      0 <= finalSize and finalSize <= MAX_TOTAL,
      0 <= errorCode and errorCode <= 7,
      s' = { ...after, prevConnAdvertised: s.connAdvertised },
    }
  }

  action read(k: int): bool = {
    val result =
      if (s.resetCode != -1) "reset"
      else if (s.chunks > 0) "data"
      else if (s.finalSize != -1 and s.finalSize == s.received) "eof"
      else if (s.connectionLost) "lost"
      else "pending"
    val after =
      if (s.resetCode != -1) s
      else if (s.chunks > 0) {
        val take = minVal(k, s.chunks)
        val newConsumed = s.consumed + take
        val newAdvertised = if (s.finalSize == -1 and
          s.advertised - newConsumed <= STREAM_WINDOW / 2)
          newConsumed + STREAM_WINDOW else s.advertised
        val afterStream = {
          ...s,
          chunks: s.chunks - take,
          consumed: newConsumed,
          advertised: newAdvertised,
        }
        withConnConsumed(afterStream, take)
      } else {
        // EOF (`finalSize == received`), ConnectionLost, or Pending.
        s
      }
    all {
      not(s.failed), not(s.dropped),
      1 <= k and k <= STREAM_WINDOW,
      s' = {
        ...after,
        prevConnAdvertised: s.connAdvertised,
        lastRead: result,
        lastReadCode: if (result == "reset") s.resetCode else -1,
        lastReadBytes: if (result == "data") minVal(k, s.chunks) else 0,
      },
    }
  }

  action stop(errorCode: int): bool = all {
    not(s.failed), not(s.dropped),
    0 <= errorCode and errorCode <= 7,
    if (s.stopSent or ended(s)) all {
      s' = { ...s, prevConnAdvertised: s.connAdvertised }
    } else all {
      s' = { ...s, stopSent: true, stopCode: errorCode,
        prevConnAdvertised: s.connAdvertised }
    },
  }

  action dropHandle: bool = {
    val discarded = s.chunks
    val afterDrain = {
      ...s,
      dropped: true,
      chunks: 0,
      consumed: s.consumed + discarded,
    }
    val afterConn = if (discarded > 0)
      withConnConsumed(afterDrain, discarded)
    else afterDrain
    val after =
      if (ended(afterConn)) {
        ...afterConn,
        peerReleased: s.peerReleased + (if (RELEASE_ABANDONED) 1 else 0)
      } else if (s.stopSent) afterConn
      else { ...afterConn, stopSent: true, stopCode: 0 }
    all {
      not(s.dropped),
      s' = { ...after, prevConnAdvertised: s.connAdvertised },
    }
  }

  action connectionLost: bool = all {
    not(s.sessionClosed),
    s' = {
      ...s,
      sessionClosed: true,
      connectionLost: s.connectionLost or s.inMap,
      prevConnAdvertised: s.connAdvertised,
    },
  }

  action stutter: bool = all {
    s' = { ...s, prevConnAdvertised: s.connAdvertised }
  }

  action step = any {
    nondet offset = 0.to(MAX_TOTAL).oneOf()
    nondet len = 0.to(2).oneOf()
    nondet fin = Set(false, true).oneOf()
    push(offset, len, fin),
    nondet finalSize = 0.to(MAX_TOTAL).oneOf()
    nondet errorCode = 0.to(2).oneOf()
    reset(finalSize, errorCode),
    nondet k = 1.to(STREAM_WINDOW).oneOf()
    read(k),
    nondet errorCode = 0.to(2).oneOf()
    stop(errorCode),
    dropHandle,
    connectionLost,
    stutter,
  }

  // Weighted for the model-based test: `stutter` is dropped; most steps push
  // at the received offset with short lengths or read anyway, a few resets
  // pick a final size within the advertised window, and the terminal actions
  // and failing inputs are gated to rare picks.
  action traceStep = {
    nondet gate = 0.to(127).oneOf()
    if (gate < 112) {
      any {
        nondet offset = Set(s.received).oneOf()
        nondet len = Set(1).oneOf()
        nondet fin = Set(false).oneOf()
        push(offset, len, fin),
        nondet offset = Set(s.received).oneOf()
        nondet len = Set(1).oneOf()
        nondet fin = Set(false).oneOf()
        push(offset, len, fin),
        nondet offset = Set(s.received).oneOf()
        nondet len = Set(1).oneOf()
        nondet fin = Set(false).oneOf()
        push(offset, len, fin),
        nondet offset = Set(s.received).oneOf()
        nondet len = Set(1).oneOf()
        nondet fin = Set(false).oneOf()
        push(offset, len, fin),
        nondet offset = Set(s.received).oneOf()
        nondet len = Set(0).oneOf()
        nondet fin = Set(false, true).oneOf()
        push(offset, len, fin),
        nondet offset = Set(s.received).oneOf()
        nondet len = 0.to(1).oneOf()
        nondet fin = Set(true).oneOf()
        push(offset, len, fin),
        nondet k = 1.to(STREAM_WINDOW).oneOf()
        read(k),
        nondet k = 1.to(STREAM_WINDOW).oneOf()
        read(k),
        nondet k = 1.to(STREAM_WINDOW).oneOf()
        read(k),
        nondet k = 1.to(STREAM_WINDOW).oneOf()
        read(k),
        nondet k = 1.to(STREAM_WINDOW).oneOf()
        read(k),
        nondet k = 1.to(STREAM_WINDOW).oneOf()
        read(k),
        nondet k = 1.to(STREAM_WINDOW).oneOf()
        read(k),
        nondet k = 1.to(STREAM_WINDOW).oneOf()
        read(k),
        nondet k = 1.to(STREAM_WINDOW).oneOf()
        read(k),
        nondet k = 1.to(STREAM_WINDOW).oneOf()
        read(k),
        nondet finalSize = s.received.to(minVal(s.advertised, MAX_TOTAL)).oneOf()
        nondet errorCode = 0.to(2).oneOf()
        reset(finalSize, errorCode),
        nondet finalSize = s.received.to(minVal(s.advertised, MAX_TOTAL)).oneOf()
        nondet errorCode = 0.to(2).oneOf()
        reset(finalSize, errorCode),
        nondet finalSize = s.received.to(minVal(s.advertised, MAX_TOTAL)).oneOf()
        nondet errorCode = 0.to(2).oneOf()
        reset(finalSize, errorCode),
        nondet finalSize = s.received.to(minVal(s.advertised, MAX_TOTAL)).oneOf()
        nondet errorCode = 0.to(2).oneOf()
        reset(finalSize, errorCode),
      }
    } else if (gate < 120) {
      any {
        nondet errorCode = 0.to(2).oneOf()
        stop(errorCode),
        dropHandle,
        connectionLost,
      }
    } else {
      any {
        nondet offset = 0.to(MAX_TOTAL).oneOf()
        nondet len = 0.to(2).oneOf()
        nondet fin = Set(false, true).oneOf()
        push(offset, len, fin),
        nondet finalSize = 0.to(MAX_TOTAL).oneOf()
        nondet errorCode = 0.to(2).oneOf()
        reset(finalSize, errorCode),
      }
    }
  }

  val streamInvariants: bool = and {
    0 <= s.received and s.received <= MAX_TOTAL,
    0 <= s.consumed and s.consumed <= s.received,
    s.chunks >= 0,
    (s.resetCode != -1 or s.dropped) implies s.chunks == 0,
    (s.resetCode == -1 and not(s.dropped)) implies
      s.chunks == s.received - s.consumed,
    s.finalSize == -1 or s.received <= s.finalSize,
    s.resetCode == -1 or s.finalSize != -1,
    (s.finalSize == -1) == (s.advertisedAtFinal == -1),
    s.finalSize == -1 or s.advertised == s.advertisedAtFinal,
    s.advertised >= STREAM_WINDOW,
    s.advertised >= s.consumed,
    not(s.failed) implies (s.inMap == not(ended(s))),
    0 <= s.peerReleased and s.peerReleased <= 1,
    not(s.failed) implies
      (s.peerReleased == (if (ended(s) and s.dropped) 1 else 0)),
    s.peerReleased > 0 implies ended(s),
    s.stopSent == (s.stopCode != -1),
    Set("none", "data", "reset", "eof", "lost", "pending").contains(s.lastRead),
    s.lastRead == "none" implies
      (s.lastReadCode == -1 and s.lastReadBytes == 0),
    s.lastRead == "reset" implies s.lastReadCode == s.resetCode,
    s.lastRead != "reset" implies s.lastReadCode == -1,
    s.lastRead != "data" implies s.lastReadBytes == 0,
    s.connectionLost implies (s.inMap or s.failed),
    s.failed implies s.sessionClosed,
  }

  val connectionInvariants: bool = and {
    0 <= s.connReceived and s.connReceived <= MAX_TOTAL,
    0 <= s.connConsumed and s.connConsumed <= s.connReceived,
    s.connReceived == s.received,
    not(s.failed) implies s.connConsumed == s.consumed,
    s.connAdvertised >= CONN_WINDOW,
    not(s.failed) implies s.connReceived <= s.connAdvertised,
    not(s.sessionClosed) implies
      s.connAdvertised - minVal(s.connConsumed, s.connAdvertised) > CONN_WINDOW / 2,
    // MAX_DATA only rises to `connConsumed + CONN_WINDOW`, and only when the
    // previous advertisement was within half a window of the new consumed
    // count.
    s.connAdvertised == s.prevConnAdvertised or
      (s.connAdvertised == s.connConsumed + CONN_WINDOW and
       s.prevConnAdvertised <= s.connConsumed + CONN_WINDOW / 2),
    s.sessionClosed implies (s.connectionLost or not(s.inMap)),
  }

  val safety: bool = streamInvariants and connectionInvariants

  // Data buffered, windows replenished at half, then FIN and drop.
  run readAndFinTest = init
    .then(push(0, 1, false))
    .expect(s.received == 1 and s.chunks == 1 and s.inMap and safety)
    .then(read(1))
    .expect(s.consumed == 1 and s.chunks == 0 and s.advertised == 3 and
            s.connAdvertised == 2 and safety)
    .then(push(1, 1, false))
    .expect(s.received == 2 and s.chunks == 1 and s.connReceived == 2 and safety)
    .then(read(1))
    .expect(s.consumed == 2 and s.chunks == 0 and s.advertised == 4 and
            s.connConsumed == 2 and s.connAdvertised == 3 and safety)
    .then(push(2, 1, true))
    .expect(not(s.inMap) and s.finalSize == 3 and s.chunks == 1 and
            s.peerReleased == 0 and safety)
    .then(dropHandle)
    .expect(s.dropped and s.consumed == 3 and s.chunks == 0 and
            s.peerReleased == 1 and s.stopCode == -1 and
            s.connConsumed == 3 and s.connAdvertised == 4 and safety)

  // A reset after FIN is ignored (stream already removed from the map), and
  // data on the ended stream is a StreamStateError that leaves shared state.
  run resetAfterFinIgnoredTest = init
    .then(push(0, 1, true))
    .expect(not(s.inMap) and s.finalSize == 1 and safety)
    .then(reset(2, 7))
    .expect(not(s.failed) and s.finalSize == 1 and s.resetCode == -1 and safety)
    .then(push(1, 1, false))
    .expect(s.failed and s.received == 1 and s.sessionClosed and safety)

  // A reset with a smaller final size is a FinalSizeError and changes neither
  // shared state nor the map.
  run resetFinalSizeErrorTest = init
    .then(push(0, 1, false))
    .then(reset(0, 7))
    .expect(s.failed and s.received == 1 and s.chunks == 1 and s.inMap and
            s.connectionLost and safety)

  // Out-of-order push and flow-control errors fail the session without
  // touching the shared stream state.
  run pushProtocolErrorTest = init
    .then(push(1, 1, false))
    .expect(s.failed and s.received == 0 and s.chunks == 0 and safety)
  run pushFlowControlErrorTest = init
    .then(push(0, 1, false))
    .then(push(1, 2, false))
    .expect(s.failed and s.received == 1 and s.chunks == 1 and s.inMap and safety)

  // A push within the stream window but past the connection window fails
  // `account` after the shared stream state was updated, before
  // `stream_ended` removes the entry or releases the slot.
  run pushBeyondConnWindowTest = init
    .then(push(0, 2, false))
    .expect(s.failed and s.sessionClosed and s.connectionLost and
            s.received == 2 and s.chunks == 2 and s.inMap and
            s.connReceived == 2 and safety)

  // Dropping a live reader sets abandoned and sends STOP_SENDING 0; a later
  // FIN releases the peer slot once. The bytes are discarded and counted.
  run dropThenFinTest = init
    .then(push(0, 1, false))
    .then(stop(7))
    .expect(s.stopSent and s.stopCode == 7 and safety)
    .then(dropHandle)
    .expect(s.dropped and s.chunks == 0 and s.consumed == 1 and
            s.inMap and s.stopCode == 7 and safety)
    .then(push(1, 1, true))
    .expect(not(s.inMap) and s.peerReleased == 1 and s.consumed == 2 and
            s.connConsumed == 2 and safety)

  // A dropped reader without an earlier stop sends STOP_SENDING 0 on Drop.
  run dropSendsStopTest = init
    .then(push(0, 1, false))
    .then(dropHandle)
    .expect(s.dropped and s.stopSent and s.stopCode == 0 and safety)

  // A peer reset of a live stream ends it without releasing the slot until
  // the handle is dropped, and reads before the drop see Reset.
  run resetLiveTest = init
    .then(push(0, 1, false))
    .then(reset(1, 7))
    .expect(not(s.inMap) and s.resetCode == 7 and s.consumed == 1 and
            s.received == 1 and s.chunks == 0 and s.peerReleased == 0 and
            s.advertised == STREAM_WINDOW and safety)
    .then(read(1))
    .expect(s.consumed == 1 and s.resetCode == 7 and safety)
    .then(dropHandle)
    .expect(s.peerReleased == 1 and safety)

  // A reset final size past the advertised stream window is a
  // FlowControlError: it changes no shared state and closes the session.
  run resetPastStreamWindowTest = init
    .then(push(0, 1, false))
    .then(reset(3, 7))
    .expect(s.failed and s.sessionClosed and s.connectionLost and
            s.received == 1 and s.consumed == 0 and s.chunks == 1 and
            s.inMap and s.resetCode == -1 and s.finalSize == -1 and safety)

  // A reset whose final size equals the advertised stream window is accepted
  // and releases connection credit.
  run resetAtStreamWindowTest = init
    .then(push(0, 1, false))
    .then(dropHandle)
    .expect(s.dropped and s.consumed == 1 and s.advertised == STREAM_WINDOW and
            s.connAdvertised == 2 and safety)
    .then(reset(2, 7))
    .expect(not(s.inMap) and s.resetCode == 7 and s.consumed == 2 and
            s.received == 2 and s.finalSize == 2 and s.chunks == 0 and
            s.advertised == STREAM_WINDOW and s.peerReleased == 1 and
            s.connConsumed == 2 and s.connAdvertised == 3 and safety)

  // A reset final size within the stream window but past the connection
  // window fails `account` after the shared stream state was updated, before
  // `stream_ended` removes the entry or releases the slot.
  run resetBeyondConnWindowTest = init
    .then(reset(2, 7))
    .expect(s.failed and s.sessionClosed and s.connectionLost and
            s.received == 2 and s.consumed == 2 and s.finalSize == 2 and
            s.resetCode == 7 and s.chunks == 0 and s.inMap and
            s.connReceived == 2 and s.connConsumed == 0 and safety)

  // Connection loss wakes a buffered reader: it can read the buffered bytes
  // and then sees ConnectionLost; a stream that already ended is no longer in
  // the map and does not get the flag.
  run connectionLostTest = init
    .then(push(0, 1, false))
    .then(connectionLost)
    .expect(s.sessionClosed and s.connectionLost and s.inMap and safety)
    .then(read(1))
    .expect(s.chunks == 0 and s.consumed == 1 and s.connectionLost and safety)
    .then(read(1))
    .expect(s.consumed == 1 and s.connectionLost and safety)
  run endedBeforeLossTest = init
    .then(push(0, 1, true))
    .then(connectionLost)
    .expect(s.sessionClosed and not(s.connectionLost) and not(s.inMap) and safety)
}

// expect: ok
// mbt: modules::transport::qmux::qmux_receive_stream::model_based_tests::the_code_follows_every_trace_of_the_model --step traceStep
module qmux_receive_stream_current {
  import qmux_receive_stream(
    STREAM_WINDOW = 2,
    CONN_WINDOW = 1,
    MAX_TOTAL = 4,
    RELEASE_ABANDONED = true,
    RESET_WINDOW_CHECK = true,
  ).*
}

// expect: violation
module qmux_receive_stream_without_abandoned_release {
  import qmux_receive_stream(
    STREAM_WINDOW = 2,
    CONN_WINDOW = 1,
    MAX_TOTAL = 4,
    RELEASE_ABANDONED = false,
    RESET_WINDOW_CHECK = true,
  ).*
}

// expect: violation
module qmux_receive_stream_without_reset_window_check {
  import qmux_receive_stream(
    STREAM_WINDOW = 2,
    CONN_WINDOW = 1,
    MAX_TOTAL = 4,
    RELEASE_ABANDONED = true,
    RESET_WINDOW_CHECK = false,
  ).*
}

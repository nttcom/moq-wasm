// A model of `QmuxSendStream`, `SendQuota` and the per-stream send-task state
// (crates/moqt/src/modules/transport/qmux/qmux_send_stream.rs,
//  crates/moqt/src/modules/transport/qmux/session_state.rs,
//  crates/moqt/src/modules/transport/qmux/tasks/qmux_send_task.rs,
//  crates/moqt/src/modules/transport/qmux/tasks/qmux_receive_task.rs).
//
// One stream, scaled byte units: STREAM_SEND_QUEUE_LIMIT=2, peer initial
// stream/connection credit 1, max grants 3. The model starts after the send
// task has received peer parameters and `OpenSendStream` for the stream.
//
// - `sendCall(n)`: `QmuxSendStream::send`. An ended sender returns
//   `ClosedStream` even for n=0; n=0 otherwise loops zero times and returns
//   Ok before checking quota. For n>0 `reserve` first checks `stopped`
//   (`Stopped { Some(code) }`) then `connection_lost` (`ConnectionLost`),
//   reserves up to local free quota (`QUEUE_LIMIT - quota.queued`), sends a
//   `Command::Data` chunk (queued immediately into `stream.queue` in this
//   model), and awaits when free is zero (`pendingRemaining`). A stopped/lost
//   send returns an error with bytes already reserved earlier in the same call
//   left reserved. If the command channel is closed after reserve, the
//   reserved bytes are not released and the call returns ConnectionLost.
// - `wakeSend`: the same reserve continuation after the suspended send is
//   notified (`release`/`stopped`/`connection_lost`).
// - `close`: `QmuxSendStream::close` rejects an ended sender; sets
//   `ended=true` and sends `Command::Finish` (which marks `finPending` when
//   the stream is still present; failure returns ConnectionLost).
// - `reset(code)`: rejects only a sender that was already reset, so a closed
//   one can still be abandoned. Sets `ended=true` and sends `Command::Reset`;
//   if the command channel is open and the stream is still present,
//   `reset_stream` removes the stream/quota and records
//   `ResetStream { final_size: offset, error_code }`. Once the FIN is in a
//   record (`finishing` or `finSent`) nothing more is sent.
// - `senderDrop`: `Drop` resets an unfinished sender with code 0; a closed
//   sender is just dropped. API borrow rules make drop/close/reset/poll
//   happen only with no send continuation pending.
// - `pollStopped`: `QmuxSendStream::poll_stopped` observation. A peer stop
//   code is returned first; otherwise a reset sender, a lost connection or a
//   written FIN returns None, and anything else is Pending, a closed sender
//   whose FIN is not written yet included (`Session::close` waits on it).
// - `receiveStop(code)`: `QmuxReceiveTask` handles STOP_SENDING: if the send
//   quota is still in `send_quotas` (the stream is present, or its FIN is
//   being written), `SendQuota::stopped(code)` sets the code and zeroes
//   `quota.queued` (the queued bytes in the send task stay until `wake`
//   resets the stream).
// - `grantStreamCredit(maximum)` / `grantConnCredit(maximum)`: receive
//   MAX_STREAM_DATA raises `quota.peer_limit`; MAX_DATA raises
//   `session.peer_max_data`. Both are max-updates.
// - `wake`: a send-task refresh copies `session.peer_max_data` into
//   `peerMaxData` and `quota.peer_limit` into `maxStreamData`, and when the
//   stream's quota is stopped, `reset_stream` removes the stream/quota and
//   records ResetStream with `final_size = offset` (the RFC 9000 §3.5 answer
//   to STOP_SENDING).
// - `transmit(k)`: `append_stream_data` sends up to the stream and
//   connection credit, releases the local send quota for k bytes (saturating
//   at zero, like `SendQuota::release`), and when it drains the queue with
//   `finPending` emits FIN in the same frame and removes the stream; its quota
//   stays in `send_quotas` (`finishing`) until the record is written.
//   `append_stream_data` does not check `stopped`, so a STOP_SENDING that
//   lands between `refresh` and `build_record` still lets queued bytes out.
//   `transmitFin` sends FIN for an already empty queue with no credit
//   requirement.
// - `written`: the record holding the FIN was written to the transport; the
//   quota is removed and marked `fin_written` (ghost `finSent`).
// - `connectionLost`: `SessionState::set_closed` marks every send quota still
//   in `send_quotas` as `connection_lost`, one whose FIN is being written
//   included, and the send task stops (stream map dropped). A pending send
//   wakes with ConnectionLost; a already-stopped quota still reports stopped
//   first.
//
// Bounds: one stream, bytes 0..3, queue/quota 0..2, pending send 0..2 bytes.
// `lastSendResult` and `lastPollStopped` (-2 Pending, -1 None, >=0 code) are
// independent observations of return values; `pollStoppedAt`, `pollResetAt`,
// `pollLostAt` and `pollFinAt` snapshot the inputs `pollStopped` read,
// and an invariant recomputes the expected observation from that snapshot.
// `resetFinalSize` (-1 none) is the ghost ResetStream final size.
//
// Switches:
// - RESPECT_CONN_CREDIT (guard): `transmit` stops at `peer_max_data`.
//   Off, it can send past connection credit.
//
// Check (from docs/architecture/moqt/models, Java 21+):
//   npx -y @informalsystems/quint@0.34.0 typecheck qmux_send_stream.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main=qmux_send_stream_current qmux_send_stream.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main=qmux_send_stream_current --invariant=safety --max-samples=10000 --max-steps=20 --seed=1 qmux_send_stream.qnt
//   npx -y @informalsystems/quint@0.34.0 verify --backend=tlc --main=qmux_send_stream_current --invariant=safety qmux_send_stream.qnt
module qmux_send_stream {
  const QUEUE_LIMIT: int
  const STREAM_INITIAL: int
  const CONN_INITIAL: int
  const STREAM_MAX_CREDIT: int
  const CONN_MAX_CREDIT: int
  const RESPECT_CONN_CREDIT: bool

  type State = {
    handleAlive: bool,
    ended: bool,
    reserveQueued: int,
    quotaStopped: int,
    quotaLost: bool,
    channelOpen: bool,
    pendingRemaining: int,
    streamPresent: bool,
    offset: int,
    queue: int,
    maxStreamData: int,
    peerLimit: int,
    finPending: bool,
    sentTotal: int,
    peerMaxData: int,
    sessionPeerMaxData: int,
    lastSendResult: str,
    lastPollStopped: int,
    pollStoppedAt: int,
    pollResetAt: bool,
    pollLostAt: bool,
    pollFinAt: bool,
    resetCalled: bool,
    resetFinalSize: int,
    finishing: bool,
    finSent: bool,
  }

  var s: State

  pure def minVal(a: int, b: int): int = if (a < b) a else b
  pure def maxVal(a: int, b: int): int = if (a > b) a else b

  action init = all {
    s' = {
      handleAlive: true,
      ended: false,
      reserveQueued: 0,
      quotaStopped: -1,
      quotaLost: false,
      channelOpen: true,
      pendingRemaining: 0,
      streamPresent: true,
      offset: 0,
      queue: 0,
      maxStreamData: STREAM_INITIAL,
      peerLimit: STREAM_INITIAL,
      finPending: false,
      sentTotal: 0,
      peerMaxData: CONN_INITIAL,
      sessionPeerMaxData: CONN_INITIAL,
      lastSendResult: "none",
      lastPollStopped: -2,
      pollStoppedAt: -1,
      pollResetAt: false,
      pollLostAt: false,
      pollFinAt: false,
      resetCalled: false,
      resetFinalSize: -1,
      finishing: false,
      finSent: false,
    },
  }

  action sendCall(n: int): bool = {
    val free = QUEUE_LIMIT - s.reserveQueued
    val reserved = minVal(free, n)
    val remaining = n - reserved
    val afterReserveQueues = {
      ...s,
      reserveQueued: s.reserveQueued + reserved,
      queue: if (s.streamPresent) s.queue + reserved else s.queue,
      pendingRemaining: remaining,
      lastSendResult: if (remaining == 0) "ok" else "pending",
    }
    all {
      s.handleAlive, s.pendingRemaining == 0,
      0 <= n and n <= QUEUE_LIMIT,
      if (s.ended) all {
        s' = { ...s, lastSendResult: "closed" }
      } else if (n == 0) all {
        s' = { ...s, lastSendResult: "ok" }
      } else if (s.quotaStopped != -1) all {
        s' = { ...s, lastSendResult: "stopped" }
      } else if (s.quotaLost) all {
        s' = { ...s, lastSendResult: "lost" }
      } else if (free == 0) all {
        s' = { ...s, pendingRemaining: n, lastSendResult: "pending" }
      } else if (not(s.channelOpen)) all {
        // Command::Data fails after reserve; the reserved quota is not undone.
        s' = {
          ...s,
          reserveQueued: s.reserveQueued + reserved,
          pendingRemaining: 0,
          lastSendResult: "lost",
        }
      } else all {
        s' = afterReserveQueues
      },
    }
  }

  action wakeSend: bool = {
    val free = QUEUE_LIMIT - s.reserveQueued
    val remaining = s.pendingRemaining
    val reserved = minVal(free, remaining)
    val afterReserveQueues = {
      ...s,
      reserveQueued: s.reserveQueued + reserved,
      queue: if (s.streamPresent) s.queue + reserved else s.queue,
      pendingRemaining: remaining - reserved,
      lastSendResult: if (remaining - reserved == 0) "ok" else "pending",
    }
    all {
      s.handleAlive, s.pendingRemaining > 0,
      if (s.quotaStopped != -1) all {
        s' = { ...s, pendingRemaining: 0, lastSendResult: "stopped" }
      } else if (s.quotaLost) all {
        s' = { ...s, pendingRemaining: 0, lastSendResult: "lost" }
      } else if (free == 0) all {
        s' = { ...s, lastSendResult: "pending" }
      } else if (not(s.channelOpen)) all {
        s' = {
          ...s,
          reserveQueued: s.reserveQueued + reserved,
          pendingRemaining: 0,
          lastSendResult: "lost",
        }
      } else all {
        s' = afterReserveQueues
      },
    }
  }

  action close: bool = all {
    s.handleAlive, s.pendingRemaining == 0,
    if (s.ended) all {
      s' = { ...s, lastSendResult: "closed" }
    } else if (not(s.channelOpen)) all {
      s' = { ...s, ended: true, lastSendResult: "lost" }
    } else all {
      s' = {
        ...s,
        ended: true,
        finPending: if (s.streamPresent) true else s.finPending,
        lastSendResult: "ok",
      }
    },
  }

  action reset(errorCode: int): bool = all {
    s.handleAlive, s.pendingRemaining == 0,
    0 <= errorCode and errorCode <= 7,
    if (s.resetCalled) all {
      s' = { ...s, lastSendResult: "closed" }
    } else if (not(s.channelOpen)) all {
      s' = { ...s, ended: true, resetCalled: true, lastSendResult: "lost" }
    } else if (s.streamPresent) all {
      s' = {
        ...s,
        ended: true,
        resetCalled: true,
        streamPresent: false,
        queue: 0,
        finPending: false,
        reserveQueued: 0,
        resetFinalSize: s.offset,
        lastSendResult: "ok",
      }
    } else all {
      s' = { ...s, ended: true, resetCalled: true, lastSendResult: "ok" }
    },
  }

  action senderDrop: bool = all {
    s.handleAlive, s.pendingRemaining == 0,
    if (not(s.ended) and s.channelOpen and s.streamPresent) all {
      s' = {
        ...s,
        handleAlive: false,
        ended: true,
        streamPresent: false,
        queue: 0,
        finPending: false,
        reserveQueued: 0,
        resetFinalSize: s.offset,
      }
    } else all {
      s' = { ...s, handleAlive: false, ended: true }
    },
  }

  action pollStopped: bool = {
    val result = if (s.quotaStopped != -1) s.quotaStopped
      else if (s.resetCalled or s.quotaLost or s.finSent) -1
      else -2
    all {
      s.handleAlive, s.pendingRemaining == 0,
      s' = {
        ...s,
        lastPollStopped: result,
        pollStoppedAt: s.quotaStopped,
        pollResetAt: s.resetCalled,
        pollLostAt: s.quotaLost,
        pollFinAt: s.finSent,
      },
    }
  }

  action receiveStop(errorCode: int): bool = all {
    s.channelOpen,
    0 <= errorCode and errorCode <= 7,
    if (s.streamPresent or s.finishing) all {
      s' = {
        ...s,
        quotaStopped: errorCode,
        reserveQueued: 0,
      }
    } else all {
      s' = s
    },
  }

  action grantStreamCredit(maximum: int): bool = all {
    s.channelOpen,
    0 <= maximum and maximum <= STREAM_MAX_CREDIT,
    if (s.streamPresent or s.finishing) all {
      s' = { ...s, peerLimit: maxVal(s.peerLimit, maximum) }
    } else all {
      s' = s
    },
  }

  action grantConnCredit(maximum: int): bool = all {
    s.channelOpen,
    0 <= maximum and maximum <= CONN_MAX_CREDIT,
    s' = { ...s, sessionPeerMaxData: maxVal(s.sessionPeerMaxData, maximum) },
  }

  action wake: bool = {
    val refreshed = {
      ...s,
      peerMaxData: maxVal(s.peerMaxData, s.sessionPeerMaxData),
      maxStreamData: if (s.streamPresent)
        maxVal(s.maxStreamData, s.peerLimit) else s.maxStreamData,
    }
    all {
      s.channelOpen,
      if (s.streamPresent and s.quotaStopped != -1) all {
        s' = {
          ...refreshed,
          streamPresent: false,
          queue: 0,
          finPending: false,
          reserveQueued: 0,
          resetFinalSize: s.offset,
        }
      } else all {
        s' = refreshed
      },
    }
  }

  action transmit(k: int): bool = {
    val connCredit = if (RESPECT_CONN_CREDIT)
      s.peerMaxData - s.sentTotal
      else 100
    val streamCredit = s.maxStreamData - s.offset
    val sendable = minVal(s.queue, minVal(streamCredit, connCredit))
    val newQueue = s.queue - k
    val afterSend = {
      ...s,
      queue: newQueue,
      offset: s.offset + k,
      sentTotal: s.sentTotal + k,
      reserveQueued: maxVal(0, s.reserveQueued - k),
    }
    all {
      s.channelOpen, s.streamPresent,
      s.queue > 0, s.offset < s.maxStreamData,
      (not(RESPECT_CONN_CREDIT) or s.sentTotal < s.peerMaxData),
      1 <= k and k <= sendable,
      if (newQueue == 0 and s.finPending) all {
        s' = { ...afterSend, streamPresent: false, finPending: false, finishing: true }
      } else all {
        s' = afterSend
      },
    }
  }

  action transmitFin: bool = all {
    s.channelOpen, s.streamPresent,
    s.queue == 0, s.finPending,
    s' = { ...s, streamPresent: false, finPending: false, finishing: true },
  }

  action written: bool = all {
    s.channelOpen, s.finishing,
    s' = { ...s, finishing: false, finSent: true },
  }

  action connectionLost: bool = all {
    s.channelOpen,
    s' = {
      ...s,
      channelOpen: false,
      quotaLost: s.quotaLost or s.streamPresent or s.finishing,
      finishing: false,
      streamPresent: false,
      queue: 0,
      finPending: false,
    },
  }

  action stutter: bool = all { s' = s }

  action step = any {
    nondet n = 0.to(QUEUE_LIMIT).oneOf()
    sendCall(n),
    wakeSend,
    close,
    nondet code = 0.to(2).oneOf()
    reset(code),
    senderDrop,
    pollStopped,
    nondet code = 0.to(2).oneOf()
    receiveStop(code),
    nondet maximum = 0.to(STREAM_MAX_CREDIT).oneOf()
    grantStreamCredit(maximum),
    nondet maximum = 0.to(CONN_MAX_CREDIT).oneOf()
    grantConnCredit(maximum),
    wake,
    nondet k = 1.to(QUEUE_LIMIT).oneOf()
    transmit(k),
    transmitFin,
    written,
    connectionLost,
    stutter,
  }

  // Weighted for the model-based test: `stutter` is dropped; sends, wakeups,
  // transmits and credit grants dominate so blocked sends resume and repeat,
  // while the closing actions (`close`, `reset`, `senderDrop`,
  // `connectionLost`) are gated to a rare pick.
  action traceStep = {
    nondet gate = 0.to(15).oneOf()
    if (gate != 0) {
      any {
        nondet n = 0.to(QUEUE_LIMIT).oneOf()
        sendCall(n),
        nondet n = Set(1).oneOf()
        sendCall(n),
        nondet n = Set(1).oneOf()
        sendCall(n),
        nondet n = Set(1).oneOf()
        sendCall(n),
        nondet n = Set(2).oneOf()
        sendCall(n),
        nondet n = Set(2).oneOf()
        sendCall(n),
        wakeSend,
        wakeSend,
        wakeSend,
        wakeSend,
        wakeSend,
        wakeSend,
        nondet k = 1.to(QUEUE_LIMIT).oneOf()
        transmit(k),
        nondet k = 1.to(QUEUE_LIMIT).oneOf()
        transmit(k),
        nondet k = 1.to(QUEUE_LIMIT).oneOf()
        transmit(k),
        nondet k = 1.to(QUEUE_LIMIT).oneOf()
        transmit(k),
        nondet k = 1.to(QUEUE_LIMIT).oneOf()
        transmit(k),
        nondet k = 1.to(QUEUE_LIMIT).oneOf()
        transmit(k),
        nondet k = 1.to(QUEUE_LIMIT).oneOf()
        transmit(k),
        nondet k = 1.to(QUEUE_LIMIT).oneOf()
        transmit(k),
        wake,
        wake,
        wake,
        nondet maximum = 0.to(STREAM_MAX_CREDIT).oneOf()
        grantStreamCredit(maximum),
        nondet maximum = 0.to(STREAM_MAX_CREDIT).oneOf()
        grantStreamCredit(maximum),
        nondet maximum = 0.to(CONN_MAX_CREDIT).oneOf()
        grantConnCredit(maximum),
        nondet maximum = 0.to(CONN_MAX_CREDIT).oneOf()
        grantConnCredit(maximum),
        pollStopped,
        transmitFin,
        transmitFin,
        transmitFin,
        transmitFin,
        transmitFin,
        transmitFin,
        written,
        written,
        written,
        written,
        nondet code = 0.to(2).oneOf()
        receiveStop(code),
      }
    } else {
      any {
        close,
        nondet code = 0.to(2).oneOf()
        reset(code),
        senderDrop,
        connectionLost,
      }
    }
  }

  val queueInvariants: bool = and {
    0 <= s.offset and s.offset <= s.maxStreamData,
    s.maxStreamData <= STREAM_MAX_CREDIT,
    s.offset <= s.sentTotal and s.sentTotal <= s.peerMaxData,
    s.peerMaxData <= CONN_MAX_CREDIT,
    s.sentTotal == s.offset,
    0 <= s.queue and s.queue <= QUEUE_LIMIT,
    0 <= s.reserveQueued and s.reserveQueued <= QUEUE_LIMIT,
    (s.streamPresent and s.quotaStopped == -1) implies
      s.reserveQueued == s.queue,
    s.quotaStopped != -1 implies s.reserveQueued == 0,
    s.streamPresent implies s.channelOpen,
    not(s.streamPresent) implies (s.queue == 0 and not(s.finPending)),
    s.finSent implies not(s.streamPresent),
    s.finishing implies (not(s.streamPresent) and not(s.finSent) and s.channelOpen),
    not(s.finSent) or s.resetFinalSize == -1,
    s.resetFinalSize == -1 or
      (s.resetFinalSize == s.offset and not(s.streamPresent)),
    STREAM_INITIAL <= s.peerLimit and s.peerLimit <= STREAM_MAX_CREDIT,
    STREAM_INITIAL <= s.maxStreamData and
      s.maxStreamData <= STREAM_MAX_CREDIT,
    s.maxStreamData <= s.peerLimit,
    CONN_INITIAL <= s.peerMaxData and s.peerMaxData <= CONN_MAX_CREDIT,
    s.peerMaxData <= s.sessionPeerMaxData and
      s.sessionPeerMaxData <= CONN_MAX_CREDIT,
    0 <= s.pendingRemaining and s.pendingRemaining <= QUEUE_LIMIT,
    not(s.handleAlive) implies s.pendingRemaining == 0,
    s.quotaStopped >= -1 and s.quotaStopped <= 7,
    Set("none", "ok", "closed", "stopped", "lost", "pending").contains(s.lastSendResult),
    s.lastPollStopped ==
      if (s.pollStoppedAt != -1) s.pollStoppedAt
      else if (s.pollResetAt or s.pollLostAt or s.pollFinAt) -1
      else -2,
  }

  val safety: bool = queueInvariants

  // Local quota fills, suspends a send, resumes after transmission releases
  // quota and both peer credits rise.
  run creditAndResumeTest = init
    .then(grantStreamCredit(3))
    .then(grantConnCredit(3))
    .then(wake)
    .expect(s.maxStreamData == 3 and s.peerMaxData == 3 and safety)
    .then(sendCall(2))
    .expect(s.reserveQueued == 2 and s.queue == 2 and s.lastSendResult == "ok" and safety)
    .then(sendCall(1))
    .expect(s.pendingRemaining == 1 and s.lastSendResult == "pending" and safety)
    .then(transmit(2))
    .expect(s.offset == 2 and s.queue == 0 and s.reserveQueued == 0 and safety)
    .then(wakeSend)
    .expect(s.pendingRemaining == 0 and s.queue == 1 and s.lastSendResult == "ok" and safety)
    .then(transmit(1))
    .expect(s.offset == 3 and s.queue == 0 and s.sentTotal == 3 and safety)

  // Send waits for stream and connection credit; MAX_STREAM_DATA / MAX_DATA
  // only take effect in the send task after `wake`.
  run windowBlockingTest = init
    .then(sendCall(2))
    .then(transmit(1))
    .expect(s.offset == 1 and s.queue == 1 and s.reserveQueued == 1 and safety)
    .then(grantStreamCredit(3))
    .expect(s.peerLimit == 3 and s.maxStreamData == 1 and safety)
    .then(wake)
    .expect(s.maxStreamData == 3 and safety)
    .then(sendCall(1))
    .expect(s.queue == 2 and s.reserveQueued == 2 and safety)
    .then(grantConnCredit(3))
    .then(wake)
    .expect(s.peerMaxData == 3 and safety)
    .then(transmit(1))
    .expect(s.offset == 2 and s.queue == 1 and safety)
    .then(transmit(1))
    .expect(s.offset == 3 and s.queue == 0 and safety)

  // Closing marks FIN pending; sends after close return ClosedStream; the
  // queued byte is sent with FIN and removes the stream/quota.
  run finTest = init
    .then(sendCall(1))
    .expect(s.queue == 1 and s.lastSendResult == "ok" and safety)
    .then(close)
    .expect(s.ended and s.finPending and s.lastSendResult == "ok" and safety)
    .then(sendCall(1))
    .expect(s.lastSendResult == "closed" and s.queue == 1 and safety)
    .then(transmit(1))
    .expect(not(s.streamPresent) and s.finishing and s.offset == 1 and s.queue == 0 and safety)
    .then(pollStopped)
    .expect(s.lastPollStopped == -2 and safety)
    .then(written)
    .expect(s.finSent and safety)
    .then(pollStopped)
    .expect(s.lastPollStopped == -1 and safety)
    .then(senderDrop)
    .expect(not(s.handleAlive) and s.resetFinalSize == -1 and safety)

  // A sender reset drops queued bytes and emits RESET_STREAM with final_size
  // equal to the bytes already written.
  run resetTest = init
    .then(grantStreamCredit(2))
    .then(wake)
    .then(sendCall(1))
    .then(transmit(1))
    .expect(s.offset == 1 and safety)
    .then(sendCall(1))
    .expect(s.queue == 1 and safety)
    .then(reset(7))
    .expect(s.ended and not(s.streamPresent) and s.resetFinalSize == 1 and
            s.queue == 0 and s.reserveQueued == 0 and s.lastSendResult == "ok" and safety)
    .then(sendCall(1))
    .expect(s.lastSendResult == "closed" and safety)

  // A closed sender can still be reset: before its FIN is in a record, the
  // queued byte is dropped and RESET_STREAM sent; after, nothing is.
  run resetAfterCloseTest = init
    .then(sendCall(1))
    .then(close)
    .then(reset(7))
    .expect(not(s.streamPresent) and s.resetFinalSize == 0 and s.queue == 0 and
            s.reserveQueued == 0 and s.lastSendResult == "ok" and safety)
    .then(pollStopped)
    .expect(s.lastPollStopped == -1 and safety)
    .then(reset(7))
    .expect(s.lastSendResult == "closed" and safety)

  run resetWhileFinishingTest = init
    .then(sendCall(1))
    .then(close)
    .then(transmit(1))
    .then(reset(7))
    .expect(s.finishing and s.resetFinalSize == -1 and s.lastSendResult == "ok" and safety)
    .then(written)
    .expect(s.finSent and s.resetFinalSize == -1 and safety)

  // STOP_SENDING wakes a pending send with Stopped{Some(code)} first; a
  // transmit that lands before the send task's next refresh still sends the
  // queued bytes, and the refresh emits RESET_STREAM with final_size at the
  // current offset.
  run stopTest = init
    .then(grantStreamCredit(2))
    .then(grantConnCredit(2))
    .then(wake)
    .then(sendCall(2))
    .then(transmit(1))
    .expect(s.offset == 1 and s.queue == 1 and safety)
    .then(receiveStop(7))
    .expect(s.quotaStopped == 7 and s.reserveQueued == 0 and
            s.queue == 1 and s.streamPresent and safety)
    .then(sendCall(1))
    .expect(s.lastSendResult == "stopped" and s.queue == 1 and safety)
    .then(pollStopped)
    .expect(s.lastPollStopped == 7 and safety)
    .then(transmit(1))
    .expect(s.offset == 2 and s.queue == 0 and s.reserveQueued == 0 and
            s.streamPresent and safety)
    .then(wake)
    .expect(not(s.streamPresent) and s.resetFinalSize == 2 and s.queue == 0 and safety)
    .then(pollStopped)
    .expect(s.lastPollStopped == 7 and safety)

  // Connection loss drops the send-task stream without FIN/Reset; a pending
  // send wakes with ConnectionLost.
  run connectionLostTest = init
    .then(sendCall(2))
    .then(sendCall(1))
    .expect(s.pendingRemaining == 1 and safety)
    .then(connectionLost)
    .expect(not(s.channelOpen) and s.quotaLost and not(s.streamPresent) and
            s.lastSendResult == "pending" and safety)
    .then(wakeSend)
    .expect(s.pendingRemaining == 0 and s.lastSendResult == "lost" and
            s.resetFinalSize == -1 and not(s.finSent) and safety)
    .then(sendCall(1))
    .expect(s.lastSendResult == "lost" and safety)

  // A connection lost while the FIN is being written ends the wait.
  run lostWhileFinishingTest = init
    .then(sendCall(1))
    .then(close)
    .then(transmit(1))
    .then(connectionLost)
    .expect(s.quotaLost and not(s.finishing) and not(s.finSent) and safety)
    .then(pollStopped)
    .expect(s.lastPollStopped == -1 and safety)

  // Dropping an unfinished sender sends ResetStream with code 0 and
  // final_size at its current offset.
  run dropTest = init
    .then(sendCall(1))
    .then(senderDrop)
    .expect(not(s.handleAlive) and s.ended and not(s.streamPresent) and
            s.resetFinalSize == 0 and s.queue == 0 and safety)

  // A stop after the stream already finished is ignored because the quota is
  // no longer in the session map.
  run stopAfterFinIgnoredTest = init
    .then(sendCall(1))
    .then(close)
    .then(transmit(1))
    .then(written)
    .expect(not(s.streamPresent) and s.finSent and safety)
    .then(receiveStop(7))
    .expect(s.quotaStopped == -1 and s.resetFinalSize == -1 and safety)
}

// expect: ok
// mbt: modules::transport::qmux::qmux_send_stream::model_based_tests::the_code_follows_every_trace_of_the_model --step traceStep
module qmux_send_stream_current {
  import qmux_send_stream(
    QUEUE_LIMIT = 2,
    STREAM_INITIAL = 1,
    CONN_INITIAL = 1,
    STREAM_MAX_CREDIT = 3,
    CONN_MAX_CREDIT = 3,
    RESPECT_CONN_CREDIT = true,
  ).*
}

// expect: violation
module qmux_send_stream_without_conn_credit {
  import qmux_send_stream(
    QUEUE_LIMIT = 2,
    STREAM_INITIAL = 1,
    CONN_INITIAL = 1,
    STREAM_MAX_CREDIT = 3,
    CONN_MAX_CREDIT = 3,
    RESPECT_CONN_CREDIT = false,
  ).*
}

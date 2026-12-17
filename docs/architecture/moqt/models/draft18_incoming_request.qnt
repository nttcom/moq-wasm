// A model of one incoming request stream of a draft-18 session
// (docs/spec/draft-ietf-moq-transport-18.txt §3.3, §3.3.2, §5.1, §5.2,
// §10.1, §10.4; crates/moqt/src/modules/moqt/version/draft18/
// request_streams/incoming.rs `IncomingRequestTask`, and the parts of
// version/draft18.rs / request_streams.rs / request_streams/updates.rs /
// version/track_subscriptions.rs it calls).
//
// What is modeled, by action:
// - `peerFirst`: `serve` reads the first message and `accept_request` checks
//   the Request ID (`accept_request_id` -> draft18.rs
//   `accept_peer_request_id`: peer parity and unseen in `peer_request_ids`),
//   rejects malformed/mandatory PUBLISH properties (`refused_track`), then
//   for SUBSCRIBE/PUBLISH asks `TrackSubscriptions::received` through
//   `wait_for_subscription`:
//     * a free role is held (`RSameHeld`), the entry is inserted by
//       `deliver_request` and the application event is emitted;
//     * the same kind already holding its role waits (`WaitingForRole`,
//       `Admission::Waiting`), prefetching later messages;
//     * the opposite kind holding a `Held` standing is refused as duplicate;
//     * an opposite outgoing request with only `AwaitingSubscribeOk`
//       standings is replaced (`Admission::Replaces`): its streams are
//       withdrawn (`replacedIds`) and this request is admitted;
//     * other kinds have no role and are admitted directly.
//   The first message can also be non-request/garbage (PROTOCOL_VIOLATION),
//   stream end (no event), or a refused PUBLISH property set (REQUEST_ERROR
//   after the Request ID has been registered).
// - `wait*`: while `wait_for_subscription` loops, a release notification
//   (`extReleaseSame`) or another outgoing request taking the free role
//   (`extClaimOpp`, `extOppAccepted`) races with `waitRecheck` admitting or
//   refusing; messages received while waiting go to `prefetched`; stream end
//   returns without an event; timeout refuses as duplicate; garbage closes.
// - `peerUpdate` / `prefetchNext` / `peerGoAway`: `follow_up` accepts the
//   update's own Request ID through `accept_request_id` (a reused or
//   wrong-parity ID closes INVALID_REQUEST_ID), queues a REQUEST_UPDATE
//   answer (`UpdateAnswers`; ordering and timeout are the separate model
//   `draft18_request_update`), validates TRACK_STATUS has no update, and
//   handles per-request GOAWAY (`accept_request_go_away`: a second GOAWAY
//   and a server's non-empty New Session URI are PROTOCOL_VIOLATION; the
//   first valid one is ignored and does not set `Connection.go_away_received`).
// - `peerFin` / `peerReset`: on any non-FETCH clean FIN or reset,
//   `peer_ended` -> `finish_incoming` takes the incoming entry, releases the
//   subscription role (`take_incoming` -> `subscriptions.ended`), marks a
//   SUBSCRIBE withdrawn, closes the response half and emits the per-kind
//   event (Unsubscribe, PublishDone InternalError, PublishNamespaceDone,
//   UnsubscribeNamespace; TRACK_STATUS none). A FETCH clean FIN only half
//   closes the reading half (`HalfClosed`, watching `sender.stopped()`); a
//   FETCH reset or STOP_SENDING (`peerStop`) runs `fetch_cancelled`
//   (`reset_cancelled_fetch`), resetting and emitting FetchCancel once.
// - `appOk` / `appError` / `appCancel`: the handler's first answer
//   (`ResponseGuard`; only one answer is allowed). OK on a non-TRACK_STATUS
//   request writes the answer and leaves the stream open (`AnsweredReading`,
//   `accepted = true`); OK on TRACK_STATUS and every error take the entry,
//   release the role and FIN. `appCancel` is `Notification::Unsubscribe` /
//   namespace cancel -> `cancel_incoming`: removes the entry and the role,
//   closes with FIN when a non-ending answer set `accepted`, and resets with
//   CANCELLED otherwise.
// - `answerUpdateOk` / `answerUpdateError`: one queued REQUEST_UPDATE answer
//   is written; the separate model covers answer order and timeouts.
// - `appPublishDoneMsg`: the peer sends PUBLISH_DONE on an incoming PUBLISH
//   (`follow_up` emits PublishDone and Finish takes the entry and FINs).
// - `peerUnexpected`: a message not valid on this stream closes with
//   PROTOCOL_VIOLATION.
//
// Abstractions and limits: one stream and one track; the application is
// notified/answering atomically; track properties, redirects, namespace
// prefix moves, advertised namespace bookkeeping, FETCH response streams
// (`draft18_fetch.qnt`) and UPDATE answer ordering/timeout
// (`draft18_request_update.qnt`) are modeled only as far as they touch this
// stream's entry/role/events; at most MAX_UPDATES updates per stream and
// MAX_PREFETCH messages during a role wait (finite bounds); connection loss
// (`ReadError::ConnectionLost`) is not modeled.
//
// `draft18_incoming_request_*_current` are the implementation with every
// guard on. Negative controls turn off one guard: `CHECK_PARITY`,
// `CHECK_UNIQUE`, `CHECK_SECOND_GOAWAY`, `CHECK_GOAWAY_URI`,
// `TAKE_ON_PEER_FIN`, `RELEASE_ROLE`, `FETCH_HALF_CLOSE`.
//
// From docs/architecture/moqt/models (Java 21+ for TLC):
//   npx -y @informalsystems/quint@0.34.0 typecheck draft18_incoming_request.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main draft18_incoming_request_subscribe --max-samples 100 draft18_incoming_request.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main draft18_incoming_request_subscribe --invariant safety --max-samples 10000 draft18_incoming_request.qnt
//   docs/architecture/moqt/models/check.sh draft18_incoming_request.qnt
// models: crates/moqt/src/modules/moqt/version/draft18/request_streams/incoming.rs
// models: crates/moqt/src/modules/moqt/version/draft18/request_streams.rs
// models: crates/moqt/src/modules/moqt/version/draft18/request_streams/updates.rs
// models: crates/moqt/src/modules/moqt/version/draft18.rs
// models: crates/moqt/src/modules/moqt/version/track_subscriptions.rs
module draft18_incoming_request {
  // Request stream kinds as in `RequestStreamKind`.
  const KIND: int
  // Whether this side is the server (for the GOAWAY New Session URI rule).
  const IS_SERVER: bool
  const CHECK_PARITY: bool
  const CHECK_UNIQUE: bool
  const CHECK_SECOND_GOAWAY: bool
  const CHECK_GOAWAY_URI: bool
  const TAKE_ON_PEER_FIN: bool
  const RELEASE_ROLE: bool
  const FETCH_HALF_CLOSE: bool

  pure val K_SUB = 0
  pure val K_PUB = 1
  pure val K_FETCH = 2
  pure val K_PUB_NS = 3
  pure val K_SUB_NS = 4
  pure val K_SUB_TRACKS = 5
  pure val K_TS = 6

  pure val PEER_PARITY = 0
  pure val IDS = 0.to(4)
  pure val EXT_SAME = 50
  pure val EXT_OPP = 51
  pure val MAX_UPDATES = 2
  pure val MAX_PREFETCH = 1
  pure val MAX_GOAWAY = 2

  type Phase =
    | Accepting
    | WaitingForRole
    | Open
    | AnsweredReading
    | HalfClosed
    | Ended

  type Role =
    | RFree
    | RSameHeld(int)
    | ROppHeld(int)
    | ROppAwaiting(int)

  type Msg = MUpdate(int) | MGoAway(bool)

  type Response = RNone | ROk | RError

  type SendEnd = SNone | SFin | SReset

  type Violation = VNone | VProtocol | VInvalidId

  type State = {
    // `IncomingRequestTask::serve` position (`reading`, `watching_stop`,
    // task locals folded into the phase and the flags below).
    phase: Phase,
    requestId: int,
    peerIds: Set[int],
    acceptedIds: List[int],
    // The per-track role slot (`TrackSubscriptions` holders/standings).
    role: Role,
    holdsRole: bool,
    prefetched: List[Msg],
    reading: bool,
    watchingStop: bool,
    // The task's per-stream `go_away_received` and the connection rule.
    goAwaySeen: bool,
    goAwayAttempts: int,
    goAwayAccepted: int,
    goAwayAcceptedUri: bool,
    // REQUEST_UPDATE answers queued by `UpdateAnswers`.
    updatesReceived: int,
    pendingUpdateAnswers: int,
    updateAnswersSent: int,
    // `requests.incoming` entry and its `RequestStream` stream flags.
    entryPresent: bool,
    entryAccepted: bool,
    response: Response,
    senderEnd: SendEnd,
    // Application visible effects.
    appEvent: bool,
    appAnswerUsed: bool,
    duplicateRefused: bool,
    refusedTrack: bool,
    unsubscribeEvents: int,
    publishDoneEvents: int,
    namespaceDoneEvents: int,
    unsubscribeNamespaceEvents: int,
    fetchCancelEvents: int,
    fetchCancelByStopOrReset: bool,
    replacedIds: Set[int],
    withdrawn: bool,
    // `Connection::close_with_error`.
    sessionClosed: bool,
    violation: Violation,
  }

  var s: State

  pure def kindIsSubscription: bool =
    KIND == K_SUB or KIND == K_PUB

  pure def closedFrom(st: State, v: Violation): State = {
    ...st,
    sessionClosed: true,
    violation: v,
    phase: Ended,
    entryPresent: false,
    holdsRole: false,
    role: RFree,
    reading: false,
    watchingStop: false,
    prefetched: List(),
  }

  pure def idFails(st: State, id: int): bool =
    (CHECK_PARITY and id % 2 != PEER_PARITY) or
    (CHECK_UNIQUE and st.peerIds.contains(id))

  pure def registerId(st: State, id: int): State = {
    ...st,
    peerIds: st.peerIds.union(Set(id)),
    acceptedIds: st.acceptedIds.append(id),
  }

  // `take_incoming` removes the entry and calls `subscriptions.ended`.
  pure def removeEntry(st: State): State =
    if (RELEASE_ROLE)
      {
        ...st,
        entryPresent: false,
        holdsRole: false,
        role: if (st.role == RSameHeld(st.requestId)) RFree else st.role,
      }
    else {
      ...st,
      entryPresent: false,
    }

  pure def sendFin(st: State): State =
    if (st.senderEnd == SNone) { ...st, senderEnd: SFin } else st

  pure def peerEndedEvent(st: State): State =
    if (KIND == K_SUB)
      { ...st, unsubscribeEvents: st.unsubscribeEvents + 1, withdrawn: true }
    else if (KIND == K_PUB)
      { ...st, publishDoneEvents: st.publishDoneEvents + 1 }
    else if (KIND == K_PUB_NS)
      { ...st, namespaceDoneEvents: st.namespaceDoneEvents + 1 }
    else if (KIND == K_SUB_NS or KIND == K_SUB_TRACKS)
      { ...st, unsubscribeNamespaceEvents: st.unsubscribeNamespaceEvents + 1 }
    else st

  pure def fetchCancelled(st: State, byStopOrReset: bool): State =
    if (st.entryPresent) {
      val b = removeEntry(st)
      {
        ...b,
        phase: Ended,
        reading: false,
        watchingStop: false,
        senderEnd: SReset,
        fetchCancelEvents: st.fetchCancelEvents + 1,
        fetchCancelByStopOrReset: st.fetchCancelByStopOrReset or byStopOrReset,
      }
    } else {
      ...st,
      phase: Ended,
      reading: false,
      watchingStop: false,
    }

  // `peer_ended` / `finish_incoming` for a clean FIN or a reset.
  pure def finishByPeer(st: State, clean: bool): State =
    if (KIND == K_FETCH) {
      if (clean and FETCH_HALF_CLOSE) {
        ...st,
        phase: HalfClosed,
        reading: false,
      } else if (clean) {
        fetchCancelled(st, false)
      } else {
        fetchCancelled(st, true)
      }
    } else if (st.entryPresent) {
      if (TAKE_ON_PEER_FIN) {
        val b = peerEndedEvent(sendFin(removeEntry(st)))
        {
          ...b,
          phase: Ended,
          reading: false,
          watchingStop: false,
        }
      } else {
        { ...st, phase: Ended, reading: false, watchingStop: false }
      }
    } else {
      { ...st, phase: Ended, reading: false, watchingStop: false }
    }

  pure def applyUpdate(st: State, id: int): State =
    if (idFails(st, id)) {
      ...closedFrom(st, VInvalidId),
      requestId: st.requestId,
    } else {
      val b = registerId(st, id)
      if (KIND == K_TS)
        closedFrom(b, VProtocol)
      else
        {
          ...b,
          updatesReceived: st.updatesReceived + 1,
          pendingUpdateAnswers: st.pendingUpdateAnswers + 1,
        }
    }

  pure def applyGoAway(st: State, uriNonEmpty: bool): State = {
    val attempted = { ...st, goAwayAttempts: st.goAwayAttempts + 1 }
    if (CHECK_SECOND_GOAWAY and st.goAwaySeen)
      closedFrom(attempted, VProtocol)
    else if (IS_SERVER and uriNonEmpty and CHECK_GOAWAY_URI)
      closedFrom(attempted, VProtocol)
    else
      {
        ...attempted,
        goAwaySeen: true,
        goAwayAccepted: st.goAwayAccepted + 1,
        goAwayAcceptedUri: st.goAwayAcceptedUri or uriNonEmpty,
      }
  }

  pure def admitted(st: State, holds: bool, roleVal: Role): State = {
    ...st,
    phase: Open,
    entryPresent: true,
    appEvent: true,
    reading: true,
    watchingStop: false,
    holdsRole: holds,
    role: roleVal,
  }

  action init = s' = {
    phase: Accepting,
    requestId: -1,
    peerIds: Set(),
    acceptedIds: List(),
    role: RFree,
    holdsRole: false,
    prefetched: List(),
    reading: false,
    watchingStop: false,
    goAwaySeen: false,
    goAwayAttempts: 0,
    goAwayAccepted: 0,
    goAwayAcceptedUri: false,
    updatesReceived: 0,
    pendingUpdateAnswers: 0,
    updateAnswersSent: 0,
    entryPresent: false,
    entryAccepted: false,
    response: RNone,
    senderEnd: SNone,
    appEvent: false,
    appAnswerUsed: false,
    duplicateRefused: false,
    refusedTrack: false,
    unsubscribeEvents: 0,
    publishDoneEvents: 0,
    namespaceDoneEvents: 0,
    unsubscribeNamespaceEvents: 0,
    fetchCancelEvents: 0,
    fetchCancelByStopOrReset: false,
    replacedIds: Set(),
    withdrawn: false,
    sessionClosed: false,
    violation: VNone,
  }

  pure def firstResult(st: State, id: int, refuseTrack: bool): State =
    if (idFails(st, id)) {
      ...closedFrom(st, VInvalidId),
      requestId: id,
    } else {
      val b = { ...registerId(st, id), requestId: id }
      if (refuseTrack) {
        ...b,
        phase: Ended,
        refusedTrack: true,
        senderEnd: SFin,
        reading: false,
        watchingStop: false,
      } else if (kindIsSubscription) {
        match st.role {
          | RFree =>
            admitted(b, true, RSameHeld(id))
          | RSameHeld(_) => {
            ...b,
            phase: WaitingForRole,
            reading: false,
          }
          | ROppHeld(_) => {
            ...b,
            phase: Ended,
            duplicateRefused: true,
            senderEnd: SFin,
            reading: false,
            watchingStop: false,
          }
          | ROppAwaiting(opp) =>
            if (KIND == K_PUB)
              {
                ...admitted(b, true, RSameHeld(id)),
                replacedIds: b.replacedIds.union(Set(opp)),
              }
            else
              {
                ...b,
                phase: Ended,
                duplicateRefused: true,
                senderEnd: SFin,
                reading: false,
                watchingStop: false,
              }
        }
      } else {
        ...admitted(b, false, b.role),
        watchingStop: KIND == K_FETCH,
      }
    }

  // The first request message; `refuseTrack` stands for a PUBLISH with
  // malformed Immutable Properties or an unsupported Mandatory Property.
  action peerFirst(id, refuseTrack) = all {
    not(s.sessionClosed),
    s.phase == Accepting,
    not(refuseTrack and KIND != K_PUB),
    s' = firstResult(s, id, refuseTrack),
  }

  action peerFirstNonRequest = all {
    not(s.sessionClosed),
    s.phase == Accepting,
    s' = closedFrom(s, VProtocol),
  }

  action peerFirstGarbage = all {
    not(s.sessionClosed),
    s.phase == Accepting,
    s' = closedFrom(s, VProtocol),
  }

  // Clean FIN or reset before any request message: the task simply returns.
  action peerFirstEnd = all {
    not(s.sessionClosed),
    s.phase == Accepting,
    s' = { ...s, phase: Ended, reading: false, watchingStop: false },
  }

  // Other outgoing requests and the release notification while this stream
  // is about to ask for or waits for a subscription role.
  action extClaimSame = all {
    kindIsSubscription,
    not(s.sessionClosed),
    s.role == RFree,
    s.phase == Accepting or s.phase == WaitingForRole,
    s' = { ...s, role: RSameHeld(EXT_SAME) },
  }

  action extClaimOpp = all {
    kindIsSubscription,
    not(s.sessionClosed),
    s.role == RFree,
    s.phase == Accepting or s.phase == WaitingForRole,
    if (KIND == K_SUB)
      s' = { ...s, role: ROppHeld(EXT_OPP) }
    else
      s' = { ...s, role: ROppAwaiting(EXT_OPP) },
  }

  // `subscriptions.subscribe_answered(..., true)` turns the outgoing
  // SUBSCRIBE's standing from AwaitingSubscribeOk to Held.
  action extOppAccepted = all {
    KIND == K_PUB,
    not(s.sessionClosed),
    s.role == ROppAwaiting(EXT_OPP),
    s' = { ...s, role: ROppHeld(EXT_OPP) },
  }

  action extReleaseSame = all {
    kindIsSubscription,
    not(s.sessionClosed),
    s.role == RSameHeld(EXT_SAME),
    s.phase == Accepting or s.phase == WaitingForRole,
    s' = { ...s, role: RFree },
  }

  action extReleaseOpp = all {
    kindIsSubscription,
    not(s.sessionClosed),
    s.role == ROppHeld(EXT_OPP) or s.role == ROppAwaiting(EXT_OPP),
    s.phase == Accepting or s.phase == WaitingForRole,
    s' = { ...s, role: RFree },
  }

  // Messages received while `wait_for_subscription` waits are prefetched.
  action waitPrefetchUpdate(form) = all {
    not(s.sessionClosed),
    s.phase == WaitingForRole,
    s.prefetched.length() < MAX_PREFETCH,
    s' = { ...s, prefetched: s.prefetched.append(MUpdate(form)) },
  }

  action waitPrefetchGoAway(uriNonEmpty) = all {
    not(s.sessionClosed),
    s.phase == WaitingForRole,
    s.prefetched.length() < MAX_PREFETCH,
    s' = { ...s, prefetched: s.prefetched.append(MGoAway(uriNonEmpty)) },
  }

  action waitStreamEnd = all {
    not(s.sessionClosed),
    s.phase == WaitingForRole,
    s' = { ...s, phase: Ended, reading: false, watchingStop: false },
  }

  action waitGarbage = all {
    not(s.sessionClosed),
    s.phase == WaitingForRole,
    s' = closedFrom(s, VProtocol),
  }

  // The DUPLICATE_SUBSCRIPTION_WAIT timeout wins while the role is held:
  // `Admission::Duplicate`, stream delivered and refused immediately.
  action waitTimeout = all {
    not(s.sessionClosed),
    s.phase == WaitingForRole,
    s' = {
      ...s,
      phase: Ended,
      duplicateRefused: true,
      senderEnd: SFin,
      reading: false,
      watchingStop: false,
    },
  }

  pure def roleIsSameHeld(r: Role): bool = match r {
    | RSameHeld(_) => true
    | _ => false
  }

  pure def waitRecheckResult(st: State): State = match st.role {
    | RFree =>
      admitted(st, true, RSameHeld(st.requestId))
    | ROppHeld(_) => {
      ...st,
      phase: Ended,
      duplicateRefused: true,
      senderEnd: SFin,
      reading: false,
      watchingStop: false,
    }
    | ROppAwaiting(opp) =>
      if (KIND == K_PUB)
        {
          ...admitted(st, true, RSameHeld(st.requestId)),
          replacedIds: st.replacedIds.union(Set(opp)),
        }
      else
        {
          ...st,
          phase: Ended,
          duplicateRefused: true,
          senderEnd: SFin,
          reading: false,
          watchingStop: false,
        }
    | RSameHeld(_) => st
  }

  // `released.notified()` woke the wait loop and it re-evaluates the role.
  action waitRecheck = all {
    not(s.sessionClosed),
    s.phase == WaitingForRole,
    not(roleIsSameHeld(s.role)),
    s' = waitRecheckResult(s),
  }

  // A message on an open/answered stream is processed in order: prefetched
  // messages first, then new reads.
  action prefetchNext = all {
    not(s.sessionClosed),
    s.reading,
    s.phase != Ended,
    s.prefetched.length() > 0,
    val msgHead = s.prefetched.head()
    val msgTail = s.prefetched.tail()
    match msgHead {
      | MUpdate(id) =>
        all {
          s.updatesReceived < MAX_UPDATES,
          s' = { ...applyUpdate(s, id), prefetched: msgTail },
        }
      | MGoAway(uri) =>
        all {
          s.goAwayAttempts < MAX_GOAWAY,
          s' = { ...applyGoAway(s, uri), prefetched: msgTail },
        }
    },
  }

  action peerUpdate(id) = all {
    not(s.sessionClosed),
    s.reading,
    s.phase != Ended,
    s.prefetched.length() == 0,
    s.updatesReceived < MAX_UPDATES,
    s' = applyUpdate(s, id),
  }

  action peerGoAway(uriNonEmpty) = all {
    not(s.sessionClosed),
    s.reading,
    s.phase != Ended,
    s.prefetched.length() == 0,
    s.goAwayAttempts < MAX_GOAWAY,
    s' = applyGoAway(s, uriNonEmpty),
  }

  action peerFin = all {
    not(s.sessionClosed),
    s.reading,
    s.phase != Ended,
    s.prefetched.length() == 0,
    s' = finishByPeer(s, true),
  }

  action peerReset = all {
    not(s.sessionClosed),
    s.reading,
    s.phase != Ended,
    s.prefetched.length() == 0,
    s' = finishByPeer(s, false),
  }

  action peerGarbage = all {
    not(s.sessionClosed),
    s.reading,
    s.phase != Ended,
    s.prefetched.length() == 0,
    s' = closedFrom(s, VProtocol),
  }

  action peerUnexpected = all {
    not(s.sessionClosed),
    s.reading,
    s.phase != Ended,
    s.prefetched.length() == 0,
    s' = closedFrom(s, VProtocol),
  }

  // PUBLISH_DONE sent by the peer on an incoming PUBLISH: emit the event,
  // then Finish takes the entry and FINs.
  action peerPublishDone = all {
    KIND == K_PUB,
    not(s.sessionClosed),
    s.reading,
    s.phase != Ended,
    s.prefetched.length() == 0,
    s.entryPresent,
    val b = removeEntry(sendFin(s))
    s' = {
      ...b,
      phase: Ended,
      reading: false,
      watchingStop: false,
      publishDoneEvents: s.publishDoneEvents + 1,
    },
  }

  // STOP_SENDING on our sending half of a FETCH (`sender.stopped()`).
  action peerStop = all {
    KIND == K_FETCH,
    not(s.sessionClosed),
    s.watchingStop,
    s.phase == Open or s.phase == AnsweredReading or s.phase == HalfClosed,
    s' = fetchCancelled(s, true),
  }

  action appOk = all {
    not(s.sessionClosed),
    s.phase != Ended,
    s.phase != Accepting,
    s.phase != WaitingForRole,
    s.entryPresent,
    not(s.appAnswerUsed),
    if (KIND == K_TS) {
      val b = removeEntry(s)
      s' = {
        ...sendFin(b),
        response: ROk,
        appAnswerUsed: true,
        entryAccepted: false,
        phase: AnsweredReading,
      }
    } else
      s' = {
        ...s,
        response: ROk,
        appAnswerUsed: true,
        entryAccepted: true,
        phase: AnsweredReading,
      },
  }

  action appError = all {
    not(s.sessionClosed),
    s.phase != Ended,
    s.phase != Accepting,
    s.phase != WaitingForRole,
    s.entryPresent,
    not(s.appAnswerUsed),
    val b = sendFin(removeEntry(s))
    s' = {
      ...b,
      response: RError,
      appAnswerUsed: true,
      entryAccepted: false,
      phase: AnsweredReading,
    },
  }

  // `Notification::Unsubscribe` / `PublishNamespaceCancel` /
  // `cancel_incoming(take_incoming(id, Closed))`.
  action appCancel = all {
    not(s.sessionClosed),
    s.phase != Ended,
    s.entryPresent,
    val accepted = s.entryAccepted
    val b = removeEntry(s)
    s' = {
      ...b,
      phase: Ended,
      reading: false,
      watchingStop: false,
      senderEnd: if (accepted) SFin else SReset,
    },
  }

  action answerUpdateOk = all {
    not(s.sessionClosed),
    s.phase != Ended,
    s.pendingUpdateAnswers > 0,
    s' = {
      ...s,
      pendingUpdateAnswers: s.pendingUpdateAnswers - 1,
      updateAnswersSent: s.updateAnswersSent + 1,
    },
  }

  action answerUpdateError = all {
    not(s.sessionClosed),
    s.phase != Ended,
    s.pendingUpdateAnswers > 0,
    s' = {
      ...s,
      pendingUpdateAnswers: s.pendingUpdateAnswers - 1,
      updateAnswersSent: s.updateAnswersSent + 1,
    },
  }

  action step = any {
    nondet id = oneOf(IDS)
    nondet refuse = oneOf(Set(true, false))
    peerFirst(id, refuse),
    peerFirstNonRequest,
    peerFirstGarbage,
    peerFirstEnd,
    extClaimSame,
    extClaimOpp,
    extOppAccepted,
    extReleaseSame,
    extReleaseOpp,
    nondet form = oneOf(IDS)
    waitPrefetchUpdate(form),
    nondet uri = oneOf(Set(true, false))
    waitPrefetchGoAway(uri),
    waitStreamEnd,
    waitGarbage,
    waitTimeout,
    waitRecheck,
    prefetchNext,
    nondet id = oneOf(IDS)
    peerUpdate(id),
    nondet uri = oneOf(Set(true, false))
    peerGoAway(uri),
    peerFin,
    peerReset,
    peerGarbage,
    peerUnexpected,
    peerPublishDone,
    peerStop,
    appOk,
    appError,
    appCancel,
    answerUpdateOk,
    answerUpdateError,
  }

  // Independent observable assertions.

  val acceptedIdsUnique: bool =
    s.acceptedIds.indices().forall(i =>
      s.acceptedIds.indices().forall(j =>
        i < j implies s.acceptedIds[i] != s.acceptedIds[j]))

  val acceptedIdsParity: bool =
    s.acceptedIds.indices().forall(i =>
      s.acceptedIds[i] % 2 == PEER_PARITY)

  // An admitted stream holds its role exactly while its incoming entry exists.
  val roleHeldExactlyWithEntry: bool =
    s.holdsRole == (s.entryPresent and kindIsSubscription) and
    (s.holdsRole implies s.role == RSameHeld(s.requestId)) and
    (s.entryPresent implies s.requestId >= 0 and s.appEvent) and
    (s.holdsRole implies s.requestId >= 0)

  // A stream that ended releases its own role.
  val endedReleasesRole: bool =
    s.phase == Ended implies not(s.holdsRole) and not(s.entryPresent)

  val endedRoleNotStale: bool =
    s.phase == Ended implies s.role != RSameHeld(s.requestId)

  // A waiting stream has no entry, no event, no role and its Request ID was
  // already consumed.
  val waitingState: bool =
    s.phase == WaitingForRole implies
      s.requestId >= 0 and
      s.peerIds.contains(s.requestId) and
      not(s.entryPresent) and
      not(s.holdsRole) and
      not(s.appEvent) and
      not(s.appAnswerUsed)

  // Duplicate and refused-property requests never reach the application.
  val refusalsStayInvisible: bool =
    (s.duplicateRefused implies
      not(s.appEvent) and not(s.entryPresent) and s.phase == Ended and
      s.senderEnd == SFin) and
    (s.refusedTrack implies
      KIND == K_PUB and not(s.appEvent) and not(s.entryPresent) and
      s.phase == Ended and s.senderEnd == SFin)

  // Answers are single, and the stream state matches the answer kind.
  val answerConsistent: bool =
    (s.response != RNone implies s.appAnswerUsed) and
    (s.appAnswerUsed implies s.appEvent) and
    (s.response == RError implies
      not(s.entryPresent) and s.senderEnd == SFin) and
    (KIND == K_TS and s.response == ROk implies
      not(s.entryPresent) and s.senderEnd == SFin) and
    (s.response == ROk and KIND != K_TS and s.phase != Ended implies
      s.entryPresent and s.entryAccepted and s.senderEnd == SNone)

  // Half-closed FETCH keeps watching the response half until STOP_SENDING.
  val halfClosedFetchWatchesStop: bool =
    s.phase == HalfClosed implies
      KIND == K_FETCH and not(s.reading) and s.watchingStop

  // A clean FETCH FIN is not a cancel; a reset or STOP_SENDING cancels once.
  val fetchCancelOnlyByStopOrReset: bool =
    s.fetchCancelEvents <= 1 and
    (s.fetchCancelEvents > 0 implies
      s.fetchCancelByStopOrReset and s.phase == Ended and
      s.senderEnd == SReset)

  // Peer-ending events are emitted at most once and only on the right kind;
  // a TRACK_STATUS stream emits no event.
  val peerEventsBound: bool =
    s.unsubscribeEvents <= 1 and
    (s.unsubscribeEvents > 0 implies KIND == K_SUB) and
    s.publishDoneEvents <= 1 and
    s.namespaceDoneEvents <= 1 and
    (s.namespaceDoneEvents > 0 implies KIND == K_PUB_NS) and
    s.unsubscribeNamespaceEvents <= 1 and
    (s.unsubscribeNamespaceEvents > 0 implies
      KIND == K_SUB_NS or KIND == K_SUB_TRACKS)

  // Per-request GOAWAY: a server never accepts a New Session URI, and a
  // second GOAWAY closes the session with PROTOCOL_VIOLATION.
  val goAwayRules: bool =
    s.goAwayAttempts <= MAX_GOAWAY and
    (IS_SERVER implies not(s.goAwayAcceptedUri)) and
    (s.goAwayAttempts == MAX_GOAWAY implies
      s.sessionClosed and s.violation == VProtocol)

  // Every received REQUEST_UPDATE has one answer queued or written.
  val updateAnswersAccounted: bool =
    s.updatesReceived <= MAX_UPDATES and
    s.updateAnswersSent + s.pendingUpdateAnswers == s.updatesReceived and
    s.updateAnswersSent >= 0 and s.pendingUpdateAnswers >= 0

  // A session violation ends the task and clears its entry/role.
  val violationEndsClean: bool =
    s.sessionClosed implies
      s.phase == Ended and s.violation != VNone and
      not(s.entryPresent) and not(s.holdsRole)

  val safety: bool = and {
    acceptedIdsUnique,
    acceptedIdsParity,
    roleHeldExactlyWithEntry,
    endedReleasesRole,
    endedRoleNotStale,
    waitingState,
    refusalsStayInvisible,
    answerConsistent,
    halfClosedFetchWatchesStop,
    fetchCancelOnlyByStopOrReset,
    peerEventsBound,
    goAwayRules,
    updateAnswersAccounted,
    violationEndsClean,
  }


}

// The implementation, guarded, for each request-stream behavior class.
// expect: ok
module draft18_incoming_request_subscribe {
  import draft18_incoming_request(
    KIND = 0,
    IS_SERVER = true,
    CHECK_PARITY = true,
    CHECK_UNIQUE = true,
    CHECK_SECOND_GOAWAY = true,
    CHECK_GOAWAY_URI = true,
    TAKE_ON_PEER_FIN = true,
    RELEASE_ROLE = true,
    FETCH_HALF_CLOSE = true,
  ).*
}

// expect: ok
module draft18_incoming_request_publish {
  import draft18_incoming_request(
    KIND = 1,
    IS_SERVER = true,
    CHECK_PARITY = true,
    CHECK_UNIQUE = true,
    CHECK_SECOND_GOAWAY = true,
    CHECK_GOAWAY_URI = true,
    TAKE_ON_PEER_FIN = true,
    RELEASE_ROLE = true,
    FETCH_HALF_CLOSE = true,
  ).*
}

// expect: ok
module draft18_incoming_request_fetch {
  import draft18_incoming_request(
    KIND = 2,
    IS_SERVER = true,
    CHECK_PARITY = true,
    CHECK_UNIQUE = true,
    CHECK_SECOND_GOAWAY = true,
    CHECK_GOAWAY_URI = true,
    TAKE_ON_PEER_FIN = true,
    RELEASE_ROLE = true,
    FETCH_HALF_CLOSE = true,
  ).*
}

// expect: ok
module draft18_incoming_request_publish_namespace {
  import draft18_incoming_request(
    KIND = 3,
    IS_SERVER = true,
    CHECK_PARITY = true,
    CHECK_UNIQUE = true,
    CHECK_SECOND_GOAWAY = true,
    CHECK_GOAWAY_URI = true,
    TAKE_ON_PEER_FIN = true,
    RELEASE_ROLE = true,
    FETCH_HALF_CLOSE = true,
  ).*
}

// expect: ok
module draft18_incoming_request_subscribe_namespace {
  import draft18_incoming_request(
    KIND = 4,
    IS_SERVER = true,
    CHECK_PARITY = true,
    CHECK_UNIQUE = true,
    CHECK_SECOND_GOAWAY = true,
    CHECK_GOAWAY_URI = true,
    TAKE_ON_PEER_FIN = true,
    RELEASE_ROLE = true,
    FETCH_HALF_CLOSE = true,
  ).*
}

// expect: ok
module draft18_incoming_request_track_status {
  import draft18_incoming_request(
    KIND = 6,
    IS_SERVER = true,
    CHECK_PARITY = true,
    CHECK_UNIQUE = true,
    CHECK_SECOND_GOAWAY = true,
    CHECK_GOAWAY_URI = true,
    TAKE_ON_PEER_FIN = true,
    RELEASE_ROLE = true,
    FETCH_HALF_CLOSE = true,
  ).*
}

// expect: ok
module draft18_incoming_request_subscribe_tracks {
  import draft18_incoming_request(
    KIND = 5,
    IS_SERVER = true,
    CHECK_PARITY = true,
    CHECK_UNIQUE = true,
    CHECK_SECOND_GOAWAY = true,
    CHECK_GOAWAY_URI = true,
    TAKE_ON_PEER_FIN = true,
    RELEASE_ROLE = true,
    FETCH_HALF_CLOSE = true,
  ).*
}

// Negative control: without the parity check a wrong-parity first Request ID
// is accepted.
// expect: violation
module draft18_incoming_request_without_parity {
  import draft18_incoming_request(
    KIND = 0,
    IS_SERVER = true,
    CHECK_PARITY = false,
    CHECK_UNIQUE = true,
    CHECK_SECOND_GOAWAY = true,
    CHECK_GOAWAY_URI = true,
    TAKE_ON_PEER_FIN = true,
    RELEASE_ROLE = true,
    FETCH_HALF_CLOSE = true,
  ).*
}

// Negative control: without the uniqueness check a reused Request ID is
// accepted.
// expect: violation
module draft18_incoming_request_without_unique {
  import draft18_incoming_request(
    KIND = 0,
    IS_SERVER = true,
    CHECK_PARITY = true,
    CHECK_UNIQUE = false,
    CHECK_SECOND_GOAWAY = true,
    CHECK_GOAWAY_URI = true,
    TAKE_ON_PEER_FIN = true,
    RELEASE_ROLE = true,
    FETCH_HALF_CLOSE = true,
  ).*
}

// Negative control: without the second-GOAWAY check a request stream accepts
// two GOAWAYs.
// expect: violation
module draft18_incoming_request_without_second_goaway {
  import draft18_incoming_request(
    KIND = 0,
    IS_SERVER = false,
    CHECK_PARITY = true,
    CHECK_UNIQUE = true,
    CHECK_SECOND_GOAWAY = false,
    CHECK_GOAWAY_URI = true,
    TAKE_ON_PEER_FIN = true,
    RELEASE_ROLE = true,
    FETCH_HALF_CLOSE = true,
  ).*
}

// Negative control: without the URI check a server accepts a per-request
// GOAWAY with a New Session URI.
// expect: violation
module draft18_incoming_request_without_goaway_uri {
  import draft18_incoming_request(
    KIND = 0,
    IS_SERVER = true,
    CHECK_PARITY = true,
    CHECK_UNIQUE = true,
    CHECK_SECOND_GOAWAY = true,
    CHECK_GOAWAY_URI = false,
    TAKE_ON_PEER_FIN = true,
    RELEASE_ROLE = true,
    FETCH_HALF_CLOSE = true,
  ).*
}

// Negative control: without taking the entry on a peer FIN a SUBSCRIBE stays
// in `requests.incoming` after the task ends.
// expect: violation
module draft18_incoming_request_without_take_on_peer_fin {
  import draft18_incoming_request(
    KIND = 0,
    IS_SERVER = true,
    CHECK_PARITY = true,
    CHECK_UNIQUE = true,
    CHECK_SECOND_GOAWAY = true,
    CHECK_GOAWAY_URI = true,
    TAKE_ON_PEER_FIN = false,
    RELEASE_ROLE = true,
    FETCH_HALF_CLOSE = true,
  ).*
}

// Negative control: without releasing the role on take the ended SUBSCRIBE
// leaves the role held.
// expect: violation
module draft18_incoming_request_without_release_role {
  import draft18_incoming_request(
    KIND = 0,
    IS_SERVER = true,
    CHECK_PARITY = true,
    CHECK_UNIQUE = true,
    CHECK_SECOND_GOAWAY = true,
    CHECK_GOAWAY_URI = true,
    TAKE_ON_PEER_FIN = true,
    RELEASE_ROLE = false,
    FETCH_HALF_CLOSE = true,
  ).*
}

// Negative control: treating a FETCH clean FIN as a cancel breaks half-close.
// expect: violation
module draft18_incoming_request_without_fetch_half_close {
  import draft18_incoming_request(
    KIND = 2,
    IS_SERVER = true,
    CHECK_PARITY = true,
    CHECK_UNIQUE = true,
    CHECK_SECOND_GOAWAY = true,
    CHECK_GOAWAY_URI = true,
    TAKE_ON_PEER_FIN = true,
    RELEASE_ROLE = true,
    FETCH_HALF_CLOSE = false,
  ).*
}


// Deterministic run tests for the SUBSCRIBE behavior class.
module draft18_incoming_request_subscribe_tests {
  import draft18_incoming_request(
    KIND = 0,
    IS_SERVER = true,
    CHECK_PARITY = true,
    CHECK_UNIQUE = true,
    CHECK_SECOND_GOAWAY = true,
    CHECK_GOAWAY_URI = true,
    TAKE_ON_PEER_FIN = true,
    RELEASE_ROLE = true,
    FETCH_HALF_CLOSE = true,
  ).*

  // A SUBSCRIBE waits for the same-kind holder, is admitted on release, and a
  // peer FIN turns it into Unsubscribe and releases the role.
  run sameKindWaitAndFinTest = init
    .then(extClaimSame)
    .then(peerFirst(0, false))
    .expect(safety and s.phase == WaitingForRole and not(s.entryPresent))
    .then(extReleaseSame)
    .then(waitRecheck)
    .expect(safety and s.phase == Open and s.holdsRole and s.entryPresent and s.appEvent)
    .then(peerFin)
    .expect(safety and s.phase == Ended and not(s.holdsRole) and
      s.unsubscribeEvents == 1 and s.withdrawn and s.role == RFree)

  // A waiting stream refused after a release emits no event.
  run waitingWithdrawalTest = init
    .then(extClaimSame)
    .then(peerFirst(0, false))
    .then(extReleaseSame)
    .then(extClaimOpp)
    .then(waitRecheck)
    .expect(safety and s.phase == Ended and s.duplicateRefused and
      not(s.appEvent) and not(s.entryPresent) and s.senderEnd == SFin)

  // Wait timeout refuses as duplicate.
  run waitTimeoutTest = init
    .then(extClaimSame)
    .then(peerFirst(0, false))
    .then(waitPrefetchUpdate(2))
    .then(waitTimeout)
    .expect(safety and s.phase == Ended and s.duplicateRefused and
      not(s.appEvent) and not(s.entryPresent) and s.senderEnd == SFin)

  // A waiting SUBSCRIBE whose peer ends its stream ends without a message.
  run waitFinTest = init
    .then(extClaimSame)
    .then(peerFirst(0, false))
    .then(waitStreamEnd)
    .expect(safety and s.phase == Ended and not(s.appEvent) and
      not(s.entryPresent) and s.senderEnd == SNone and s.prefetched.length() == 0)

  // Wrong-parity or repeated first Request IDs close INVALID_REQUEST_ID.
  run firstRequestIdParityTest = init
    .then(peerFirst(1, false))
    .expect(safety and s.sessionClosed and s.violation == VInvalidId)

  // A REQUEST_UPDATE answer keeps a SUBSCRIBE open; a second update reusing
  // its Request ID closes INVALID_REQUEST_ID.
  run updateReuseTest = init
    .then(peerFirst(0, false))
    .then(peerUpdate(2))
    .then(answerUpdateOk)
    .expect(safety and s.phase == Open and s.entryPresent and
      s.updatesReceived == 1 and s.updateAnswersSent == 1)
    .then(peerUpdate(2))
    .expect(safety and s.sessionClosed and s.violation == VInvalidId)

  // A non-ending OK leaves the entry accepted and open; cancel with an
  // accepted stream closes it with FIN.
  run acceptedCancelTest = init
    .then(peerFirst(0, false))
    .then(appOk)
    .expect(safety and s.phase == AnsweredReading and s.entryPresent and
      s.entryAccepted and s.response == ROk and s.senderEnd == SNone)
    .then(appCancel)
    .expect(safety and s.phase == Ended and not(s.entryPresent) and
      s.role == RFree and s.senderEnd == SFin)

  // An error answer takes the entry, releases the role and FINs; the later
  // peer FIN emits no second event.
  run errorAnswerCleanupTest = init
    .then(peerFirst(0, false))
    .then(appError)
    .expect(safety and s.phase == AnsweredReading and not(s.entryPresent) and
      not(s.holdsRole) and s.response == RError and s.senderEnd == SFin)
    .then(peerFin)
    .expect(safety and s.phase == Ended and s.unsubscribeEvents == 0)

  // Cancel before any answer resets the stream with CANCELLED.
  run cancelUnacceptedTest = init
    .then(peerFirst(0, false))
    .then(appCancel)
    .expect(safety and s.phase == Ended and s.senderEnd == SReset and
      not(s.entryPresent) and s.role == RFree)

  // Per-request GOAWAY: the first valid one is ignored; a second closes.
  run goAwayDuplicateTest = init
    .then(peerFirst(0, false))
    .then(peerGoAway(false))
    .expect(safety and not(s.sessionClosed) and s.goAwayAttempts == 1 and
      s.entryPresent and s.phase == Open)
    .then(peerGoAway(false))
    .expect(safety and s.sessionClosed and s.violation == VProtocol)

  // A server refuses a New Session URI in a per-request GOAWAY.
  run goAwayServerUriTest = init
    .then(peerFirst(0, false))
    .then(peerGoAway(true))
    .expect(safety and s.sessionClosed and s.violation == VProtocol and
      not(s.goAwayAcceptedUri))

  // Prefetched messages during a role wait are processed after admission.
  run prefetchedAfterWaitTest = init
    .then(extClaimSame)
    .then(peerFirst(0, false))
    .then(waitPrefetchUpdate(2))
    .expect(safety and s.prefetched.length() == 1 and s.updatesReceived == 0)
    .then(extReleaseSame)
    .then(waitRecheck)
    .then(prefetchNext)
    .expect(safety and s.phase == Open and s.updatesReceived == 1 and
      s.pendingUpdateAnswers == 1 and s.prefetched.length() == 0)
}

// Deterministic run tests for the PUBLISH behavior class.
module draft18_incoming_request_publish_tests {
  import draft18_incoming_request(
    KIND = 1,
    IS_SERVER = true,
    CHECK_PARITY = true,
    CHECK_UNIQUE = true,
    CHECK_SECOND_GOAWAY = true,
    CHECK_GOAWAY_URI = true,
    TAKE_ON_PEER_FIN = true,
    RELEASE_ROLE = true,
    FETCH_HALF_CLOSE = true,
  ).*

  // An outgoing SUBSCRIBE that is only awaiting OK is replaced by an
  // incoming PUBLISH, which later ends with PublishDone(InternalError).
  run publishReplacesAwaitingTest = init
    .then(extClaimOpp)
    .then(peerFirst(0, false))
    .expect(safety and s.phase == Open and s.holdsRole and
      s.replacedIds == Set(EXT_OPP) and s.appEvent)
    .then(peerFin)
    .expect(safety and s.phase == Ended and s.publishDoneEvents == 1 and
      not(s.entryPresent) and not(s.holdsRole) and s.role == RFree)

  // An existing Held standing refuses a duplicate without delivery.
  run publishDuplicateTest = init
    .then(extClaimOpp)
    .then(extOppAccepted)
    .then(peerFirst(0, false))
    .expect(safety and s.phase == Ended and s.duplicateRefused and
      not(s.appEvent) and not(s.entryPresent) and s.senderEnd == SFin)

  // A malformed PUBLISH property set is refused after its Request ID is
  // registered, with no application event.
  run refusedPublishPropertiesTest = init
    .then(peerFirst(0, true))
    .expect(safety and s.phase == Ended and s.refusedTrack and
      s.peerIds.contains(0) and not(s.appEvent) and not(s.entryPresent) and
      s.senderEnd == SFin and not(s.holdsRole))

  // A PUBLISH that replaces an outgoing SUBSCRIBE waits triggering a release:
  // the waiter sees the outgoing SUBSCRIBE after its OK arrived (Held) and is
  // refused instead of replacing it.
  run waitingSeesAwaitingBecomeHeldTest = init
    .then(extClaimSame)
    .then(peerFirst(0, false))
    .expect(safety and s.phase == WaitingForRole)
    .then(extReleaseSame)
    .then(extClaimOpp)
    .then(extOppAccepted)
    .then(waitRecheck)
    .expect(safety and s.phase == Ended and s.duplicateRefused and
      s.replacedIds == Set() and not(s.appEvent))

  // PUBLISH_DONE from the peer emits PublishDone and FINs.
  run peerPublishDoneTest = init
    .then(peerFirst(0, false))
    .then(peerPublishDone)
    .expect(safety and s.phase == Ended and s.publishDoneEvents == 1 and
      not(s.entryPresent) and not(s.holdsRole) and s.senderEnd == SFin)
}

// Deterministic run tests for the FETCH behavior class.
module draft18_incoming_request_fetch_tests {
  import draft18_incoming_request(
    KIND = 2,
    IS_SERVER = true,
    CHECK_PARITY = true,
    CHECK_UNIQUE = true,
    CHECK_SECOND_GOAWAY = true,
    CHECK_GOAWAY_URI = true,
    TAKE_ON_PEER_FIN = true,
    RELEASE_ROLE = true,
    FETCH_HALF_CLOSE = true,
  ).*

  // A FETCH clean FIN half-closes; STOP_SENDING then cancels once and resets.
  run fetchHalfCloseStopTest = init
    .then(peerFirst(0, false))
    .then(peerFin)
    .expect(safety and s.phase == HalfClosed and s.entryPresent and
      s.watchingStop and s.fetchCancelEvents == 0 and s.pendingUpdateAnswers == 0)
    .then(peerStop)
    .expect(safety and s.phase == Ended and not(s.entryPresent) and
      s.senderEnd == SReset and s.fetchCancelEvents == 1)

  // A FETCH reset cancels immediately.
  run fetchResetTest = init
    .then(peerFirst(0, false))
    .then(peerReset)
    .expect(safety and s.phase == Ended and s.fetchCancelEvents == 1 and
      s.fetchCancelByStopOrReset and s.senderEnd == SReset)

  // An update on an open FETCH is queued and answered before STOP_SENDING.
  run fetchUpdateThenStopTest = init
    .then(peerFirst(0, false))
    .then(peerUpdate(2))
    .then(answerUpdateOk)
    .expect(safety and s.updatesReceived == 1 and s.updateAnswersSent == 1)
    .then(peerFin)
    .expect(safety and s.phase == HalfClosed and s.entryPresent)
    .then(peerStop)
    .expect(safety and s.fetchCancelEvents == 1 and s.senderEnd == SReset)
}

// Deterministic run tests for the namespace-request cleanup events.
module draft18_incoming_request_namespace_tests {
  import draft18_incoming_request(
    KIND = 3,
    IS_SERVER = true,
    CHECK_PARITY = true,
    CHECK_UNIQUE = true,
    CHECK_SECOND_GOAWAY = true,
    CHECK_GOAWAY_URI = true,
    TAKE_ON_PEER_FIN = true,
    RELEASE_ROLE = true,
    FETCH_HALF_CLOSE = true,
  ).*

  // A PUBLISH_NAMESPACE ends on peer FIN as PublishNamespaceDone.
  run publishNamespaceFinTest = init
    .then(peerFirst(0, false))
    .then(appOk)
    .expect(safety and s.phase == AnsweredReading and s.entryPresent and
      s.entryAccepted)
    .then(peerFin)
    .expect(safety and s.phase == Ended and s.namespaceDoneEvents == 1 and
      not(s.entryPresent) and s.senderEnd == SFin)

  // An error answer already took the entry, so the later FIN is silent.
  run publishNamespaceErrorFinTest = init
    .then(peerFirst(0, false))
    .then(appError)
    .then(peerFin)
    .expect(safety and s.phase == Ended and s.namespaceDoneEvents == 0 and
      s.response == RError)
}

// Deterministic run tests for TRACK_STATUS.
module draft18_incoming_request_track_status_tests {
  import draft18_incoming_request(
    KIND = 6,
    IS_SERVER = true,
    CHECK_PARITY = true,
    CHECK_UNIQUE = true,
    CHECK_SECOND_GOAWAY = true,
    CHECK_GOAWAY_URI = true,
    TAKE_ON_PEER_FIN = true,
    RELEASE_ROLE = true,
    FETCH_HALF_CLOSE = true,
  ).*

  // TRACK_STATUS OK ends the request with FIN and takes its entry.
  run trackStatusOkTest = init
    .then(peerFirst(0, false))
    .expect(safety and s.phase == Open and s.entryPresent)
    .then(appOk)
    .expect(safety and not(s.entryPresent) and s.senderEnd == SFin and
      s.response == ROk and s.phase == AnsweredReading)
    .then(peerFin)
    .expect(safety and s.phase == Ended)

  // REQUEST_UPDATE on TRACK_STATUS closes PROTOCOL_VIOLATION after accepting
  // the update's Request ID.
  run trackStatusUpdateTest = init
    .then(peerFirst(0, false))
    .then(peerUpdate(2))
    .expect(safety and s.sessionClosed and s.violation == VProtocol and
      s.acceptedIds == [0, 2])
}

// Deterministic run tests for a client accepting a per-request GOAWAY URI.
module draft18_incoming_request_client_tests {
  import draft18_incoming_request(
    KIND = 0,
    IS_SERVER = false,
    CHECK_PARITY = true,
    CHECK_UNIQUE = true,
    CHECK_SECOND_GOAWAY = true,
    CHECK_GOAWAY_URI = true,
    TAKE_ON_PEER_FIN = true,
    RELEASE_ROLE = true,
    FETCH_HALF_CLOSE = true,
  ).*

  run clientGoAwayUriTest = init
    .then(peerFirst(0, false))
    .then(peerGoAway(true))
    .expect(safety and not(s.sessionClosed) and s.goAwaySeen and
      s.goAwayAcceptedUri and s.goAwayAttempts == 1 and s.entryPresent)
    .then(peerGoAway(false))
    .expect(safety and s.sessionClosed and s.violation == VProtocol)
}

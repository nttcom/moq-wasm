// A model of one incoming SUBSCRIBE_NAMESPACE or SUBSCRIBE_TRACKS request
// on a draft-18 session and what the publisher does with it
// (crates/moqt/src/modules/moqt/version/draft18/namespace_subscriptions.rs,
// publish_blocked.rs; draft18/request_streams/incoming.rs peer_ended;
// and the request fields in draft18.rs).
//
// The request has id 0; ids 0,1,2 stand for namespaces (NAMESPACES = true) or
// tracks (NAMESPACES = false). A request is `Unanswered` (`accepted = false`,
// `held_namespaces = Some(held)`), becomes `Accepted` after the OK is sent,
// and is `Removed` when the peer ends its stream. One action is one lock
// hold or one stretch of a task between two awaits:
// - `deliver`: `deliver_request` inserts the request with
//   `held_namespaces = Some(empty)` for SUBSCRIBE_NAMESPACE.
// - `acceptLock`, `acceptSendOk`, `acceptTakeHeld`, `acceptSendHeld(ns)`,
//   `acceptInsert`, `acceptRelease` (and the early aborts on a closed sender
//   or missing request): `respond`
//   `SubscribeNamespaceOk` -> `accept_namespace_subscription`, under
//   `namespace_writes`. Sending REQUEST_OK and each held NAMESPACE is one
//   `StreamSender` lock hold; recording `advertised` is one `Requests` lock
//   hold; `advertised` is inserted after the send returns. The accept task
//   keeps its cloned stream and taken `held_namespaces` if peer removal runs
//   meanwhile. Looking the request up and sending on it are one action,
//   although a peer removal can land between them in the code.
// - `announceNamespace`, `announceInsert`: `publish_namespace`'s
//   `advertise_namespace` under `namespace_writes`: while unanswered a
//   matching namespace is held; once accepted it is sent as NAMESPACE (unless
//   already advertised on this request) and then, in a second action,
//   recorded in `advertised`. If the request does not match or the prefix
//   does not cover it, the ordinary outgoing PUBLISH_NAMESPACE path is not
//   modeled. Lookup and send are one action, as in the accept, though the peer
//   can end its request between them: if this side's half closes before the
//   send, `publish_namespace` returns `Err(Send(ClosedStream))` on a live
//   session and nothing is announced, while a request that ended just before
//   the lookup leads to an ordinary PUBLISH_NAMESPACE.
//   `withdrawNamespace`: `Notification::PublishNamespaceDone`: the code drops
//   the held entry, cancels the namespace's outgoing PUBLISH_NAMESPACE
//   requests and withdraws the advertised entry (NAMESPACE_DONE). The model's
//   either/or (a held namespace is dropped from `held`; otherwise an
//   advertised one is dropped from `advertised`) suffices because it models
//   one subscription.
// - `updatePrefix`: `move_namespace_subscription` on a REQUEST_UPDATE the
//   application accepted: updates the kind's prefix and retains only
//   advertised namespaces under the new prefix. It runs only once the request
//   itself is answered (`after_answer` in draft18/request_streams/updates.rs),
//   and takes `namespace_writes`, so after the accept. An update that arrived
//   earlier is one that runs right after `acceptRelease`, so every held
//   namespace is under the prefix it is sent with.
// - `peerEndTake` / `peerEndForget` / `peerEndClose`: `peer_ended`:
//   `take_incoming` removes the stream (dropping its `held_namespaces` and
//   `blocked_tracks`), then `forget_advertised` removes `advertised` entries
//   of the request, then `stream.sender.close().await`. `forget_advertised`
//   does not take `namespace_writes`. The event of the withdrawal, which the
//   code queues before the close, is not modelled.
// - `blockTrack`: `open_publish_stream`'s `try_open_bi` returning None for a
//   matching accepted SUBSCRIBE_TRACKS: records the track in
//   `blocked_tracks` and sends PUBLISH_BLOCKED. `publishTrack`: the same call
//   with a stream available: sends PUBLISH unless `is_publish_blocked` says
//   the track was blocked, and then refuses it.
//
// The model-based test never starts an action while another one holds
// `namespace_writes`, so it does not test who waits for that lock.
//
// Switches:
// - FIX_RECORD_ONLY_LIVE: `record_advertised` inserts into `advertised` only
//   while `requests.incoming` still holds the request, in the same lock hold
//   (on models today's code; off lets a peer removal between a send and the
//   insert leave a stale `advertised` entry after the request is gone).
// - FILTER_ADVERTISED_ON_MOVE: `move_namespace_subscription` drops
//   advertised entries outside the new prefix (true in the code).
// - DEDUP_ADVERTISED: `advertise_namespace` does not send a second NAMESPACE
//   for a namespace already advertised on the request (true in the code).
// - CHECK_BLOCKED_BEFORE_PUBLISH: `is_publish_blocked` stops a PUBLISH for a
//   track already given PUBLISH_BLOCKED (true in the code).
// - CLEAR_BLOCKED_ON_REMOVE: taking the stream away drops its
//   `blocked_tracks` (true in the code).
// - CLEAR_HELD_ON_REMOVE: taking the stream away drops its
//   `held_namespaces` (true in the code).
//
// Check (from docs/architecture/moqt/models, Java 21+):
//   npx -y @informalsystems/quint@0.34.0 typecheck namespace_subscription.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main=namespace_subscription_tests namespace_subscription.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main=namespace_subscription_current --invariant=safety --max-samples=10000 --seed=1 namespace_subscription.qnt
//   ./check.sh namespace_subscription.qnt
module namespace_subscription {
  const NAMESPACES: bool
  const FIX_RECORD_ONLY_LIVE: bool
  const FILTER_ADVERTISED_ON_MOVE: bool
  const DEDUP_ADVERTISED: bool
  const CHECK_BLOCKED_BEFORE_PUBLISH: bool
  const CLEAR_BLOCKED_ON_REMOVE: bool
  const CLEAR_HELD_ON_REMOVE: bool

  pure val IDS = Set(0, 1, 2)
  pure val PREFIXES = Set(0, 1)

  // Prefix 0 is empty and covers every namespace; 1 covers namespaces 0,1.
  pure def covers(prefix: int, x: int): bool =
    prefix == 0 or x != 2

  type Phase =
    | PNone
    | POkSending
    | PTakeHeld
    | PDraining(Set[int])
    | PInserting({ ns: int, rest: Set[int] })
    | PRelease
    // `advertise_namespace` sent NAMESPACE and has not recorded it.
    | PAdvertising(int)

  type State = {
    // `namespace_writes` is held by an accept or an announcement.
    nsLock: bool,
    phase: Phase,
    delivered: bool,
    incoming: bool,
    accepted: bool,
    heldPresent: bool,
    held: Set[int],
    advertised: Set[int],
    blocked: Set[int],
    prefix: int,
    senderClosed: bool,
    forgotten: bool,
    // Ghost: namespaces the peer currently holds as announced on this
    // subscription, and whether a second NAMESPACE was sent before
    // NAMESPACE_DONE.
    peerAnnounced: Set[int],
    duplicateAnnounce: bool,
    // Ghost: tracks that received PUBLISH_BLOCKED, and whether a PUBLISH
    // was sent for one.
    sentBlocked: Set[int],
    publishedBlockedTrack: bool,
  }

  var s: State

  action init = s' = {
    nsLock: false,
    phase: PNone,
    delivered: false,
    incoming: false,
    accepted: false,
    heldPresent: false,
    held: Set(),
    advertised: Set(),
    blocked: Set(),
    prefix: 1,
    senderClosed: false,
    forgotten: false,
    peerAnnounced: Set(),
    duplicateAnnounce: false,
    sentBlocked: Set(),
    publishedBlockedTrack: false,
  }

  pure def nextDrain(rest: Set[int]): Phase =
    if (rest.size() == 0) PRelease else PDraining(rest)

  pure def drainSet(st: State): Set[int] =
    match st.phase {
    | PDraining(xs) => xs
    | _ => Set()
    }

  pure def isInserting(st: State): bool =
    match st.phase {
    | PInserting(_) => true
    | _ => false
    }

  pure def insertingNs(st: State): int =
    match st.phase {
    | PInserting(r) => r.ns
    | _ => -1
    }

  pure def insertingRest(st: State): Set[int] =
    match st.phase {
    | PInserting(r) => r.rest
    | _ => Set()
    }

  action deliver = all {
    not(s.delivered),
    not(s.nsLock),
    s' = {
      ...s,
      delivered: true,
      incoming: true,
      accepted: false,
      heldPresent: NAMESPACES,
      held: Set(),
      advertised: Set(),
      blocked: Set(),
      prefix: 1,
      senderClosed: false,
      forgotten: false,
      phase: PNone,
      peerAnnounced: Set(),
      duplicateAnnounce: false,
      sentBlocked: Set(),
      publishedBlockedTrack: false,
    },
  }

  // ---- accepting the request ----

  action acceptLock = all {
    s.incoming,
    not(s.accepted),
    not(s.nsLock),
    s.phase == PNone,
    s' = { ...s, nsLock: true, phase: POkSending },
  }

  // `send_on_incoming` found no stream before sending REQUEST_OK.
  action acceptAbortOk = all {
    s.phase == POkSending,
    not(s.incoming),
    s' = { ...s, nsLock: false, phase: PNone },
  }

  action acceptSendOk = all {
    s.phase == POkSending,
    s.incoming,
    not(s.senderClosed),
    s' = { ...s, accepted: true, phase: PTakeHeld },
  }

  action acceptFailOk = all {
    s.phase == POkSending,
    s.senderClosed,
    s' = { ...s, nsLock: false, phase: PNone },
  }

  pure def takeHeld(st: State): State =
    if (st.incoming and st.heldPresent) {
      ...st,
      heldPresent: false,
      held: Set(),
      phase: if (st.held.size() > 0) PDraining(st.held) else PRelease,
    } else {
      ...st,
      phase: PRelease,
    }

  action acceptTakeHeld = all {
    s.phase == PTakeHeld,
    s' = takeHeld(s),
  }

  // Send one held NAMESPACE; recording it in `advertised` is the next
  // action, so peer removal can run between the two lock holds.
  action acceptSendHeld(ns) = all {
    IDS.contains(ns),
    drainSet(s).contains(ns),
    not(s.senderClosed),
    s' = {
      ...s,
      phase: PInserting({ ns: ns, rest: drainSet(s).exclude(Set(ns)) }),
      peerAnnounced: s.peerAnnounced.union(Set(ns)),
      duplicateAnnounce: s.duplicateAnnounce or s.peerAnnounced.contains(ns),
    },
  }

  action acceptSendHeldFails(ns) = all {
    IDS.contains(ns),
    drainSet(s).contains(ns),
    s.senderClosed,
    s' = { ...s, nsLock: false, phase: PNone },
  }

  pure def recordAdvertised(st: State, ns: int): Set[int] =
    if (FIX_RECORD_ONLY_LIVE and not(st.incoming)) st.advertised
    else st.advertised.union(Set(ns))

  action acceptInsert = all {
    isInserting(s),
    val ns = insertingNs(s)
    s' = {
      ...s,
      advertised: recordAdvertised(s, ns),
      phase: nextDrain(insertingRest(s)),
    },
  }

  action acceptRelease = all {
    s.phase == PRelease,
    s' = { ...s, nsLock: false, phase: PNone },
  }

  // ---- namespace advertisements ----

  pure def announceNamespaceState(st: State, ns: int): State =
    if (st.incoming and covers(st.prefix, ns)) {
      if (st.heldPresent) {
        { ...st, held: st.held.union(Set(ns)) }
      } else if (st.accepted) {
        if (DEDUP_ADVERTISED and st.advertised.contains(ns)) st
        else {
          ...st,
          nsLock: true,
          phase: PAdvertising(ns),
          peerAnnounced: st.peerAnnounced.union(Set(ns)),
          duplicateAnnounce: st.duplicateAnnounce or st.peerAnnounced.contains(ns),
        }
      } else st
    } else st

  action announceNamespace(ns) = all {
    NAMESPACES,
    IDS.contains(ns),
    not(s.nsLock),
    s.incoming,
    s' = announceNamespaceState(s, ns),
  }

  pure def advertisingNs(st: State): int =
    match st.phase {
    | PAdvertising(ns) => ns
    | _ => -1
    }

  action announceInsert = all {
    advertisingNs(s) >= 0,
    s' = {
      ...s,
      nsLock: false,
      phase: PNone,
      advertised: recordAdvertised(s, advertisingNs(s)),
    },
  }

  pure def withdrawAdvertised(st: State, ns: int): State = {
    val was = st.advertised.contains(ns)
    val tellsPeer = was and st.incoming and covers(st.prefix, ns) and not(st.senderClosed)
    {
      ...st,
      advertised: st.advertised.exclude(Set(ns)),
      peerAnnounced: if (tellsPeer) st.peerAnnounced.exclude(Set(ns)) else st.peerAnnounced,
    }
  }

  pure def withdrawNamespaceState(st: State, ns: int): State =
    if (not(NAMESPACES)) st
    else if (st.incoming and st.heldPresent and covers(st.prefix, ns) and st.held.contains(ns))
      { ...st, held: st.held.exclude(Set(ns)) }
    else withdrawAdvertised(st, ns)

  action withdrawNamespace(ns) = all {
    IDS.contains(ns),
    not(s.nsLock),
    s' = withdrawNamespaceState(s, ns),
  }

  // ---- prefix update ----

  action updatePrefix(newPrefix) = all {
    PREFIXES.contains(newPrefix),
    s.incoming,
    s.accepted,
    not(s.nsLock),
    newPrefix != s.prefix,
    s' = {
      ...s,
      prefix: newPrefix,
      advertised: if (FILTER_ADVERTISED_ON_MOVE)
        s.advertised.filter(ns => covers(newPrefix, ns))
      else s.advertised,
      peerAnnounced: if (FILTER_ADVERTISED_ON_MOVE)
        s.peerAnnounced.filter(ns => covers(newPrefix, ns))
      else s.peerAnnounced,
    },
  }

  // ---- SUBSCRIBE_TRACKS: blocking and publishing ----

  action blockTrack(track) = all {
    not(NAMESPACES),
    IDS.contains(track),
    s.incoming,
    s.accepted,
    covers(s.prefix, track),
    not(s.blocked.contains(track)),
    not(s.nsLock),
    s' = {
      ...s,
      blocked: s.blocked.union(Set(track)),
      sentBlocked: s.sentBlocked.union(Set(track)),
    },
  }

  action publishTrack(track) = all {
    not(NAMESPACES),
    IDS.contains(track),
    s.incoming,
    s.accepted,
    covers(s.prefix, track),
    not(s.nsLock),
    val refused = CHECK_BLOCKED_BEFORE_PUBLISH and s.blocked.contains(track)
    s' = {
      ...s,
      publishedBlockedTrack: s.publishedBlockedTrack or
        (not(refused) and s.sentBlocked.contains(track)),
    },
  }

  // ---- peer ending the request stream ----

  action peerEndTake = all {
    s.incoming,
    s' = {
      ...s,
      incoming: false,
      accepted: false,
      heldPresent: if (CLEAR_HELD_ON_REMOVE) false else s.heldPresent,
      held: if (CLEAR_HELD_ON_REMOVE) Set() else s.held,
      blocked: if (CLEAR_BLOCKED_ON_REMOVE) Set() else s.blocked,
    },
  }

  action peerEndForget = all {
    s.delivered,
    not(s.incoming),
    not(s.forgotten),
    s' = {
      ...s,
      forgotten: true,
      advertised: Set(),
    },
  }

  action peerEndClose = all {
    s.delivered,
    not(s.incoming),
    s.forgotten,
    not(s.senderClosed),
    s' = { ...s, senderClosed: true },
  }

  action step = any {
    deliver,
    acceptLock,
    acceptAbortOk,
    acceptSendOk,
    acceptFailOk,
    acceptTakeHeld,
    nondet ns = IDS.oneOf()
    acceptSendHeld(ns),
    nondet ns = IDS.oneOf()
    acceptSendHeldFails(ns),
    acceptInsert,
    acceptRelease,
    nondet ns = IDS.oneOf()
    announceNamespace(ns),
    announceInsert,
    nondet ns = IDS.oneOf()
    withdrawNamespace(ns),
    nondet p = PREFIXES.oneOf()
    updatePrefix(p),
    nondet t = IDS.oneOf()
    blockTrack(t),
    nondet t = IDS.oneOf()
    publishTrack(t),
    peerEndTake,
    peerEndForget,
    peerEndClose,
  }

  // For `mbt.sh`: `step` ends most traces before the request is accepted, so
  // the peer ends its stream less often here and then finishes ending it
  // sooner. A removed request gets no more withdrawals once nothing is left to
  // withdraw, so a trace does not end in steps that change nothing.
  action traceStep = {
    nondet roll = 1.to(5).oneOf()
    any {
      deliver,
      acceptLock,
      acceptAbortOk,
      acceptSendOk,
      acceptSendOk,
      acceptFailOk,
      acceptTakeHeld,
      acceptTakeHeld,
      nondet ns = IDS.oneOf()
      acceptSendHeld(ns),
      nondet ns = IDS.oneOf()
      acceptSendHeld(ns),
      nondet ns = IDS.oneOf()
      acceptSendHeld(ns),
      nondet ns = IDS.oneOf()
      acceptSendHeldFails(ns),
      acceptInsert,
      acceptInsert,
      acceptRelease,
      acceptRelease,
      nondet ns = IDS.oneOf()
      announceNamespace(ns),
      nondet ns = IDS.oneOf()
      announceNamespace(ns),
      announceInsert,
      announceInsert,
      nondet ns = IDS.oneOf()
      all { s.incoming or s.advertised.size() > 0, withdrawNamespace(ns) },
      nondet p = PREFIXES.oneOf()
      updatePrefix(p),
      nondet t = IDS.oneOf()
      blockTrack(t),
      nondet t = IDS.oneOf()
      blockTrack(t),
      nondet t = IDS.oneOf()
      publishTrack(t),
      nondet t = IDS.oneOf()
      publishTrack(t),
      all { roll == 1, peerEndTake },
      peerEndForget,
      peerEndForget,
      peerEndForget,
      peerEndClose,
      peerEndClose,
      peerEndClose,
    }
  }

  pure def settled(st: State): bool =
    st.phase == PNone and not(st.nsLock) and
    (not(st.delivered) or st.incoming or st.forgotten)

  // At rest `advertised` only names namespaces of a live, accepted
  // SUBSCRIBE_NAMESPACE under its current prefix. A stale entry survives
  // peer removal or the prefix update. This is a data-structure invariant.
  val advertisedOnlyLive: bool =
    not(settled(s)) or
    s.advertised.forall(ns =>
      s.incoming and s.accepted and NAMESPACES and covers(s.prefix, ns))

  // At rest a live accepted request has told the peer about exactly the
  // namespaces in `advertised`: withdrawing an advertised namespace removes
  // it from both.
  val advertisedMatchesPeerAnnounced: bool =
    not(settled(s) and s.incoming and s.accepted) or
    s.advertised == s.peerAnnounced

  // A removed request no longer holds namespaces waiting for its answer.
  val heldOnlyLive: bool =
    not(settled(s)) or
    not(s.heldPresent or s.held.size() > 0) or
    (s.incoming and NAMESPACES)

  // A removed request no longer holds blocked tracks, and only an accepted
  // SUBSCRIBE_TRACKS request does.
  val blockedOnlyLive: bool =
    not(settled(s)) or
    s.blocked.size() == 0 or
    (s.incoming and not(NAMESPACES) and s.accepted)

  // No namespace is announced twice on the subscription without a
  // NAMESPACE_DONE between.
  val noDuplicateAnnouncement: bool =
    not(s.duplicateAnnounce)

  // A track given PUBLISH_BLOCKED never gets a PUBLISH on the subscription.
  val neverPublishesBlockedTrack: bool =
    not(s.publishedBlockedTrack)

  val safety: bool = and {
    advertisedOnlyLive,
    advertisedMatchesPeerAnnounced,
    heldOnlyLive,
    blockedOnlyLive,
    noDuplicateAnnouncement,
    neverPublishesBlockedTrack,
  }
}

// expect: ok
// mbt: modules::moqt::version::draft18::namespace_subscriptions::model_based_tests::the_code_follows_every_trace_of_the_model --step traceStep
module namespace_subscription_current {
  import namespace_subscription(
    NAMESPACES = true,
    FIX_RECORD_ONLY_LIVE = true,
    FILTER_ADVERTISED_ON_MOVE = true,
    DEDUP_ADVERTISED = true,
    CHECK_BLOCKED_BEFORE_PUBLISH = true,
    CLEAR_BLOCKED_ON_REMOVE = true,
    CLEAR_HELD_ON_REMOVE = true,
  ).*
}

// Negative control: inserting into `advertised` without checking the request
// is still live leaves a stale entry after a peer removal.
// expect: violation
module namespace_subscription_without_record_only_live {
  import namespace_subscription(
    NAMESPACES = true,
    FIX_RECORD_ONLY_LIVE = false,
    FILTER_ADVERTISED_ON_MOVE = true,
    DEDUP_ADVERTISED = true,
    CHECK_BLOCKED_BEFORE_PUBLISH = true,
    CLEAR_BLOCKED_ON_REMOVE = true,
    CLEAR_HELD_ON_REMOVE = true,
  ).*
}

// expect: ok
// mbt: modules::moqt::version::draft18::namespace_subscriptions::model_based_tests::the_code_follows_every_trace_of_the_model --step traceStep
module namespace_subscription_tracks_current {
  import namespace_subscription(
    NAMESPACES = false,
    FIX_RECORD_ONLY_LIVE = true,
    FILTER_ADVERTISED_ON_MOVE = true,
    DEDUP_ADVERTISED = true,
    CHECK_BLOCKED_BEFORE_PUBLISH = true,
    CLEAR_BLOCKED_ON_REMOVE = true,
    CLEAR_HELD_ON_REMOVE = true,
  ).*
}

// expect: violation
// Negative control: moving the prefix leaves advertised namespaces outside
// the new prefix in `advertised`.
module namespace_subscription_without_filter_on_move {
  import namespace_subscription(
    NAMESPACES = true,
    FIX_RECORD_ONLY_LIVE = true,
    FILTER_ADVERTISED_ON_MOVE = false,
    DEDUP_ADVERTISED = true,
    CHECK_BLOCKED_BEFORE_PUBLISH = true,
    CLEAR_BLOCKED_ON_REMOVE = true,
    CLEAR_HELD_ON_REMOVE = true,
  ).*
}

// expect: violation
// Negative control: advertising an already advertised namespace sends a
// second NAMESPACE.
module namespace_subscription_without_dedup_advertised {
  import namespace_subscription(
    NAMESPACES = true,
    FIX_RECORD_ONLY_LIVE = true,
    FILTER_ADVERTISED_ON_MOVE = true,
    DEDUP_ADVERTISED = false,
    CHECK_BLOCKED_BEFORE_PUBLISH = true,
    CLEAR_BLOCKED_ON_REMOVE = true,
    CLEAR_HELD_ON_REMOVE = true,
  ).*
}

// expect: violation
// Negative control: a PUBLISH goes out for a track already given
// PUBLISH_BLOCKED.
module namespace_subscription_without_check_blocked {
  import namespace_subscription(
    NAMESPACES = false,
    FIX_RECORD_ONLY_LIVE = true,
    FILTER_ADVERTISED_ON_MOVE = true,
    DEDUP_ADVERTISED = true,
    CHECK_BLOCKED_BEFORE_PUBLISH = false,
    CLEAR_BLOCKED_ON_REMOVE = true,
    CLEAR_HELD_ON_REMOVE = true,
  ).*
}

// expect: violation
// Negative control: removing the request keeps its blocked tracks.
module namespace_subscription_without_clear_blocked {
  import namespace_subscription(
    NAMESPACES = false,
    FIX_RECORD_ONLY_LIVE = true,
    FILTER_ADVERTISED_ON_MOVE = true,
    DEDUP_ADVERTISED = true,
    CHECK_BLOCKED_BEFORE_PUBLISH = true,
    CLEAR_BLOCKED_ON_REMOVE = false,
    CLEAR_HELD_ON_REMOVE = true,
  ).*
}

// expect: violation
// Negative control: removing the request keeps its held namespaces.
module namespace_subscription_without_clear_held {
  import namespace_subscription(
    NAMESPACES = true,
    FIX_RECORD_ONLY_LIVE = true,
    FILTER_ADVERTISED_ON_MOVE = true,
    DEDUP_ADVERTISED = true,
    CHECK_BLOCKED_BEFORE_PUBLISH = true,
    CLEAR_BLOCKED_ON_REMOVE = true,
    CLEAR_HELD_ON_REMOVE = false,
  ).*
}

module namespace_subscription_tests {
  import namespace_subscription(
    NAMESPACES = true,
    FIX_RECORD_ONLY_LIVE = true,
    FILTER_ADVERTISED_ON_MOVE = true,
    DEDUP_ADVERTISED = true,
    CHECK_BLOCKED_BEFORE_PUBLISH = true,
    CLEAR_BLOCKED_ON_REMOVE = true,
    CLEAR_HELD_ON_REMOVE = true,
  ).*

  action check(p) = all { assert(p), s' = s }

  // An unanswered namespace is held, then announced after the OK.
  run heldNamespaceDrainedOnAcceptTest = init
    .then(deliver)
    .then(announceNamespace(0))
    .then(check(s.heldPresent and s.held == Set(0) and s.advertised == Set() and safety))
    .then(acceptLock)
    .then(acceptSendOk)
    .then(acceptTakeHeld)
    .then(check(s.accepted and s.phase == PDraining(Set(0)) and safety))
    .then(acceptSendHeld(0))
    .then(check(s.phase == PInserting({ ns: 0, rest: Set() }) and
                s.peerAnnounced == Set(0) and safety))
    .then(acceptInsert)
    .then(acceptRelease)
    .then(check(s.phase == PNone and not(s.nsLock) and s.advertised == Set(0) and safety))
    .then(withdrawNamespace(0))
    .then(check(s.advertised == Set() and s.peerAnnounced == Set() and safety))

  // An accepted namespace is advertised once and then withdrawn.
  run acceptedAdvertiseWithdrawTest = init
    .then(deliver)
    .then(acceptLock)
    .then(acceptSendOk)
    .then(acceptTakeHeld)
    .then(acceptRelease)
    .then(check(s.accepted and s.phase == PNone and safety))
    .then(announceNamespace(0))
    .then(check(s.peerAnnounced == Set(0) and s.advertised == Set() and safety))
    .then(announceInsert)
    .then(check(s.advertised == Set(0) and not(s.nsLock) and safety))
    .then(announceNamespace(0))
    .then(check(s.advertised == Set(0) and not(s.duplicateAnnounce) and safety))
    .then(withdrawNamespace(0))
    .then(check(s.advertised == Set() and safety))

  // A prefix move drops advertised namespaces outside the new prefix.
  run prefixMoveFiltersTest = init
    .then(deliver)
    .then(acceptLock)
    .then(acceptSendOk)
    .then(acceptTakeHeld)
    .then(acceptRelease)
    .then(updatePrefix(0))
    .then(announceNamespace(2))
    .then(announceInsert)
    .then(check(s.advertised == Set(2) and safety))
    .then(updatePrefix(1))
    .then(check(s.advertised == Set() and safety))

  // A peer removal between the NAMESPACE and its record records nothing.
  run announcedAsRequestEndsNotRecordedTest = init
    .then(deliver)
    .then(acceptLock)
    .then(acceptSendOk)
    .then(acceptTakeHeld)
    .then(acceptRelease)
    .then(announceNamespace(0))
    .then(peerEndTake)
    .then(peerEndForget)
    .then(announceInsert)
    .then(check(s.advertised == Set() and s.peerAnnounced == Set(0) and safety))

  // Peer removal after the accept released the lock forgets the request.
  run peerEndForgetsTest = init
    .then(deliver)
    .then(acceptLock)
    .then(acceptSendOk)
    .then(acceptTakeHeld)
    .then(acceptRelease)
    .then(announceNamespace(0))
    .then(announceInsert)
    .then(peerEndTake)
    .then(peerEndForget)
    .then(peerEndClose)
    .then(check(not(s.incoming) and s.forgotten and
                s.advertised == Set() and safety))
}

module namespace_subscription_tracks_tests {
  import namespace_subscription(
    NAMESPACES = false,
    FIX_RECORD_ONLY_LIVE = true,
    FILTER_ADVERTISED_ON_MOVE = true,
    DEDUP_ADVERTISED = true,
    CHECK_BLOCKED_BEFORE_PUBLISH = true,
    CLEAR_BLOCKED_ON_REMOVE = true,
    CLEAR_HELD_ON_REMOVE = true,
  ).*

  action check(p) = all { assert(p), s' = s }

  // A blocked track stays blocked across a prefix update and is cleared when
  // the request stream ends.
  run blockedStaysUntilRemovedTest = init
    .then(deliver)
    .then(acceptLock)
    .then(acceptSendOk)
    .then(acceptTakeHeld)
    .then(acceptRelease)
    .then(blockTrack(0))
    .then(check(s.blocked == Set(0) and s.sentBlocked == Set(0) and safety))
    .then(publishTrack(0))
    .then(check(not(s.publishedBlockedTrack) and safety))
    .then(updatePrefix(0))
    .then(check(s.blocked == Set(0) and safety))
    .then(peerEndTake)
    .then(check(not(s.incoming) and s.blocked == Set() and
                s.sentBlocked == Set(0) and safety))
    .then(peerEndForget)
    .then(peerEndClose)
    .then(check(s.forgotten and safety))
}

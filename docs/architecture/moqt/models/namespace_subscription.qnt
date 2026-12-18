// A model of one incoming SUBSCRIBE_NAMESPACE or SUBSCRIBE_TRACKS request
// on a draft-18 session and what the publisher does with it
// (crates/moqt/src/modules/moqt/version/draft18/namespace_subscriptions.rs,
// publish_blocked.rs; draft18/request_streams/incoming.rs peer_ended /
// finish_incoming; and the request fields in draft18.rs).
//
// The request has id 0; ids 0,1,2 stand for namespaces (NAMESPACES = true) or
// tracks (NAMESPACES = false). A request is `Unanswered` (`accepted = false`,
// `held_namespaces = Some(held)`), becomes `Accepted` after the OK is sent,
// and is `Removed` when the peer ends its stream. One action is one lock
// hold or one stretch of a task between two awaits:
// - `deliver`: `deliver_request` inserts the request with
//   `held_namespaces = Some(empty)` for SUBSCRIBE_NAMESPACE.
// - `acceptLock`, `acceptSendOk`, `acceptTakeHeld`, `acceptSendHeld(ns)`,
//   `acceptSkipHeld(ns)`, `acceptInsert`, `acceptRelease` (and the early
//   aborts on a closed sender or missing request): `respond`
//   `SubscribeNamespaceOk` -> `accept_namespace_subscription`, under
//   `namespace_writes`. Sending REQUEST_OK and each held NAMESPACE is one
//   `StreamSender` lock hold; recording `advertised` is one `Requests` lock
//   hold; `advertised` is inserted after the send returns. A held namespace
//   the current prefix left out is skipped. The accept task keeps its
//   cloned stream and taken `held_namespaces` if peer removal runs meanwhile.
// - `announceNamespace`: `publish_namespace`'s `advertise_namespace` under
//   `namespace_writes`: while unanswered a matching namespace is held; once
//   accepted it is sent as NAMESPACE (unless already advertised on this
//   request) and recorded in `advertised`; if the request does not match or
//   the prefix does not cover it, the ordinary outgoing PUBLISH_NAMESPACE
//   path is not modeled. The action is atomic; the code's
//   `advertise_namespace` has the same send-then-insert gap as the accept
//   path (`draft18/namespace_subscriptions.rs:103-106`), which the model
//   does not show. `withdrawNamespace`: `Notification::PublishNamespaceDone`:
//   a held namespace is dropped from `held`; otherwise an advertised
//   namespace is dropped from `advertised` and NAMESPACE_DONE is sent.
// - `updatePrefix`: `move_namespace_subscription` on an accepted
//   REQUEST_UPDATE: updates the kind's prefix and retains only advertised
//   namespaces under the new prefix. It does not prune `held`; accept skips
//   stale held namespaces.
// - `peerEndTake` / `peerEndClose` / `peerEndForget`: `peer_ended` ->
//   `finish_incoming`: `take_incoming` removes the stream (dropping its
//   `held_namespaces` and `blocked_tracks`), then `stream.sender.close().await`,
//   then `forget_advertised` removes `advertised` entries of the request.
//   `forget_advertised` does not take `namespace_writes`.
// - `blockTrack`: `open_publish_stream`'s `try_open_bi` returning None for a
//   matching accepted SUBSCRIBE_TRACKS: records the track in
//   `blocked_tracks` and sends PUBLISH_BLOCKED. `publishTrack`: the same call
//   with a stream available: sends PUBLISH unless `is_publish_blocked` says
//   the track was blocked.
//
// Switches:
// - FIX_SERIALIZE_REMOVAL: peer removal holds `namespace_writes` through
//   take, close and forget (off models today's code, where it can run
//   between a send and `advertised.insert` and leave a stale `advertised`
//   entry after the request is gone). The model shows this window for the
//   accept path only: `announceNamespace` is atomic, though
//   `advertise_namespace` (`namespace_subscriptions.rs:103-106`) has the
//   same send-then-insert gap.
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
// models: crates/moqt/src/modules/moqt/version/draft18/namespace_subscriptions.rs
// models: crates/moqt/src/modules/moqt/version/draft18/publish_blocked.rs
module namespace_subscription {
  const NAMESPACES: bool
  const FIX_SERIALIZE_REMOVAL: bool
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

  type State = {
    // `namespace_writes` is held by an accept or a removal.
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
    covers(s.prefix, ns),
    not(s.senderClosed),
    s' = {
      ...s,
      phase: PInserting({ ns: ns, rest: drainSet(s).exclude(Set(ns)) }),
      peerAnnounced: s.peerAnnounced.union(Set(ns)),
      duplicateAnnounce: s.duplicateAnnounce or s.peerAnnounced.contains(ns),
    },
  }

  action acceptSkipHeld(ns) = all {
    IDS.contains(ns),
    drainSet(s).contains(ns),
    not(covers(s.prefix, ns)),
    s' = { ...s, phase: nextDrain(drainSet(s).exclude(Set(ns))) },
  }

  action acceptSendHeldFails(ns) = all {
    IDS.contains(ns),
    drainSet(s).contains(ns),
    covers(s.prefix, ns),
    s.senderClosed,
    s' = { ...s, nsLock: false, phase: PNone },
  }

  action acceptInsert = all {
    isInserting(s),
    val ns = insertingNs(s)
    s' = {
      ...s,
      advertised: s.advertised.union(Set(ns)),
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
          advertised: st.advertised.union(Set(ns)),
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
    not(CHECK_BLOCKED_BEFORE_PUBLISH) or not(s.blocked.contains(track)),
    s' = {
      ...s,
      publishedBlockedTrack: s.publishedBlockedTrack or s.sentBlocked.contains(track),
    },
  }

  // ---- peer ending the request stream ----

  action peerEndTake = all {
    s.incoming,
    not(FIX_SERIALIZE_REMOVAL and s.nsLock),
    s' = {
      ...s,
      nsLock: if (FIX_SERIALIZE_REMOVAL) true else s.nsLock,
      incoming: false,
      accepted: false,
      heldPresent: if (CLEAR_HELD_ON_REMOVE) false else s.heldPresent,
      held: if (CLEAR_HELD_ON_REMOVE) Set() else s.held,
      blocked: if (CLEAR_BLOCKED_ON_REMOVE) Set() else s.blocked,
    },
  }

  action peerEndClose = all {
    s.delivered,
    not(s.incoming),
    not(s.senderClosed),
    not(FIX_SERIALIZE_REMOVAL) or s.nsLock,
    s' = { ...s, senderClosed: true },
  }

  action peerEndForget = all {
    s.delivered,
    not(s.incoming),
    s.senderClosed,
    not(s.forgotten),
    not(FIX_SERIALIZE_REMOVAL) or s.nsLock,
    s' = {
      ...s,
      forgotten: true,
      advertised: Set(),
      nsLock: if (FIX_SERIALIZE_REMOVAL) false else s.nsLock,
    },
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
    acceptSkipHeld(ns),
    nondet ns = IDS.oneOf()
    acceptSendHeldFails(ns),
    acceptInsert,
    acceptRelease,
    nondet ns = IDS.oneOf()
    announceNamespace(ns),
    nondet ns = IDS.oneOf()
    withdrawNamespace(ns),
    nondet p = PREFIXES.oneOf()
    updatePrefix(p),
    nondet t = IDS.oneOf()
    blockTrack(t),
    nondet t = IDS.oneOf()
    publishTrack(t),
    peerEndTake,
    peerEndClose,
    peerEndForget,
  }

  pure def settled(st: State): bool =
    st.phase == PNone and not(st.nsLock) and
    (not(st.delivered) or st.incoming or st.forgotten)

  // At rest `advertised` only names namespaces of a live, accepted
  // SUBSCRIBE_NAMESPACE under its current prefix. A stale entry survives
  // peer removal or the prefix update. This is a data-structure invariant;
  // the observable harm is outside the model: a later PUBLISH_NAMESPACE_DONE
  // takes the `advertised` branch of draft18.rs, finds no incoming stream and
  // returns before cancelling the outgoing PUBLISH_NAMESPACE.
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

// expect: violation
// Today's code: peer removal is not serialized with `namespace_writes`, so
// it can forget a request between an accept NAMESPACE send and its
// `advertised.insert` and leave a stale advertised namespace.
module namespace_subscription_current {
  import namespace_subscription(
    NAMESPACES = true,
    FIX_SERIALIZE_REMOVAL = false,
    FILTER_ADVERTISED_ON_MOVE = true,
    DEDUP_ADVERTISED = true,
    CHECK_BLOCKED_BEFORE_PUBLISH = true,
    CLEAR_BLOCKED_ON_REMOVE = true,
    CLEAR_HELD_ON_REMOVE = true,
  ).*
}

// expect: ok
module namespace_subscription_fixed {
  import namespace_subscription(
    NAMESPACES = true,
    FIX_SERIALIZE_REMOVAL = true,
    FILTER_ADVERTISED_ON_MOVE = true,
    DEDUP_ADVERTISED = true,
    CHECK_BLOCKED_BEFORE_PUBLISH = true,
    CLEAR_BLOCKED_ON_REMOVE = true,
    CLEAR_HELD_ON_REMOVE = true,
  ).*
}

// expect: ok
module namespace_subscription_tracks_current {
  import namespace_subscription(
    NAMESPACES = false,
    FIX_SERIALIZE_REMOVAL = false,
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
    FIX_SERIALIZE_REMOVAL = true,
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
    FIX_SERIALIZE_REMOVAL = true,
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
    FIX_SERIALIZE_REMOVAL = false,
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
    FIX_SERIALIZE_REMOVAL = false,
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
    FIX_SERIALIZE_REMOVAL = true,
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
    FIX_SERIALIZE_REMOVAL = true,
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
    .then(check(s.advertised == Set(0) and s.peerAnnounced == Set(0) and safety))
    .then(announceNamespace(0))
    .then(check(s.advertised == Set(0) and not(s.duplicateAnnounce) and safety))
    .then(withdrawNamespace(0))
    .then(check(s.advertised == Set() and safety))

  // A prefix move drops advertised namespaces outside the new prefix, but an
  // accepted held namespace under the old prefix is skipped on accept.
  run prefixMoveFiltersTest = init
    .then(deliver)
    .then(acceptLock)
    .then(acceptSendOk)
    .then(acceptTakeHeld)
    .then(acceptRelease)
    .then(updatePrefix(0))
    .then(announceNamespace(2))
    .then(check(s.advertised == Set(2) and safety))
    .then(updatePrefix(1))
    .then(check(s.advertised == Set() and safety))

  // A held namespace the current prefix leaves out is not sent on accept.
  run staleHeldSkippedTest = init
    .then(deliver)
    .then(updatePrefix(0))
    .then(announceNamespace(2))
    .then(check(s.held == Set(2) and safety))
    .then(updatePrefix(1))
    .then(acceptLock)
    .then(acceptSendOk)
    .then(acceptTakeHeld)
    .then(check(s.phase == PDraining(Set(2)) and safety))
    .then(acceptSkipHeld(2))
    .then(check(s.phase == PRelease and safety))
    .then(acceptRelease)
    .then(check(s.advertised == Set() and s.peerAnnounced == Set() and safety))

  // Peer removal after the accept released the lock forgets the request.
  run peerEndForgetsTest = init
    .then(deliver)
    .then(acceptLock)
    .then(acceptSendOk)
    .then(acceptTakeHeld)
    .then(acceptRelease)
    .then(announceNamespace(0))
    .then(peerEndTake)
    .then(peerEndClose)
    .then(peerEndForget)
    .then(check(not(s.incoming) and s.forgotten and
                s.advertised == Set() and safety))
}

module namespace_subscription_tracks_tests {
  import namespace_subscription(
    NAMESPACES = false,
    FIX_SERIALIZE_REMOVAL = false,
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
    .then(updatePrefix(0))
    .then(check(s.blocked == Set(0) and safety))
    .then(peerEndTake)
    .then(check(not(s.incoming) and s.blocked == Set() and
                s.sentBlocked == Set(0) and safety))
    .then(peerEndClose)
    .then(peerEndForget)
    .then(check(s.forgotten and safety))
}
